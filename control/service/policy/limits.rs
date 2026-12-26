//! Which admission limits a system can keep (requirements.md 13.19).
//!
//! `admission_decide` refuses every start whose enabled limit has no measured
//! value. A limit that is never measured would then keep every service off
//! without a word about why, so `vm start` fails with these names before it
//! opens an address.
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]
use super::system::System;

/// The limits that the C core read from the `HAMN_ADMISSION_*` settings, where
/// an absent or empty one already has its default.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The memory pressure limit is `warn`, not `critical`.
    pub refuses_at_warn: bool,
    /// Infinity: no limit.
    pub max_load_per_cpu: f64,
    /// 0: no limit.
    pub min_battery_percent: u32,
}

/// What Hamn measures there besides memory, which it always measures.
struct Measures {
    /// A pressure between normal and critical. `accounting.rs` knows only
    /// whether the memory is enough.
    warn: bool,
    load: bool,
    battery: bool,
}

/// The one place to change when a system gets a reader for one of them.
fn measures(system: System) -> Measures {
    match system {
        System::Linux | System::Windows => Measures { warn: false, load: false, battery: false },
    }
}

/// The settings that this system cannot follow, by the name of the variable
/// and in the order of host/core/admission.h; empty when a start may go on.
pub fn unmeasured(system: System, limits: &Limits) -> Vec<&'static str> {
    let measures = measures(system);
    [
        (limits.refuses_at_warn && !measures.warn, "HAMN_ADMISSION_MEMORY_PRESSURE"),
        (limits.max_load_per_cpu.is_finite() && !measures.load, "HAMN_ADMISSION_MAX_LOAD_PER_CPU"),
        (limits.min_battery_percent > 0 && !measures.battery, "HAMN_ADMISSION_MIN_BATTERY_PERCENT"),
    ]
    .into_iter()
    .filter_map(|(refused, name)| refused.then_some(name))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULTS: Limits =
        Limits { refuses_at_warn: false, max_load_per_cpu: f64::INFINITY, min_battery_percent: 0 };

    #[test]
    fn names_each_limit_that_would_refuse_every_start() {
        let (pressure, load, battery) = (
            "HAMN_ADMISSION_MEMORY_PRESSURE",
            "HAMN_ADMISSION_MAX_LOAD_PER_CPU",
            "HAMN_ADMISSION_MIN_BATTERY_PERCENT",
        );
        let all = Limits { refuses_at_warn: true, max_load_per_cpu: 1.5, min_battery_percent: 1 };
        for system in [System::Linux, System::Windows] {
            let unmeasured = |limits| unmeasured(system, &limits);
            assert!(unmeasured(DEFAULTS).is_empty());
            assert_eq!(unmeasured(Limits { refuses_at_warn: true, ..DEFAULTS }), [pressure]);
            assert_eq!(unmeasured(Limits { max_load_per_cpu: 0.1, ..DEFAULTS }), [load]);
            assert_eq!(unmeasured(Limits { min_battery_percent: 100, ..DEFAULTS }), [battery]);
            assert_eq!(unmeasured(all), [pressure, load, battery]);
        }
    }
}
