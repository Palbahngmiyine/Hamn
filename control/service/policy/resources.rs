//! The limits that a service container gets, and the settings that the engine
//! cannot keep (requirements.md 13.9 and 13.25, design.md 17.7).
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]
use std::fmt;

/// What the definition asks for, in the ranges of the C parser: `memory_mib`
/// at least 128, `cpus` 1 to 256.
#[derive(Clone, Copy, Debug)]
pub struct Wanted {
    pub memory_mib: u32,
    pub cpus: u32,
    pub has_data: bool,
}

/// What `/info` says that the engine can limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Abilities {
    pub memory: bool,
    pub swap: bool,
    /// Both `CpuCfsPeriod` and `CpuCfsQuota`.
    pub cpu: bool,
    /// `NCPU`, at least 1.
    pub cpus: u32,
}

/// The three values of `HostConfig` that Docker calls `Memory`, `MemorySwap`
/// and `NanoCpus`, for creating and for updating. Always send the first two
/// together: without a swap value Docker takes twice the memory when it
/// creates, and answers 409 to an update that only raises the memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub memory: i64,
    /// Memory and swap together, so this value allows no swap.
    pub memory_swap: i64,
    /// `None`: send no value. The engine would refuse to create the container.
    /// An update does not take a 0 as "no limit" but as "leave it".
    pub nano_cpus: Option<i64>,
}

/// A setting that is reported as not applied. The service runs without it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotApplied {
    /// An engine ignores or refuses a size, depending on its storage, so none
    /// is sent.
    RootGib,
    DataGib,
    /// `cpus`, with the number that applies instead; `None`: all of them.
    Cpus { applied: Option<u32> },
    /// The service may use swap beyond `memoryMiB`.
    Swap,
}

impl NotApplied {
    /// The key of the setting, or `swap`, which has none.
    pub fn key(self) -> &'static str {
        match self {
            Self::RootGib => "rootGiB",
            Self::DataGib => "data.sizeGiB",
            Self::Cpus { .. } => "cpus",
            Self::Swap => "swap",
        }
    }
}

/// The engine cannot hold a service to `memoryMiB`. A sum of such limits says
/// nothing about the memory, so the service is neither registered nor started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoMemoryLimit;

impl fmt::Display for NoMemoryLimit {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("the Docker Engine cannot limit the memory of a container, so memoryMiB would mean nothing")
    }
}

/// The limits to send and the settings that do not apply, in a fixed order.
pub fn limits(wanted: &Wanted, engine: &Abilities) -> Result<(Limits, Vec<NotApplied>), NoMemoryLimit> {
    if !engine.memory {
        return Err(NoMemoryLimit);
    }
    let memory = i64::from(wanted.memory_mib) << 20;
    // The engine refuses more CPUs than it has.
    let cpus = engine.cpu.then(|| wanted.cpus.min(engine.cpus));
    let mut not_applied = vec![NotApplied::RootGib];
    if wanted.has_data {
        not_applied.push(NotApplied::DataGib);
    }
    if cpus != Some(wanted.cpus) {
        not_applied.push(NotApplied::Cpus { applied: cpus });
    }
    if !engine.swap {
        not_applied.push(NotApplied::Swap);
    }
    let limits = Limits {
        memory,
        memory_swap: memory,
        nano_cpus: cpus.map(|cpus| i64::from(cpus) * 1_000_000_000),
    };
    Ok((limits, not_applied))
}

/// The same three values as the engine reports them for a container that is
/// there; 0 is no limit.
#[derive(Clone, Copy, Debug)]
pub struct Reported {
    pub memory: i64,
    pub memory_swap: i64,
    pub nano_cpus: i64,
}

impl Limits {
    /// Whether the engine took the memory limit. Look at it after creating and
    /// after each update: an engine can drop the limit with only a warning.
    /// Without it the container must not run.
    pub fn memory_is_kept(&self, reported: &Reported) -> bool {
        reported.memory == self.memory
    }

    /// Whether the container has to be updated before it starts. An
    /// interrupted replacement or `docker update` can leave other values. An
    /// engine without a swap limit reports a value of its own, which no update
    /// changes.
    pub fn differ_from(&self, reported: &Reported, engine: &Abilities) -> bool {
        !self.memory_is_kept(reported)
            || (engine.swap && reported.memory_swap != self.memory_swap)
            || self.nano_cpus.is_some_and(|nano_cpus| reported.nano_cpus != nano_cpus)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use NotApplied::*;

    const WANTED: Wanted = Wanted { memory_mib: 512, cpus: 2, has_data: false };
    const ENGINE: Abilities = Abilities { memory: true, swap: true, cpu: true, cpus: 8 };
    const MEMORY: i64 = 536_870_912;

    #[test]
    fn sends_memory_and_swap_as_one_value_and_the_cpus() {
        let (limits, not_applied) = limits(&WANTED, &ENGINE).unwrap();
        assert_eq!(limits, Limits { memory: MEMORY, memory_swap: MEMORY, nano_cpus: Some(2_000_000_000) });
        // No engine keeps the size of the root disk.
        assert_eq!(not_applied, [RootGib]);
    }

    #[test]
    fn an_engine_without_a_memory_limit_gets_no_service() {
        assert_eq!(limits(&WANTED, &Abilities { memory: false, ..ENGINE }), Err(NoMemoryLimit));
    }

    #[test]
    fn names_what_the_engine_cannot_keep() {
        let table: &[(Wanted, Abilities, Option<i64>, &[NotApplied])] = &[
            (Wanted { has_data: true, ..WANTED }, ENGINE, Some(2), &[RootGib, DataGib]),
            (Wanted { cpus: 8, ..WANTED }, ENGINE, Some(8), &[RootGib]),
            (Wanted { cpus: 9, ..WANTED }, ENGINE, Some(8), &[RootGib, Cpus { applied: Some(8) }]),
            (WANTED, Abilities { cpus: 1, ..ENGINE }, Some(1), &[RootGib, Cpus { applied: Some(1) }]),
            // The engine would refuse any CPU value, a lower one too.
            (WANTED, Abilities { cpu: false, ..ENGINE }, None, &[RootGib, Cpus { applied: None }]),
            (Wanted { cpus: 9, ..WANTED }, Abilities { cpu: false, ..ENGINE }, None, &[RootGib, Cpus { applied: None }]),
            (WANTED, Abilities { swap: false, ..ENGINE }, Some(2), &[RootGib, Swap]),
        ];
        for (wanted, engine, cpus, expected) in table {
            let (limits, not_applied) = limits(wanted, engine).unwrap();
            assert_eq!(limits.nano_cpus, cpus.map(|cpus| cpus * 1_000_000_000), "{wanted:?} {engine:?}");
            assert_eq!(not_applied, *expected, "{wanted:?} {engine:?}");
            assert_eq!((limits.memory, limits.memory_swap), (MEMORY, MEMORY));
        }
        let keys = [RootGib, DataGib, Cpus { applied: None }, Swap].map(NotApplied::key);
        assert_eq!(keys, ["rootGiB", "data.sizeGiB", "cpus", "swap"]);
    }

    #[test]
    fn the_largest_values_of_a_definition_fit() {
        let wanted = Wanted { memory_mib: 1_048_576, cpus: 256, has_data: true };
        let (limits, _) = limits(&wanted, &Abilities { cpus: u32::MAX, ..ENGINE }).unwrap();
        assert_eq!((limits.memory, limits.nano_cpus), (1 << 40, Some(256_000_000_000)));
    }

    #[test]
    fn sees_a_container_whose_limits_are_not_those_of_the_definition() {
        let (limits, _) = limits(&WANTED, &ENGINE).unwrap();
        let same = Reported { memory: MEMORY, memory_swap: MEMORY, nano_cpus: 2_000_000_000 };
        assert!(limits.memory_is_kept(&same) && !limits.differ_from(&same, &ENGINE));
        // What an engine without memory limits reported in experiment E6.
        let dropped = Reported { memory: 0, memory_swap: -1, ..same };
        assert!(!limits.memory_is_kept(&dropped) && limits.differ_from(&dropped, &ENGINE));
        for other in [
            Reported { memory: MEMORY / 2, ..same },
            Reported { memory_swap: 2 * MEMORY, ..same },
            Reported { memory_swap: -1, ..same },
            Reported { nano_cpus: 0, ..same },
        ] {
            assert!(limits.differ_from(&other, &ENGINE), "{other:?}");
        }
        let no_swap = Abilities { swap: false, ..ENGINE };
        assert!(!limits.differ_from(&Reported { memory_swap: -1, ..same }, &no_swap));
        assert!(limits.differ_from(&dropped, &no_swap));
        let without_cpu = Limits { nano_cpus: None, ..limits };
        assert!(!without_cpu.differ_from(&Reported { nano_cpus: 0, ..same }, &ENGINE));
    }
}
