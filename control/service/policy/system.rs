//! The two systems on which a service is a container.
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]

/// An argument and never the build target, so that the rules of both are
/// tested on every OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum System {
    Linux,
    Windows,
}
