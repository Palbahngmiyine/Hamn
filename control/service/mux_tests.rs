use super::*;
use std::collections::HashMap;

/// xorshift64, so that a run repeats from its seed, which must not be 0.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// 0 to `end` - 1.
    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
}

/// The arrays of guest/tests/helper_frame_golden.h, which the C side is checked
/// against too: name to bytes. Tables of structs are left out.
fn golden() -> HashMap<String, Vec<u8>> {
    let mut found = HashMap::new();
    for array in include_str!("../../guest/tests/helper_frame_golden.h").split("static const unsigned char ").skip(1) {
        let (name, rest) = array.split_once('[').unwrap();
        let mut text = &rest[rest.find('{').unwrap() + 1..];
        let mut bytes = Vec::new();
        loop {
            text = text.trim_start_matches([' ', '\n', ',']);
            if text.starts_with('}') {
                break;
            } else if let Some(letter) = text.strip_prefix('\'') {
                bytes.push(letter.as_bytes()[0]);
                text = &letter[2..];
            } else {
                let end = text.find([',', ' ', '}', '\n']).unwrap();
                let number = &text[..end];
                bytes.push(match number.strip_prefix("0x") {
                    Some(hex) => u8::from_str_radix(hex, 16).unwrap(),
                    None => number.parse().unwrap(),
                });
                text = &text[end..];
            }
        }
        found.insert(name.to_owned(), bytes);
    }
    found
}
fn receive(mux: &mut Mux, bytes: &[u8]) -> Vec<Event> {
    let mut events = Vec::new();
    mux.receive(bytes, &mut events).unwrap();
    events
}
/// Written by hand from PROTOCOL.md 3 and not by the code under test.
fn frame(kind: u8, id: u32, content: &[u8]) -> Vec<u8> {
    let length = content.len();
    let mut bytes = vec![kind, (length >> 16) as u8, (length >> 8) as u8, length as u8];
    bytes.extend([(id >> 24) as u8, (id >> 16) as u8, (id >> 8) as u8, id as u8]);
    bytes.extend(content);
    bytes
}
/// An outer helper that is ready, for `api` and `db`.
fn outer() -> Mux {
    let mut mux = Mux::outer(vec!["api".into(), "db".into()]);
    assert_eq!(receive(&mut mux, &golden()["GOLDEN_READY"]), [Event::Ready]);
    mux
}
/// Connection 1 is open.
fn open_inner() -> Mux {
    let mut mux = Mux::inner();
    assert_eq!(mux.open(), Some(1));
    assert_eq!(mux.next(), golden()["GOLDEN_OPEN"]);
    assert_eq!(receive(&mut mux, &golden()["GOLDEN_OPENED"]), [Event::Opened(1)]);
    mux
}

#[test]
fn what_it_writes_has_the_golden_bytes() {
    let golden = golden();
    let mut mux = open_inner();
    mux.ask_ports();
    assert_eq!(mux.next(), golden["GOLDEN_ASK_PORTS"]);

    receive(&mut mux, &frame(1, 1, &[7; 65536]));
    receive(&mut mux, &frame(1, 1, &[7; 65536]));
    mux.consumed(1, 65535);
    assert_eq!(mux.next(), b"", "less than a quarter of the window");
    mux.consumed(1, 1 + 0x4321);
    let credit = mux.next();
    assert_eq!(credit[..8], golden["GOLDEN_CREDIT_17185"][..8]);
    assert_eq!(credit[8..], [0, 1, 0x43, 0x21], "65536 more than the golden one");
    mux.end(1);
    assert_eq!(mux.next(), golden["GOLDEN_END"]);
    mux.reset(1);
    assert_eq!(mux.next(), golden["GOLDEN_RESET"]);

    let mut outer = outer();
    for (refusal, bytes) in [
        (None, "GOLDEN_OPENED"),
        (Some(Refusal::Failed), "GOLDEN_REFUSED_FAILED"),
        (Some(Refusal::Busy), "GOLDEN_REFUSED_BUSY"),
    ] {
        assert_eq!(receive(&mut outer, &golden["GOLDEN_OPEN_DB"]), [Event::Open { id: 1, target: 1 }]);
        outer.answer(1, refusal);
        assert_eq!(outer.next(), golden[bytes]);
        outer = self::outer();
    }
    assert_eq!(golden.len(), 14, "every array was read");
}

#[test]
fn it_reads_the_golden_bytes() {
    let golden = golden();
    let mut mux = Mux::inner();
    assert_eq!(receive(&mut mux, &golden["GOLDEN_READY"]), [Event::Ready]);
    for (bytes, event) in [
        ("GOLDEN_REFUSED_FAILED", Event::Refused(1, Refusal::Failed)),
        ("GOLDEN_REFUSED_BUSY", Event::Refused(1, Refusal::Busy)),
    ] {
        let mut mux = Mux::inner();
        mux.open();
        mux.next();
        assert_eq!(receive(&mut mux, &golden[bytes]), [event]);
        assert!(!mux.is_open(1));
    }
    mux.ask_ports();
    mux.next();
    assert_eq!(receive(&mut mux, &golden["GOLDEN_PORTS_80_8080"]), [Event::Ports(vec![80, 8080])]);

    let mut mux = open_inner();
    assert_eq!(mux.send(1, &[1; 0x4321]), 0x4321);
    mux.next();
    assert_eq!(receive(&mut mux, &golden["GOLDEN_CREDIT_17185"]), []);
    assert_eq!(mux.send(1, &[1; 65537]), 65536, "all of it was confirmed");
    let mut data = golden["GOLDEN_DATA_65536"].clone();
    data.extend([3; 65536]);
    assert_eq!(receive(&mut mux, &data), [Event::Data(1, vec![3; 65536])]);
    assert_eq!(receive(&mut mux, &golden["GOLDEN_END"]), [Event::End(1)]);
    assert_eq!(receive(&mut mux, &golden["GOLDEN_RESET"]), [Event::Reset(1)]);
}

/// PROTOCOL.md 7, seen from the host. As in the golden table for the helper:
/// connection 1 was reset by the host, 2 is open and the host has sent a byte on
/// it, 3 was opened and has no answer.
#[test]
fn an_inner_helper_that_breaks_the_protocol() {
    let with = || {
        let mut mux = Mux::inner();
        for id in 1..=3 {
            assert_eq!(mux.open(), Some(id));
        }
        mux.next();
        receive(&mut mux, &[frame(6, 1, &[]), frame(6, 2, &[])].concat());
        mux.reset(1);
        assert_eq!(mux.send(2, b"x"), 1);
        mux.next();
        mux
    };
    let late = [frame(6, 1, &[]), frame(1, 1, b"old"), frame(2, 1, &[0, 0, 0, 9]), frame(3, 1, &[]), frame(7, 1, &[4])];
    assert_eq!(receive(&mut with(), &late.concat()), [], "all of a closed number is dropped");

    let cases: &[(&str, Vec<u8>)] = &[
        ("kind 0", frame(0, 2, &[])),
        ("kind 10", frame(10, 2, &[])),
        ("text", b"HTTP/1.1".to_vec()),
        ("empty DATA", frame(1, 2, &[])),
        ("DATA of 65537", vec![1, 1, 0, 1, 0, 0, 0, 2]),
        ("DATA of 65537 for a closed number", vec![1, 1, 0, 1, 0, 0, 0, 1]),
        ("DATA before OPENED", vec![1, 0, 0, 1, 0, 0, 0, 3]),
        ("DATA after END", [frame(3, 2, &[]), vec![1, 0, 0, 1, 0, 0, 0, 2]].concat()),
        ("DATA beyond the window", [frame(1, 2, &[0; 65536]).repeat(4), vec![1, 0, 0, 1, 0, 0, 0, 2]].concat()),
        ("CREDIT without content", frame(2, 2, &[])),
        ("CREDIT of five bytes", vec![2, 0, 0, 5, 0, 0, 0, 2]),
        ("CREDIT of 0", frame(2, 2, &[0; 4])),
        ("CREDIT of 0 for a closed number", frame(2, 1, &[0; 4])),
        ("CREDIT for more than was sent", frame(2, 2, &[0, 0, 0, 2])),
        ("CREDIT before OPENED", frame(2, 3, &[0, 0, 0, 1])),
        ("END with content", vec![3, 0, 0, 1, 0, 0, 0, 2]),
        ("END before OPENED", frame(3, 3, &[])),
        ("END twice", frame(3, 2, &[]).repeat(2)),
        ("RESET with content", vec![4, 0, 0, 1, 0, 0, 0, 2]),
        ("RESET in place of an answer", frame(4, 3, &[])),
        ("OPEN", frame(5, 4, b"db")[..8].to_vec()),
        ("OPENED twice", frame(6, 2, &[])),
        ("OPENED with content", vec![6, 0, 0, 1, 0, 0, 0, 3]),
        ("OPENED for a number never opened", frame(6, 4, &[])),
        ("REFUSED after OPENED", frame(7, 2, &[4])),
        ("REFUSED without a reason", frame(7, 3, &[])),
        ("REFUSED with reason 0", frame(7, 3, &[0])),
        ("REFUSED with reason 6 for a closed number", frame(7, 1, &[6])),
        ("number 0", frame(3, 0, &[])),
        ("READY with a number", frame(8, 2, &[])),
        ("READY with content", vec![8, 0, 0, 1, 0, 0, 0, 0]),
        ("READY twice", frame(8, 0, &[]).repeat(2)),
        ("PORTS that nobody asked for", frame(9, 0, &[0, 80])),
        ("PORTS of an odd length", vec![9, 0, 0, 3, 0, 0, 0, 0]),
        ("33 PORTS", vec![9, 0, 0, 66, 0, 0, 0, 0]),
    ];
    breaks(&with, cases);
    let asked = || {
        let mut mux = with();
        mux.ask_ports();
        mux.next();
        mux
    };
    breaks(
        &asked,
        &[
            ("PORTS out of order", frame(9, 0, &[31, 144, 0, 80])),
            ("PORTS with one twice", frame(9, 0, &[0, 80, 0, 80])),
            ("PORTS with port 0", frame(9, 0, &[0, 0])),
            ("PORTS twice", frame(9, 0, &[0, 80]).repeat(2)),
            ("READY after PORTS", [frame(9, 0, &[]), frame(8, 0, &[])].concat()),
        ],
    );
}
/// Each is an error at its last byte and not before.
fn breaks(with: &dyn Fn() -> Mux, cases: &[(&str, Vec<u8>)]) {
    for (what, bytes) in cases {
        let mut mux = with();
        let (last, before) = bytes.split_last().unwrap();
        receive(&mut mux, before);
        assert!(mux.receive(&[*last], &mut Vec::new()).is_err(), "{what}");
    }
}

#[test]
fn an_outer_helper_that_breaks_the_protocol() {
    // 1 was reset by the helper, 2 is open, 3 has no answer.
    let with = || {
        let mut mux = outer();
        receive(&mut mux, &[frame(5, 1, b"db"), frame(5, 2, b"db"), frame(5, 3, b"api"), frame(4, 1, &[])].concat());
        mux.answer(2, None);
        mux.next();
        mux
    };
    breaks(
        &with,
        &[
            ("a target that is not in connects", frame(5, 4, b"dc")),
            ("a part of a target", frame(5, 4, b"d")),
            ("a target with a NUL", frame(5, 4, b"db\0")),
            ("OPEN without a name", frame(5, 4, &[])),
            ("OPEN with 64 bytes", vec![5, 0, 0, 64, 0, 0, 0, 4]),
            ("OPEN that leaves a number out", frame(5, 5, b"db")),
            ("OPEN of a closed number", frame(5, 1, b"db")),
            ("OPENED", frame(6, 3, &[])),
            ("REFUSED", vec![7, 0, 0, 1, 0, 0, 0, 3]),
            ("PORTS", frame(9, 0, &[])),
            ("DATA before the answer", vec![1, 0, 0, 1, 0, 0, 0, 3]),
            ("END before the answer", frame(3, 3, &[])),
        ],
    );
    breaks(&|| Mux::outer(vec!["db".into()]), &[("OPEN before READY", frame(5, 1, b"db"))]);
}

#[test]
fn an_open_that_is_given_up_is_still_told_and_costs_nothing() {
    let mut mux = open_inner();
    for id in 2..=100_000 {
        assert_eq!(mux.open(), Some(id));
        mux.reset(id);
    }
    assert_eq!((mux.connections.len(), mux.resets.len(), mux.answers.len()), (1, 0, 0));
    let mut bytes = Vec::new();
    loop {
        let more = mux.next();
        assert!(more.len() <= BATCH + PIECE + HEADER);
        if more.is_empty() {
            break;
        }
        bytes.extend(more);
    }
    let expected: Vec<u8> = (2..=100_000).flat_map(|id| [frame(5, id, &[]), frame(4, id, &[])].concat()).collect();
    assert!(bytes == expected);
}

#[test]
fn numbers_are_not_used_again() {
    let mut mux = Mux::inner();
    (mux.last, mux.written) = (u32::MAX - 1, u32::MAX - 1);
    assert_eq!(mux.open(), Some(u32::MAX));
    assert_eq!(mux.open(), None);
    let mut mux = outer();
    (mux.last, mux.written) = (u32::MAX, u32::MAX);
    assert!(mux.receive(&frame(5, 1, b"db"), &mut Vec::new()).is_err());
}

#[test]
fn an_outer_helper_has_256_opens_without_an_answer() {
    let mut mux = outer();
    let opens = |from: u32, to: u32| (from..=to).flat_map(|id| frame(5, id, b"db")).collect::<Vec<u8>>();
    assert_eq!(receive(&mut mux, &opens(1, 256)).len(), 256);
    // An answer counts only when it is written, a RESET of the helper at once.
    mux.answer(1, Some(Refusal::Busy));
    receive(&mut mux, &frame(4, 2, &[]));
    receive(&mut mux, &opens(257, 257));
    let full = |mux: &mut Mux, id| mux.receive(&opens(id, id), &mut Vec::new()).is_err();
    assert!(full(&mut mux, 258));

    let mut mux = outer();
    receive(&mut mux, &opens(1, 256));
    mux.answer(1, Some(Refusal::Busy));
    mux.answer(2, None);
    assert_eq!(mux.next(), [frame(7, 1, &[5]), frame(6, 2, &[])].concat());
    receive(&mut mux, &opens(257, 258));
    assert!(full(&mut mux, 259));
}

#[test]
fn data_of_connections_goes_in_turns() {
    let mut mux = Mux::inner();
    let ids = [mux.open().unwrap(), mux.open().unwrap()];
    mux.next();
    for id in ids {
        assert_eq!(mux.send(id, &[id as u8; 65536]), 65536);
        receive(&mut mux, &frame(6, id, &[]));
    }
    let bytes: Vec<u8> = std::iter::from_fn(|| Some(mux.next()).filter(|bytes| !bytes.is_empty())).flatten().collect();
    let (mut rest, mut order) = (&bytes[..], Vec::new());
    while let [1, high, middle, low, 0, 0, 0, id, after @ ..] = rest {
        order.push(u32::from(*id));
        rest = &after[u32::from_be_bytes([0, *high, *middle, *low]) as usize..];
    }
    assert!(rest.is_empty() && order.len() > 2, "{order:?}");
    assert!(order.chunks(2).all(|turn| turn == ids), "{order:?}");
}

#[test]
fn an_answer_that_crosses_a_reset_is_left_out() {
    for refusal in [None, Some(Refusal::Failed)] {
        let mut mux = outer();
        receive(&mut mux, &frame(5, 1, b"db"));
        mux.answer(1, refusal);
        receive(&mut mux, &frame(4, 1, &[]));
        assert_eq!((mux.next(), mux.is_open(1)), (vec![], false));
    }
    // The host gives an OPEN up: REFUSED and not RESET, also after an OPENED
    // that is not written.
    for answered in [false, true] {
        let mut mux = outer();
        receive(&mut mux, &frame(5, 1, b"db"));
        if answered {
            mux.answer(1, None);
        }
        mux.reset(1);
        assert_eq!(mux.next(), frame(7, 1, &[4]));
    }
}

#[test]
fn ready_after_the_question_for_ports_is_too_late() {
    let mut mux = Mux::inner();
    mux.ask_ports();
    mux.ask_ports();
    assert_eq!(mux.next(), frame(9, 0, &[]), "asked once");
    mux.ask_ports();
    assert_eq!(mux.next(), b"");
    assert_eq!(receive(&mut mux, &frame(8, 0, &[])), []);
    assert_eq!(receive(&mut mux, &frame(9, 0, &[])), [Event::Ports(vec![])]);
    mux.ask_ports();
    assert_eq!(mux.next(), frame(9, 0, &[]), "and again after the answer");
}

#[test]
fn control_frames_go_before_data_that_waits() {
    let mut mux = open_inner();
    mux.open();
    mux.open();
    mux.next();
    receive(&mut mux, &[frame(6, 2, &[]), frame(6, 3, &[])].concat());
    for id in 1..=3 {
        assert_eq!(mux.send(id, &[id as u8; 65536]), 65536);
    }
    mux.next();
    mux.reset(3);
    mux.ask_ports();
    assert!(mux.next().starts_with(&[frame(9, 0, &[]), frame(4, 3, &[])].concat()));
}

/// The helper, written from PROTOCOL.md without a line of the code under test.
/// It checks every frame of the host and does what a helper may do, by chance.
struct Peer {
    outer: bool,
    /// Of the host, not whole.
    input: Vec<u8>,
    connections: BTreeMap<u32, Line>,
    last: u32,
    output: Vec<u8>,
}
#[derive(Default)]
struct Line {
    opened: bool,
    /// Bytes of the host and what may still come.
    got: Vec<u8>,
    unconfirmed: usize,
    host_ended: bool,
    sent: Vec<u8>,
    in_flight: usize,
    ended: bool,
    closed: bool,
    /// By the host, or after REFUSED.
    cut: bool,
}
impl Peer {
    fn read(&mut self, bytes: &[u8]) {
        self.input.extend(bytes);
        while self.input.len() >= 8 {
            let length = usize::from(self.input[1]) << 16 | usize::from(self.input[2]) << 8 | usize::from(self.input[3]);
            if self.input.len() < 8 + length {
                break;
            }
            let frame: Vec<u8> = self.input.drain(..8 + length).collect();
            self.frame(frame[0], u32::from_be_bytes(frame[4..8].try_into().unwrap()), &frame[8..]);
        }
    }
    fn frame(&mut self, kind: u8, id: u32, content: &[u8]) {
        if kind == 5 {
            assert!(!self.outer && content.is_empty() && id == self.last + 1, "OPEN {id} after {}", self.last);
            self.last = id;
            self.connections.insert(id, Line::default());
            return;
        }
        assert!(id >= 1 && id <= self.last);
        let line = self.connections.get_mut(&id).unwrap();
        assert!(!line.cut, "a frame of kind {kind} for {id} after the host closed it");
        match kind {
            1 => {
                assert!(line.opened && !line.host_ended && (1..=65536).contains(&content.len()));
                line.got.extend(content);
                line.unconfirmed += content.len();
                assert!(line.unconfirmed <= 65536, "the window");
            }
            2 => {
                let credit = u32::from_be_bytes(content.try_into().unwrap()) as usize;
                assert!(line.opened && credit > 0 && credit <= line.in_flight);
                line.in_flight -= credit;
            }
            3 => {
                assert!(line.opened && !line.host_ended && content.is_empty());
                line.host_ended = true;
                line.closed |= line.ended;
            }
            4 => {
                assert!(content.is_empty() && (!self.outer || line.opened));
                (line.closed, line.cut) = (true, true);
            }
            6 => {
                assert!(self.outer && !line.opened && content.is_empty());
                line.opened = true;
            }
            7 => {
                assert!(self.outer && !line.opened && matches!(content, [1..=5]));
                (line.closed, line.cut) = (true, true);
            }
            _ => panic!("kind {kind}"),
        }
    }
    fn act(&mut self, random: &mut Random) {
        if self.outer && self.last < 60 && random.below(3) == 0 {
            self.last += 1;
            self.output.extend(frame(5, self.last, if self.last.is_multiple_of(2) { b"db" } else { b"api" }));
            self.connections.insert(self.last, Line::default());
        }
        let live: Vec<u32> = self.connections.iter().filter(|(_, line)| !line.closed).map(|(id, _)| *id).collect();
        let Some(&id) = live.get(random.below(live.len().max(1) as u64) as usize) else { return };
        let line = self.connections.get_mut(&id).unwrap();
        match random.below(12) {
            _ if !line.opened && self.outer => {
                if random.below(20) == 0 {
                    line.closed = true;
                    self.output.extend(frame(4, id, &[]));
                }
            }
            0 if !line.opened => {
                line.closed = true;
                self.output.extend(frame(7, id, &[4]));
            }
            _ if !line.opened => {
                line.opened = true;
                self.output.extend(frame(6, id, &[]));
            }
            0..=5 if !line.ended && line.in_flight < 262144 => {
                let length = (1 + random.below(65536) as usize).min(262144 - line.in_flight);
                let bytes = noise(random, length);
                self.output.extend(frame(1, id, &bytes));
                line.sent.extend(bytes);
                line.in_flight += length;
            }
            6..=9 if line.unconfirmed > 0 && !line.host_ended => {
                let credit = 1 + random.below(line.unconfirmed as u64) as usize;
                self.output.extend(frame(2, id, &(credit as u32).to_be_bytes()));
                line.unconfirmed -= credit;
            }
            10 if !line.ended && random.below(4) == 0 => {
                line.ended = true;
                line.closed |= line.host_ended;
                self.output.extend(frame(3, id, &[]));
            }
            11 if random.below(30) == 0 => {
                line.closed = true;
                self.output.extend(frame(4, id, &[]));
            }
            _ => {}
        }
    }
}
/// What the host has for one connection.
#[derive(Default)]
struct Client {
    sent: Vec<u8>,
    got: Vec<u8>,
    held: usize,
    ended: bool,
    got_end: bool,
    /// By either side.
    cut: bool,
    open: bool,
    waits: bool,
}

/// No two places have the same bytes, for as cheap as that can be.
fn noise(random: &mut Random, length: usize) -> Vec<u8> {
    let start = random.next() as usize;
    (0..length).map(|at| (start.wrapping_add(at).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8).collect()
}

#[test]
fn both_halves_agree_for_any_order_and_any_cut() {
    let seed = std::env::var("HAMN_TEST_SEED").ok().and_then(|seed| seed.parse().ok()).unwrap_or(20_261_224);
    for run in 0..16 {
        let outer = run % 2 == 1;
        let mut random = Random(seed + run);
        let mut mux = if outer { Mux::outer(vec!["api".into(), "db".into()]) } else { Mux::inner() };
        let mut peer = Peer { outer, input: vec![], connections: BTreeMap::new(), last: 0, output: frame(8, 0, &[]) };
        let mut clients: BTreeMap<u32, Client> = BTreeMap::new();
        for step in 0..3000 {
            peer.act(&mut random);
            // The stream is cut anywhere, and at times nothing comes.
            let length = peer.output.len().min(random.below(90_000) as usize);
            let bytes: Vec<u8> = peer.output.drain(..length).collect();
            let mut events = Vec::new();
            mux.receive(&bytes, &mut events).unwrap_or_else(|Broken(why)| panic!("run {run} step {step}: {why}"));
            for event in events {
                match event {
                    Event::Ready => {}
                    Event::Open { id, target } => {
                        assert_eq!(target, usize::from(id % 2 == 0));
                        clients.insert(id, Client::default());
                    }
                    Event::Opened(id) => clients.get_mut(&id).unwrap().open = true,
                    Event::Refused(id, _) | Event::Reset(id) => clients.get_mut(&id).unwrap().cut = true,
                    Event::Data(id, bytes) => {
                        let client = clients.get_mut(&id).unwrap();
                        assert!(!client.cut && !client.got_end);
                        client.held += bytes.len();
                        client.got.extend(bytes);
                        assert!(client.held <= 262144);
                    }
                    Event::Room(id) => assert!(std::mem::take(&mut clients.get_mut(&id).unwrap().waits)),
                    Event::End(id) => clients.get_mut(&id).unwrap().got_end = true,
                    Event::Ports(_) => unreachable!(),
                }
            }
            if !outer && clients.len() < 60 && random.below(4) == 0 {
                clients.insert(mux.open().unwrap(), Client::default());
            }
            for (&id, client) in clients.iter_mut().filter(|(_, client)| !client.cut) {
                match random.below(10) {
                    0 if outer && !client.open => {
                        client.open = random.below(4) > 0;
                        client.cut = !client.open;
                        mux.answer(id, (!client.open).then_some(Refusal::Stopped));
                    }
                    1..=3 if client.open && !client.ended && !client.waits => {
                        let length = random.below(30_000) as usize;
                        let bytes = noise(&mut random, length);
                        let taken = mux.send(id, &bytes);
                        client.sent.extend(&bytes[..taken]);
                        client.waits = taken == 0 && !bytes.is_empty();
                    }
                    4..=6 if client.held > 0 => {
                        let count = 1 + random.below(client.held as u64) as usize;
                        client.held -= count;
                        mux.consumed(id, count);
                    }
                    7 if client.open && !client.ended && random.below(60) == 0 => {
                        client.ended = true;
                        mux.end(id);
                    }
                    8 if random.below(300) == 0 => {
                        client.cut = true;
                        mux.reset(id);
                    }
                    _ => {}
                }
            }
            if random.below(3) == 0 {
                peer.read(&mux.next());
            }
            assert!(mux.connections.values().all(|connection| connection.queue.len() + connection.in_flight <= 65536));
        }
        // What is under way arrives, and both sides know the same.
        loop {
            let bytes = mux.next();
            if bytes.is_empty() {
                break;
            }
            peer.read(&bytes);
        }
        let mut whole = 0;
        for (id, client) in &clients {
            let Some(line) = peer.connections.get(id) else { panic!("{id} was never opened") };
            assert!(client.sent.starts_with(&line.got) && line.sent.starts_with(&client.got), "run {run}, {id}");
            if client.cut {
                continue;
            }
            if client.got_end {
                assert!(client.got == line.sent, "run {run}, {id}: cut before END");
            }
            if line.host_ended {
                assert!(client.sent == line.got, "run {run}, {id}: cut before END");
                whole += usize::from(client.got_end);
            }
        }
        assert!(whole > 0, "run {run}: no connection went through as a whole");
    }
}
