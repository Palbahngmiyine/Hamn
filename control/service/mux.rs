//! The host's side of guest/helper/PROTOCOL.md for one helper: bytes in,
//! events and bytes out. No I/O, no clock. Never waits and never grows beyond
//! 64 KiB for each open connection and one frame.
//!
//! An `Err` is final: the stream has to be cut and the service has failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotAllowed = 1,
    Stopped = 2,
    Refused = 3,
    Failed = 4,
    Busy = 5,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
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

pub struct Mux {
    _private: (),
}
impl Mux {
    pub fn inner() -> Self {
        todo!()
    }
    pub fn outer(_targets: Vec<String>) -> Self {
        todo!()
    }
    /// Payload of standard output, cut anywhere.
    pub fn receive(&mut self, _bytes: &[u8], _events: &mut Vec<Event>) -> Result<(), Broken> {
        todo!()
    }
    /// Inner only. `None`: the numbers are used up.
    pub fn open(&mut self) -> Option<u32> {
        todo!()
    }
    /// Outer only: OPENED or REFUSED. Nothing for a number closed meanwhile.
    pub fn answer(&mut self, _id: u32, _refusal: Option<Refusal>) {
        todo!()
    }
    pub fn ask_ports(&mut self) {
        todo!()
    }
    /// How much of `bytes` it took: 0 without room, then `Room` follows.
    pub fn send(&mut self, _id: u32, _bytes: &[u8]) -> usize {
        todo!()
    }
    pub fn end(&mut self, _id: u32) {
        todo!()
    }
    pub fn reset(&mut self, _id: u32) {
        todo!()
    }
    /// The client took `count` bytes of `Data`.
    pub fn consumed(&mut self, _id: u32, _count: usize) {
        todo!()
    }
    /// The next bytes for the helper, control frames first and then the
    /// connections in turn; empty when there is nothing.
    pub fn next(&mut self) -> Vec<u8> {
        todo!()
    }
    /// Numbers that are neither closed nor refused.
    pub fn open_count(&self) -> usize {
        todo!()
    }
}
