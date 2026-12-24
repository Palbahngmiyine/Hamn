//! The host's side of guest/helper/PROTOCOL.md for one helper: bytes in,
//! events and bytes out. No I/O, no clock. Never waits and never grows beyond
//! 64 KiB for each open connection and one frame.
//!
//! What is to be said about a connection is remembered as its state and written
//! by [`Mux::next`], never queued: so memory is bounded however long the helper
//! does not read, also when connections come and go meanwhile.
//!
//! An `Err` is final: the stream has to be cut and the service has failed.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const DATA: u8 = 1;
const CREDIT: u8 = 2;
const END: u8 = 3;
const RESET: u8 = 4;
const OPEN: u8 = 5;
const OPENED: u8 = 6;
const REFUSED: u8 = 7;
const READY: u8 = 8;
const PORTS: u8 = 9;

pub const HEADER: usize = 8;
/// The content of one DATA frame.
pub const DATA_MAX: usize = 65536;
/// What may be under way without a CREDIT, for each connection.
const TO_HELPER: usize = 65536;
pub const FROM_HELPER: usize = 262144;
/// One CREDIT for every quarter of the window, not for every small write.
const CREDIT_FROM: usize = FROM_HELPER / 4;
/// The content of a DATA frame from here: small, so that connections take turns.
const PIECE: usize = 16384;
/// `next` begins no other frame beyond this, because a control frame cannot
/// overtake what `next` has given out.
const BATCH: usize = 65536;
/// OPENs without an answer that a helper may have sent.
const UNANSWERED_MAX: usize = 256;
const NAME_MAX: usize = 63;
const PORTS_MAX: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotAllowed = 1,
    Stopped = 2,
    Refused = 3,
    Failed = 4,
    Busy = 5,
}
impl Refusal {
    const ALL: [Self; 5] = [Self::NotAllowed, Self::Stopped, Self::Refused, Self::Failed, Self::Busy];

    /// As clients, other services and `vm status` read it.
    pub fn word(self) -> &'static str {
        match self {
            Self::NotAllowed => "notAllowed",
            Self::Stopped => "stopped",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Busy => "busy",
        }
    }
    pub fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|refusal| refusal.word() == word)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Not after `ask_ports`: it comes too late then.
    Ready,
    Ports(Vec<u16>),
    /// Outer only: the service opened a connection to `connects[target]`.
    Open {
        id: u32,
        target: usize,
    },
    Opened(u32),
    Refused(u32, Refusal),
    Data(u32, Vec<u8>),
    /// `send` takes bytes again.
    Room(u32),
    End(u32),
    Reset(u32),
}
#[derive(Debug, PartialEq, Eq)]
pub struct Broken(pub &'static str);

/// Not closed. PROTOCOL.md 4 says when a number is.
#[derive(Default)]
struct Connection {
    /// OPENED came or was written.
    opened: bool,
    queue: VecDeque<u8>,
    /// Written without a CREDIT.
    in_flight: usize,
    wants_room: bool,
    /// `end` was called, and END was written.
    ending: bool,
    end_written: bool,
    /// Received without a CREDIT, and how much of it was passed on.
    unconfirmed: usize,
    passed_on: usize,
    ended: bool,
}

#[derive(PartialEq, Eq)]
enum Asking {
    No,
    Due,
    Written,
}

pub struct Mux {
    /// `None`: the inner helper.
    targets: Option<Vec<String>>,
    connections: BTreeMap<u32, Connection>,
    /// The number of the last OPEN, and of the last that was written. An inner
    /// number between them that is not in `connections` was given up before
    /// the helper heard of it. It is told both then, since no number may be
    /// left out.
    last: u32,
    written: u32,
    /// What closed or answers a number and is not written yet.
    resets: BTreeSet<u32>,
    answers: BTreeMap<u32, Option<Refusal>>,
    /// The connection that got the last DATA frame.
    turn: u32,

    ready: bool,
    asking: Asking,
    ports_came: bool,

    /// An unfinished frame, without the content of DATA.
    head: Vec<u8>,
    /// Whose DATA is coming, and how much is left of it.
    data: Option<(u32, usize)>,
}

fn put_header(out: &mut Vec<u8>, kind: u8, id: u32, length: usize) {
    out.extend((length as u32 | u32::from(kind) << 24).to_be_bytes());
    out.extend(id.to_be_bytes());
}
fn put(out: &mut Vec<u8>, kind: u8, id: u32, content: &[u8]) {
    put_header(out, kind, id, content.len());
    out.extend(content);
}
fn number(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("four bytes"))
}

impl Mux {
    pub fn inner() -> Self {
        Self {
            targets: None,
            connections: BTreeMap::new(),
            last: 0,
            written: 0,
            resets: BTreeSet::new(),
            answers: BTreeMap::new(),
            turn: 0,
            ready: false,
            asking: Asking::No,
            ports_came: false,
            head: Vec::new(),
            data: None,
        }
    }
    pub fn outer(targets: Vec<String>) -> Self {
        Self { targets: Some(targets), ..Self::inner() }
    }

    /// Payload of standard output, cut anywhere.
    pub fn receive(&mut self, mut bytes: &[u8], events: &mut Vec<Event>) -> Result<(), Broken> {
        while !bytes.is_empty() {
            if let Some((id, left)) = self.data {
                let (piece, rest) = bytes.split_at(left.min(bytes.len()));
                bytes = rest;
                self.data = (left > piece.len()).then_some((id, left - piece.len()));
                if self.connections.contains_key(&id) {
                    events.push(Event::Data(id, piece.to_vec()));
                }
                continue;
            }
            let content = if self.head.len() < HEADER { 0 } else { self.head_length() };
            let missing = HEADER + content - self.head.len();
            let (piece, rest) = bytes.split_at(missing.min(bytes.len()));
            bytes = rest;
            self.head.extend(piece);
            if piece.len() < missing {
                break;
            }
            if content == 0 {
                self.check_form()?;
                if self.head[0] != DATA && self.head_length() > 0 {
                    continue;
                }
            }
            let head = std::mem::take(&mut self.head);
            self.accept(head[0], number(&head[4..HEADER]), &head, events)?;
        }
        Ok(())
    }
    fn head_length(&self) -> usize {
        (number(&self.head[..4]) & 0xff_ffff) as usize
    }
    /// Kind, length and whether it has a number, before any content comes.
    fn check_form(&self) -> Result<(), Broken> {
        let (length, inner) = (self.head_length(), self.targets.is_none());
        let valid = match self.head[0] {
            DATA => (1..=DATA_MAX).contains(&length),
            CREDIT => length == 4,
            END | RESET | READY => length == 0,
            OPEN => !inner && (1..=NAME_MAX).contains(&length),
            OPENED => inner && length == 0,
            REFUSED => inner && length == 1,
            PORTS => inner && length <= 2 * PORTS_MAX && length.is_multiple_of(2),
            _ => return Err(Broken("a frame of an unknown kind")),
        };
        if !valid {
            return Err(Broken("a frame with a wrong length or in the wrong direction"));
        }
        if (number(&self.head[4..HEADER]) == 0) != matches!(self.head[0], READY | PORTS) {
            return Err(Broken("a frame with a wrong number"));
        }
        Ok(())
    }
    /// A whole frame, but for DATA only its header.
    fn accept(&mut self, kind: u8, id: u32, frame: &[u8], events: &mut Vec<Event>) -> Result<(), Broken> {
        let content = &frame[HEADER..];
        match kind {
            READY => return self.accept_ready(events),
            PORTS => return self.accept_ports(content, events),
            OPEN => return self.accept_open(id, content, events),
            _ => {}
        }
        if id > self.written {
            return Err(Broken("a frame for a connection that was never opened"));
        }
        let credit = if kind == CREDIT { number(content) as usize } else { 0 };
        if kind == CREDIT && credit == 0 {
            return Err(Broken("a CREDIT of 0"));
        }
        let refusal = if kind == REFUSED {
            let known = Refusal::ALL.into_iter().find(|refusal| *refusal as u8 == content[0]);
            Some(known.ok_or(Broken("a refusal for an unknown reason"))?)
        } else {
            None
        };
        let length = (number(&frame[..4]) & 0xff_ffff) as usize;
        if kind == DATA {
            self.data = Some((id, length));
        }
        let inner = self.targets.is_none();
        let Some(connection) = self.connections.get_mut(&id) else {
            if kind == RESET {
                self.answers.remove(&id);
                self.resets.remove(&id);
            }
            return Ok(());
        };
        match kind {
            DATA => {
                if !connection.opened || connection.ended {
                    return Err(Broken("DATA before OPENED or after END"));
                }
                if length > FROM_HELPER - connection.unconfirmed {
                    return Err(Broken("more DATA than the window allows"));
                }
                connection.unconfirmed += length;
            }
            CREDIT => {
                if credit > connection.in_flight {
                    return Err(Broken("a CREDIT for more than was sent"));
                }
                connection.in_flight -= credit;
                if std::mem::take(&mut connection.wants_room) {
                    events.push(Event::Room(id));
                }
            }
            END => {
                if !connection.opened || connection.ended {
                    return Err(Broken("END before OPENED or twice"));
                }
                connection.ended = true;
                events.push(Event::End(id));
                if connection.end_written {
                    self.connections.remove(&id);
                }
            }
            RESET => {
                // Only the side that asks may give up before the answer.
                if inner && !connection.opened {
                    return Err(Broken("RESET in place of an answer"));
                }
                self.connections.remove(&id);
                self.answers.remove(&id);
                events.push(Event::Reset(id));
            }
            _ if connection.opened => return Err(Broken("a second answer")),
            _ => match refusal {
                Some(refusal) => {
                    self.connections.remove(&id);
                    events.push(Event::Refused(id, refusal));
                }
                None => {
                    connection.opened = true;
                    events.push(Event::Opened(id));
                }
            },
        }
        Ok(())
    }
    fn accept_ready(&mut self, events: &mut Vec<Event>) -> Result<(), Broken> {
        if self.ready || self.ports_came {
            return Err(Broken("READY twice or after PORTS"));
        }
        self.ready = true;
        if self.asking == Asking::No {
            events.push(Event::Ready);
        }
        Ok(())
    }
    fn accept_ports(&mut self, content: &[u8], events: &mut Vec<Event>) -> Result<(), Broken> {
        if self.asking != Asking::Written {
            return Err(Broken("PORTS that nobody asked for"));
        }
        let ports: Vec<u16> = content.chunks(2).map(|port| u16::from_be_bytes([port[0], port[1]])).collect();
        if ports.first() == Some(&0) || !ports.is_sorted_by(|a, b| a < b) {
            return Err(Broken("PORTS out of order"));
        }
        (self.asking, self.ports_came) = (Asking::No, true);
        events.push(Event::Ports(ports));
        Ok(())
    }
    fn accept_open(&mut self, id: u32, name: &[u8], events: &mut Vec<Event>) -> Result<(), Broken> {
        if !self.ready {
            return Err(Broken("OPEN before READY"));
        }
        if self.last.checked_add(1) != Some(id) {
            return Err(Broken("an OPEN out of order"));
        }
        let targets = self.targets.as_deref().unwrap_or_default();
        let target = targets.iter().position(|target| target.as_bytes() == name);
        let target = target.ok_or(Broken("an OPEN for a target that is not in connects"))?;
        let unanswered = self.connections.values().filter(|connection| !connection.opened).count()
            + self.answers.values().flatten().count();
        if unanswered >= UNANSWERED_MAX {
            return Err(Broken("too many OPENs without an answer"));
        }
        (self.last, self.written) = (id, id);
        self.connections.insert(id, Connection::default());
        events.push(Event::Open { id, target });
        Ok(())
    }

    /// Inner only. `None`: the numbers are used up.
    pub fn open(&mut self) -> Option<u32> {
        self.last = self.last.checked_add(1)?;
        self.connections.insert(self.last, Connection::default());
        Some(self.last)
    }
    /// Outer only: OPENED or REFUSED. Nothing for a number closed meanwhile.
    pub fn answer(&mut self, id: u32, refusal: Option<Refusal>) {
        if self.connections.get(&id).is_none_or(|connection| connection.opened) {
            return;
        }
        self.answers.insert(id, refusal);
        if refusal.is_some() {
            self.connections.remove(&id);
        }
    }
    pub fn ask_ports(&mut self) {
        if self.asking == Asking::No {
            self.asking = Asking::Due;
        }
    }
    /// How much of `bytes` it took: 0 without room, then `Room` follows. What
    /// comes before the answer to OPEN is kept until it is there. A closed
    /// number, or one after `end`, takes nothing and has no `Room`.
    pub fn send(&mut self, id: u32, bytes: &[u8]) -> usize {
        let Some(connection) = self.connections.get_mut(&id).filter(|connection| !connection.ending) else {
            return 0;
        };
        let taken = bytes.len().min(TO_HELPER - connection.in_flight - connection.queue.len());
        connection.queue.extend(&bytes[..taken]);
        connection.wants_room = taken == 0 && !bytes.is_empty();
        taken
    }
    /// After everything that `send` took. Once.
    pub fn end(&mut self, id: u32) {
        if let Some(connection) = self.connections.get_mut(&id) {
            connection.ending = true;
        }
    }
    /// Drops what `send` took and is not written. An OPEN of the helper that has
    /// no answer yet is refused by it.
    pub fn reset(&mut self, id: u32) {
        let Some(connection) = self.connections.remove(&id) else { return };
        if self.targets.is_some() && !connection.opened {
            self.answers.insert(id, Some(Refusal::Failed));
        } else if id <= self.written {
            self.resets.insert(id);
        }
    }
    /// The client took `count` bytes of `Data`.
    pub fn consumed(&mut self, id: u32, count: usize) {
        if let Some(connection) = self.connections.get_mut(&id) {
            connection.passed_on += count;
        }
    }

    /// The next bytes for the helper, control frames first and then the
    /// connections in turn; empty when there is nothing. To be written before
    /// the next call: only what is still here can be left out or overtaken.
    pub fn next(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        self.put_control(&mut out);
        self.put_data(&mut out);
        out
    }
    fn put_control(&mut self, out: &mut Vec<u8>) {
        if self.asking == Asking::Due {
            self.asking = Asking::Written;
            put(out, PORTS, 0, &[]);
        }
        // Before OPEN: they free a place at the helper.
        while out.len() < BATCH
            && let Some(id) = self.resets.pop_first()
        {
            put(out, RESET, id, &[]);
        }
        while out.len() < BATCH
            && let Some((id, refusal)) = self.answers.pop_first()
        {
            match refusal {
                Some(refusal) => put(out, REFUSED, id, &[refusal as u8]),
                None => {
                    self.connections.get_mut(&id).expect("an accepted one is open").opened = true;
                    put(out, OPENED, id, &[]);
                }
            }
        }
        while out.len() < BATCH && self.written < self.last {
            self.written += 1;
            put(out, OPEN, self.written, &[]);
            if !self.connections.contains_key(&self.written) {
                put(out, RESET, self.written, &[]);
            }
        }
        self.connections.retain(|&id, connection| {
            if connection.passed_on >= CREDIT_FROM && !connection.ended {
                put(out, CREDIT, id, &(connection.passed_on as u32).to_be_bytes());
                connection.unconfirmed -= std::mem::take(&mut connection.passed_on);
            }
            if connection.opened && connection.ending && !connection.end_written && connection.queue.is_empty() {
                put(out, END, id, &[]);
                connection.end_written = true;
            }
            !(connection.end_written && connection.ended)
        });
    }
    fn put_data(&mut self, out: &mut Vec<u8>) {
        while out.len() < BATCH {
            let ready = |(_, connection): &(&u32, &mut Connection)| connection.opened && !connection.queue.is_empty();
            let (before, after) = (..=self.turn, (std::ops::Bound::Excluded(self.turn), std::ops::Bound::Unbounded));
            let next = match self.connections.range_mut(after).find(ready) {
                Some(next) => Some(next),
                None => self.connections.range_mut(before).find(ready),
            };
            let Some((&id, connection)) = next else { return };
            self.turn = id;
            let length = connection.queue.len().min(PIECE);
            put_header(out, DATA, id, length);
            let (front, back) = connection.queue.as_slices();
            let front = &front[..length.min(front.len())];
            out.extend(front);
            out.extend(&back[..length - front.len()]);
            connection.queue.drain(..length);
            connection.in_flight += length;
            // A quiet connection keeps no memory.
            if connection.queue.is_empty() {
                connection.queue = VecDeque::new();
            }
        }
    }

    /// Whether it is neither closed nor refused. It is closed only when the END
    /// of `end` was given out by `next`.
    pub fn is_open(&self, id: u32) -> bool {
        self.connections.contains_key(&id)
    }
    /// Numbers that are neither closed nor refused.
    pub fn open_count(&self) -> usize {
        self.connections.len()
    }
}

#[cfg(test)]
#[path = "mux_tests.rs"]
mod tests;
