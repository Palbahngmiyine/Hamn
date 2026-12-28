//! What the connection helper does in the fake engine: guest/helper/PROTOCOL.md
//! written a second time, for the helper's side and without a look at `mux.rs`,
//! so that one mistake does not hide in both. It checks all that the host sends
//! and ends with 3 where the real one does.
use super::Core;
use std::collections::BTreeMap;
use tokio::sync::{mpsc, oneshot};

const TO_HOST: usize = 262_144;
const TO_HELPER: usize = 65_536;
const PIECE: usize = 16_384;

const DATA: u8 = 1;
const CREDIT: u8 = 2;
const END: u8 = 3;
const RESET: u8 = 4;
const OPEN: u8 = 5;
const OPENED: u8 = 6;
const REFUSED: u8 = 7;
const READY: u8 = 8;
const PORTS: u8 = 9;

pub fn frame(kind: u8, id: u32, content: &[u8]) -> Vec<u8> {
    let length = (content.len() as u32).to_be_bytes();
    [&[kind], &length[1..], &id.to_be_bytes(), content].concat()
}

/// A connection that the service makes to a target.
pub struct Outgoing {
    pub target: String,
    pub bytes: Vec<u8>,
    /// What came of it, for the root disk of the service.
    pub told: oneshot::Sender<String>,
}

#[derive(Default)]
struct Flow {
    answered: bool,
    closed: bool,
    /// Sent to the host, and not confirmed by it.
    out: usize,
    /// Received, and not confirmed to the host.
    received: usize,
    /// Received and passed on, and not confirmed yet.
    passed: usize,
    host_ended: bool,
    ended: bool,
    /// The service behind it has ended.
    gone: bool,
    /// For the host, and whether END follows it.
    pending: Vec<u8>,
    last: bool,
    heard: Vec<u8>,
    told: Option<oneshot::Sender<String>>,
}
impl Flow {
    fn close(&mut self, how: String) {
        self.closed = true;
        self.pending.clear();
        if let Some(told) = self.told.take() {
            let _ = told.send(how);
        }
    }
}

/// All connections of one helper. The service behind an inner one sends back
/// what it gets.
pub struct Flows {
    inner: bool,
    /// Whether the service takes connections, and the ports for PORTS.
    pub serves: bool,
    pub ports: Vec<u16>,
    asked: bool,
    last: u32,
    flows: BTreeMap<u32, Flow>,
    bytes: Vec<u8>,
    /// For the host.
    pub out: Vec<u8>,
}
impl Flows {
    pub fn new(inner: bool) -> Self {
        Self {
            inner,
            serves: true,
            ports: Vec::new(),
            asked: false,
            last: 0,
            flows: BTreeMap::new(),
            bytes: Vec::new(),
            out: Vec::new(),
        }
    }
    fn say(&mut self, kind: u8, id: u32, content: &[u8]) {
        self.out.extend(frame(kind, id, content));
    }
    /// READY, unless the host has given up waiting for it.
    pub fn ready(&mut self) {
        if !self.asked {
            self.say(READY, 0, &[]);
        }
    }
    pub fn open(&mut self, outgoing: Outgoing) {
        self.last += 1;
        self.say(OPEN, self.last, outgoing.target.as_bytes());
        let flow = Flow { pending: outgoing.bytes, last: true, told: Some(outgoing.told), ..Default::default() };
        self.flows.insert(self.last, flow);
    }
    /// The service has ended, and its kernel has closed what it had open: with
    /// an end where it had read and written everything, else with a reset. What
    /// comes for it later is thrown away and confirmed.
    pub fn service_ended(&mut self) {
        for (id, flow) in self.flows.iter_mut().filter(|(_, flow)| !flow.closed && !flow.gone) {
            flow.gone = true;
            if flow.pending.is_empty() && !flow.ended {
                flow.ended = true;
                self.out.extend(frame(END, *id, &[]));
            } else if !flow.pending.is_empty() {
                flow.close("reset".into());
                self.out.extend(frame(RESET, *id, &[]));
            }
        }
    }
    /// Bytes of the host, cut anywhere. An `Err` is a breach of the protocol.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        self.bytes.extend_from_slice(bytes);
        while let Some((header, _)) = self.bytes.split_first_chunk::<8>() {
            let kind = header[0];
            let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
            let id = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
            self.check(kind, id, length)?;
            if self.bytes.len() < 8 + length {
                break;
            }
            let content = self.bytes[8..8 + length].to_vec();
            self.bytes.drain(..8 + length);
            self.take(kind, id, &content)?;
            self.pump(id);
        }
        Ok(())
    }
    /// What the eight bytes alone show to be wrong.
    fn check(&self, kind: u8, id: u32, length: usize) -> Result<(), &'static str> {
        let fits = match kind {
            DATA => (1..=65_536).contains(&length),
            CREDIT => length == 4,
            END | RESET => length == 0,
            OPEN | PORTS => self.inner && length == 0,
            OPENED => !self.inner && length == 0,
            REFUSED => !self.inner && length == 1,
            _ => false,
        };
        if !fits {
            return Err("a frame of no known form");
        }
        match (kind, self.flows.get(&id)) {
            (PORTS, _) => (id == 0).then_some(()).ok_or("PORTS with a number"),
            (OPEN, _) => (id != 0 && id == self.last + 1).then_some(()).ok_or("OPEN out of turn"),
            (_, None) => Err("a number that was never opened"),
            (_, Some(flow)) if flow.closed => Ok(()),
            (OPENED, Some(flow)) => (!flow.answered).then_some(()).ok_or("a second answer"),
            (REFUSED, _) => Ok(()),
            (_, Some(flow)) if !flow.answered => Err("a frame before the answer"),
            (DATA, Some(flow)) if flow.host_ended => Err("DATA after END"),
            (DATA, Some(flow)) if flow.received + length > TO_HELPER => Err("DATA beyond the window"),
            (END, Some(flow)) if flow.host_ended => Err("a second END"),
            _ => Ok(()),
        }
    }
    fn take(&mut self, kind: u8, id: u32, content: &[u8]) -> Result<(), &'static str> {
        match kind {
            PORTS => {
                self.asked = true;
                let ports: Vec<u8> = self.ports.iter().flat_map(|port| port.to_be_bytes()).collect();
                self.say(PORTS, 0, &ports);
                return Ok(());
            }
            OPEN => {
                self.last = id;
                let flow = Flow { answered: true, closed: !self.serves, ..Default::default() };
                self.flows.insert(id, flow);
                match self.serves {
                    true => self.say(OPENED, id, &[]),
                    false => self.say(REFUSED, id, &[4]),
                }
                return Ok(());
            }
            _ => {}
        }
        let flow = self.flows.get_mut(&id).unwrap();
        match kind {
            CREDIT => {
                let count = u32::from_be_bytes(content.try_into().unwrap()) as usize;
                if count == 0 || !flow.closed && count > flow.out {
                    return Err("CREDIT for what was not sent");
                }
                flow.out = flow.out.saturating_sub(count);
            }
            REFUSED if !(1..=5).contains(&content[0]) => return Err("REFUSED without a known reason"),
            _ if flow.closed => {}
            REFUSED if flow.answered => return Err("a second answer"),
            DATA if flow.gone => {
                flow.received += content.len();
                flow.passed += content.len();
            }
            DATA => {
                flow.received += content.len();
                match self.inner {
                    true => flow.pending.extend_from_slice(content),
                    false => {
                        flow.heard.extend_from_slice(content);
                        flow.passed += content.len();
                    }
                }
            }
            END => {
                flow.host_ended = true;
                flow.last = true;
            }
            RESET => flow.close("reset".into()),
            OPENED => flow.answered = true,
            _ => flow.close(format!("refused {}", content[0])),
        }
        Ok(())
    }
    /// Sends what the windows allow.
    fn pump(&mut self, id: u32) {
        let Some(mut flow) = self.flows.remove(&id) else { return };
        while flow.answered && !flow.closed && !flow.pending.is_empty() && flow.out < TO_HOST {
            let count = flow.pending.len().min(PIECE).min(TO_HOST - flow.out);
            let piece: Vec<u8> = flow.pending.drain(..count).collect();
            self.say(DATA, id, &piece);
            flow.out += count;
            // The service has read it when it can send it back.
            flow.passed += if self.inner { count } else { 0 };
        }
        if flow.passed >= PIECE && !flow.host_ended && !flow.closed {
            self.say(CREDIT, id, &(flow.passed as u32).to_be_bytes());
            flow.received -= flow.passed;
            flow.passed = 0;
        }
        if flow.answered && flow.last && flow.pending.is_empty() && !flow.ended && !flow.closed {
            self.say(END, id, &[]);
            flow.ended = true;
        }
        if flow.ended && flow.host_ended && !flow.closed {
            let heard = String::from_utf8_lossy(&flow.heard).into_owned();
            flow.close(format!("said {heard}"));
        }
        self.flows.insert(id, flow);
    }
}

/// What a helper gets and where it writes.
pub struct Streams {
    pub input: mpsc::Receiver<Vec<u8>>,
    /// Never waits, since a helper reads also while nobody reads it.
    pub output: mpsc::UnboundedSender<Vec<u8>>,
}

/// `inner PORT` in the network of `service`. The status, and a line for
/// standard error.
pub async fn inner(core: &Core, service: &str, port: u16, mut streams: Streams) -> (i64, &'static str) {
    let mut changed = core.changed.subscribe();
    let mut flows = Flows::new(true);
    let mut ready = false;
    loop {
        (flows.serves, flows.ports) = core.serves(service, port);
        if flows.serves && !ready {
            ready = true;
            flows.ready();
        }
        if !core.runs(service) {
            flows.service_ended();
        }
        let _ = streams.output.send(std::mem::take(&mut flows.out));
        tokio::select! {
            bytes = streams.input.recv() => match bytes {
                None => return (0, ""),
                Some(bytes) => {
                    (flows.serves, flows.ports) = core.serves(service, port);
                    if let Err(reason) = flows.receive(&bytes) {
                        return (3, reason);
                    }
                }
            },
            _ = changed.changed() => {}
        }
    }
}

/// `outer ADDRESS:PORT=NAME ...`, whose addresses are open.
pub async fn outer(mut calls: mpsc::UnboundedReceiver<Outgoing>, mut streams: Streams) -> (i64, &'static str) {
    let mut flows = Flows::new(false);
    flows.ready();
    loop {
        let _ = streams.output.send(std::mem::take(&mut flows.out));
        tokio::select! {
            bytes = streams.input.recv() => match bytes {
                None => return (0, ""),
                Some(bytes) => if let Err(reason) = flows.receive(&bytes) {
                    return (3, reason);
                },
            },
            Some(outgoing) = calls.recv() => flows.open(outgoing),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("../../../guest/tests/helper_frame_golden.h");

    /// Every number and every letter in quotes, in order.
    fn numbers(mut text: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        while let Some(first) = text.chars().next() {
            let end = match first {
                '\'' => 3,
                '0'..='9' => text.find(|character: char| !character.is_ascii_alphanumeric()).unwrap_or(text.len()),
                _ => 1,
            };
            match first {
                '\'' => bytes.push(text.as_bytes()[1]),
                '0'..='9' => bytes.push(match text[..end].strip_prefix("0x") {
                    Some(hex) => u8::from_str_radix(hex, 16).unwrap(),
                    None => text[..end].parse().unwrap(),
                }),
                _ => {}
            }
            text = &text[end..];
        }
        bytes
    }
    /// The bytes of one array.
    fn golden(name: &str) -> Vec<u8> {
        let (_, rest) = GOLDEN.split_once(&format!(" {name}[")).unwrap_or_else(|| panic!("no {name}"));
        let (_, rest) = rest.split_once('{').unwrap();
        numbers(&rest[..rest.find("};").unwrap()])
    }
    /// Name and bytes of each case.
    fn malformed(name: &str) -> Vec<(String, Vec<u8>)> {
        let (_, rest) = GOLDEN.split_once(&format!(" {name}[] = {{")).unwrap();
        let cases = rest[..rest.find("};").unwrap()].split("{ \"").skip(1).map(|case| {
            let (what, rest) = case.split_once('"').unwrap();
            let (_, bytes) = rest.split_once('{').unwrap();
            (what.to_owned(), numbers(bytes))
        });
        cases.collect()
    }
    fn outgoing(target: &str) -> (Outgoing, oneshot::Receiver<String>) {
        let (told, said) = oneshot::channel();
        (Outgoing { target: target.into(), bytes: b"ask".to_vec(), told }, said)
    }

    #[test]
    fn frames_are_the_golden_bytes() {
        for (name, frame) in [
            ("GOLDEN_CREDIT_17185", frame(CREDIT, 1, &17_185u32.to_be_bytes())),
            ("GOLDEN_END", frame(END, 1, &[])),
            ("GOLDEN_RESET", frame(RESET, 1, &[])),
            ("GOLDEN_OPEN", frame(OPEN, 1, &[])),
            ("GOLDEN_OPEN_DB", frame(OPEN, 1, b"db")),
            ("GOLDEN_OPENED", frame(OPENED, 1, &[])),
            ("GOLDEN_REFUSED_FAILED", frame(REFUSED, 1, &[4])),
            ("GOLDEN_REFUSED_BUSY", frame(REFUSED, 1, &[5])),
            ("GOLDEN_READY", frame(READY, 0, &[])),
            ("GOLDEN_ASK_PORTS", frame(PORTS, 0, &[])),
            ("GOLDEN_PORTS_80_8080", frame(PORTS, 0, &[0, 80, 0x1f, 0x90])),
            ("GOLDEN_DATA_65536", frame(DATA, 1, &[0; 65_536])[..8].to_vec()),
            ("GOLDEN_DATA_2748", frame(DATA, 0x0123_4567, &[0; 2748])[..8].to_vec()),
        ] {
            assert_eq!(frame, golden(name), "{name}");
        }
    }

    /// The service sends back all it gets, so its bytes tell what arrived,
    /// however the stream was cut.
    #[test]
    fn a_golden_stream_is_understood_at_every_cut() {
        let stream = golden("GOLDEN_STREAM");
        let run = |cuts: &[&[u8]]| {
            let mut flows = Flows::new(true);
            flows.ports = vec![80, 8080];
            for id in [1, 2] {
                flows.receive(&frame(OPEN, id, &[])).unwrap();
            }
            for _ in 0..4 {
                flows.receive(&frame(DATA, 1, &[7; PIECE])).unwrap();
            }
            flows.out.clear();
            for bytes in cuts {
                flows.receive(bytes).unwrap();
            }
            flows.out
        };
        let expected = [
            frame(DATA, 1, b"hello"),
            frame(DATA, 2, b"db"),
            frame(DATA, 1, b", world"),
            frame(END, 1, &[]),
            frame(OPENED, 3, &[]),
            frame(PORTS, 0, &[0, 80, 0x1f, 0x90]),
        ];
        for cut in 0..=stream.len() {
            assert_eq!(run(&[&stream[..cut], &stream[cut..]]), expected.concat(), "cut at {cut}");
        }
    }

    #[test]
    fn what_breaks_the_protocol_is_found_at_its_last_byte() {
        let inner = || {
            let mut flows = Flows::new(true);
            for id in 1..=3 {
                flows.receive(&frame(OPEN, id, &[])).unwrap();
            }
            flows.receive(&[frame(RESET, 1, &[]), frame(DATA, 2, b"x")].concat()).unwrap();
            flows
        };
        let outer = || {
            let mut flows = Flows::new(false);
            for _ in 1..=3 {
                flows.open(outgoing("db").0);
            }
            flows.receive(&[frame(REFUSED, 1, &[5]), frame(OPENED, 2, &[])].concat()).unwrap();
            flows
        };
        let mut seen = 0;
        for (what, bytes) in malformed("GOLDEN_MALFORMED_INNER") {
            // Here an OPEN is answered at once, so no number waits for one.
            if what.contains("before OPENED") {
                continue;
            }
            let mut flows = inner();
            if what == "END twice" || what == "DATA after END" {
                // With both ends the connection would be over.
                let flow = flows.flows.get_mut(&2).unwrap();
                (flow.out, flow.pending) = (TO_HOST, b"more".to_vec());
            }
            flows.receive(&bytes[..bytes.len() - 1]).unwrap_or_else(|reason| panic!("{what}: too early: {reason}"));
            assert!(flows.receive(&bytes[bytes.len() - 1..]).is_err(), "{what}");
            seen += 1;
        }
        for (what, bytes) in malformed("GOLDEN_MALFORMED_OUTER") {
            let mut flows = outer();
            flows.receive(&bytes[..bytes.len() - 1]).unwrap_or_else(|reason| panic!("{what}: too early: {reason}"));
            assert!(flows.receive(&bytes[bytes.len() - 1..]).is_err(), "{what}");
            seen += 1;
        }
        assert_eq!(seen, 36 + 13);
    }

    #[test]
    fn a_full_window_stops_the_service_and_credit_moves_it() {
        let mut flows = Flows::new(true);
        flows.receive(&frame(OPEN, 1, &[])).unwrap();
        let mut sent = 0;
        // Nothing of what comes back is confirmed.
        while flows.flows[&1].received + PIECE <= TO_HELPER {
            flows.receive(&frame(DATA, 1, &[1; PIECE])).unwrap();
            sent += PIECE;
        }
        assert_eq!((sent, flows.flows[&1].out), (TO_HOST + TO_HELPER, TO_HOST));
        flows.out.clear();
        assert!(flows.receive(&frame(DATA, 1, &[1])).is_err());

        let mut flows = Flows::new(true);
        flows.receive(&frame(OPEN, 1, &[])).unwrap();
        for _ in 0..TO_HOST / PIECE + 1 {
            flows.receive(&frame(DATA, 1, &[1; PIECE])).unwrap();
        }
        flows.out.clear();
        flows.receive(&frame(CREDIT, 1, &(PIECE as u32).to_be_bytes())).unwrap();
        let moved = [frame(DATA, 1, &[1; PIECE]), frame(CREDIT, 1, &(PIECE as u32).to_be_bytes())];
        assert_eq!(flows.out, moved.concat());
    }

    #[tokio::test]
    async fn an_outgoing_connection_tells_what_came_of_it() {
        for (answer, told) in [
            (vec![frame(OPENED, 1, &[]), frame(DATA, 1, b"yes"), frame(END, 1, &[])], "said yes"),
            (vec![frame(REFUSED, 1, &[2])], "refused 2"),
            (vec![frame(OPENED, 1, &[]), frame(DATA, 1, b"ye"), frame(RESET, 1, &[])], "reset"),
        ] {
            let mut flows = Flows::new(false);
            let (call, said) = outgoing("db");
            flows.open(call);
            assert_eq!(flows.out, frame(OPEN, 1, b"db"));
            flows.receive(&answer.concat()).unwrap();
            assert_eq!(said.await.unwrap(), told);
        }
    }
}
