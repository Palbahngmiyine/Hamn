//! The time of `policy::Machine`, and which boot of this computer it is.
use super::policy::{Deadline, Time};

/// Milliseconds of CLOCK_BOOTTIME and CLOCK_MONOTONIC (Linux),
/// QueryInterruptTime and QueryUnbiasedInterruptTime (Windows),
/// CLOCK_MONOTONIC and CLOCK_UPTIME_RAW (macOS, tests only).
pub fn now() -> Time {
    todo!()
}
/// Milliseconds since 1970, for records that people and other boots read.
pub fn wall_ms() -> i64 {
    todo!()
}
/// Ends when `deadline` has passed on its clock; never for `None`. An elapsed
/// deadline is looked at again at least every 60 s, because the timers of
/// tokio stand still while the computer sleeps. Safe to drop.
pub async fn reached(_deadline: Option<Deadline>) {
    todo!()
}
/// Another text after each boot of this computer: boot_id on Linux; on
/// Windows the start time in seconds, equal within 60 s.
pub fn boot() -> std::io::Result<String> {
    todo!()
}
