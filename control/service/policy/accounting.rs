//! The memory of the computer that runs the containers, as admission needs it
//! (requirements.md 13.3 and 15.12, design.md 17.7).
//!
//! The caller holds the admission lock from before it reads these numbers
//! until the engine says that the container runs. Bytes come from the engine
//! and the kernel, MiB go to `admission_decide`. A number that could not be
//! read stays `None`, and `admission_decide` refuses for it.
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]
use std::collections::HashSet;

const MIB: u128 = 1 << 20;
/// More than any computer has, and far enough from the end of 64 bits that
/// `admission_decide` cannot overflow when it adds a service.
const MOST_MIB: u64 = 1 << 44;

/// A running service container of this home: each that `Home::counted` of
/// `identity.rs` knows by its labels. Those that a killed Hamn left behind and
/// those that the user renamed count as well.
#[derive(Clone, Copy, Debug)]
pub struct Running<'a> {
    /// Its ID, in full, and what tells two engines apart that have containers of
    /// the same IDs. [`measure`] counts one ID once.
    pub id: &'a str,
    /// `Counted::service`.
    pub service: &'a str,
    /// `Counted::owned`. Without it no start stops the container, so it is no
    /// one's predecessor and keeps its memory.
    pub owned: bool,
    /// `HostConfig.Memory` of the container, not a label or a definition: they
    /// can be older than the last change. 0: it has no limit.
    pub limit_bytes: u64,
    /// What it uses now, without the page cache.
    pub used_bytes: Option<u64>,
}

/// The record that a service was switched on, which its own container's end
/// removes. Leave out one from before the computer of the engine started
/// again. That cannot be seen here: on Windows a `boot_id` that is not the
/// kernel's own can be that of another virtual machine, and then its memory
/// counts. The engines in WSL, Docker Desktop's with it, share one kernel, so
/// of theirs leave out each with another `boot_id` than WSL has now. When the
/// virtual machine of an engine cannot be asked, leave out what is older than
/// the start of Windows.
#[derive(Clone, Copy, Debug)]
pub struct Record<'a> {
    /// The kernel it was switched on under.
    pub boot_id: &'a str,
    pub memory_mib: u32,
}

/// Another engine that has services of this home. A WSL distribution that is
/// off runs nothing: leave it out.
///
/// Two addresses can lead to one engine: `/run/docker.sock` and
/// `/var/run/docker.sock`, or both pipes of Docker Desktop. Give what each of
/// them answers; [`measure`] sees by the IDs that the containers are the same.
/// A record has no ID: one of a container that another address shows counts
/// besides it, which can only refuse.
#[derive(Clone, Copy, Debug)]
pub enum Other<'a> {
    Answers { boot_id: &'a str, running: &'a [Running<'a>] },
    /// It cannot be asked. Its services that are recorded as on count in full,
    /// as if they had used nothing yet: a refusal would keep every service of
    /// the other engines off.
    Silent { recorded: &'a [Record<'a>] },
}

/// The Linux kernel under the engine of the service that starts.
#[derive(Clone, Copy, Debug)]
pub struct Kernel<'a> {
    /// `/proc/sys/kernel/random/boot_id`: engines with the same one share
    /// this memory. When it cannot be read, give no `own`, which refuses; for
    /// another engine, give this one.
    pub boot_id: &'a str,
    /// `MemTotal` of the engine's `/info`.
    pub total_bytes: Option<u64>,
    /// `MemAvailable` of this kernel, see [`available_bytes`].
    pub available_bytes: Option<u64>,
}

/// The computer around that kernel.
#[derive(Clone, Copy, Debug)]
pub enum Computer {
    /// Linux, where the engine's memory is all there is to look at.
    Linux,
    /// Windows, with its available physical memory.
    Windows { available_bytes: Option<u64> },
}

/// The memory pressure that admission gets. There is no `warn`: see
/// `limits.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    /// Less is left than the service may use.
    Critical,
}

/// The part of admission's snapshot that is measured; everything else in it
/// is unread. `None`: unread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measured {
    /// Rounded down.
    pub total_mib: Option<u64>,
    /// The limits of the running services, without the one that starts;
    /// rounded up.
    pub running_mib: Option<u64>,
    pub pressure: Option<Pressure>,
    /// What is left for this service, for the message; rounded down.
    pub left_mib: Option<u64>,
    /// The same of Windows; `None` on Linux too.
    pub windows_left_mib: Option<u64>,
}

/// Measures for a start of `service` with `memory_mib`.
///
/// `own` is what the engine of the service runs, or `None` when it does not
/// answer, which leaves everything unread. When an owned container of the
/// service itself is in it, the start is a replacement: its limit does not
/// count, and what it uses will be free. Before any other start its old
/// container is stopped first.
///
/// A container that is in several answers, which its ID tells, counts once: as
/// the first one says, and `own` comes before `others`. So a container that is
/// replaced does not come back through another address of its engine.
pub fn measure(
    service: &str,
    memory_mib: u32,
    kernel: &Kernel,
    own: Option<&[Running]>,
    others: &[Other],
    computer: Computer,
) -> Measured {
    let mut here = Promised::default();
    let mut elsewhere = Promised::default();
    let mut replaced = Some(0u128);
    let mut seen = HashSet::new();
    let answers = own.is_some();
    for running in own.unwrap_or_default() {
        if !seen.insert(running.id) {
            continue;
        }
        if running.owned && running.service == service {
            replaced = replaced.zip(running.used_bytes).map(|(sum, used)| sum + u128::from(used));
        } else {
            here.add(running);
        }
    }
    for other in others {
        match *other {
            Other::Answers { boot_id, running } => {
                let promised = if boot_id == kernel.boot_id { &mut here } else { &mut elsewhere };
                running.iter().filter(|running| seen.insert(running.id)).for_each(|running| promised.add(running));
            }
            Other::Silent { recorded } => {
                for record in recorded {
                    let promised = if record.boot_id == kernel.boot_id { &mut here } else { &mut elsewhere };
                    promised.add_unused(u128::from(record.memory_mib) * MIB);
                }
            }
        }
    }
    let total = kernel.total_bytes.filter(|_| answers).map(u128::from);
    // An engine cannot give back more memory than there is.
    let replaced = replaced.zip(total).map(|(used, total)| used.min(total));
    let left = |available: Option<u64>, unspent: Option<u128>| {
        let free = u128::from(available?) + replaced?;
        Some(free.min(total?).saturating_sub(unspent?))
    };
    let engine_left = left(kernel.available_bytes, here.unspent);
    let windows_left = match computer {
        Computer::Linux => None,
        // Every kernel takes its memory from the same Windows.
        Computer::Windows { available_bytes } => {
            let unspent = here.unspent.zip(elsewhere.unspent).map(|(a, b)| a + b);
            // Windows may have more left than the engine has in total.
            available_bytes
                .zip(replaced)
                .zip(unspent)
                .map(|((available, replaced), unspent)| (u128::from(available) + replaced).saturating_sub(unspent))
        }
    };
    let pressure = |left: Option<u128>| {
        left.map(|left| if left < u128::from(memory_mib) * MIB { Pressure::Critical } else { Pressure::Normal })
    };
    Measured {
        total_mib: total.map(|bytes| whole_mib(bytes / MIB)),
        running_mib: here.limits.filter(|_| answers).map(|bytes| whole_mib(bytes.div_ceil(MIB))),
        pressure: match computer {
            Computer::Linux => pressure(engine_left),
            Computer::Windows { .. } => pressure(engine_left.zip(windows_left).map(|(a, b)| a.min(b))),
        },
        left_mib: engine_left.map(|bytes| whole_mib(bytes / MIB)),
        windows_left_mib: windows_left.map(|bytes| whole_mib(bytes / MIB)),
    }
}

/// The first look at Windows, before a distribution or a container is started
/// for this service: `None`, which refuses, when a number could not be read.
/// `replaced_used_bytes` is what the running and owned container uses that this
/// start replaces, else `Some(0)`. It only refuses early; two services that wake
/// at once can both pass it, and [`measure`] then sees both.
pub fn windows_first_look(
    available_bytes: Option<u64>,
    replaced_used_bytes: Option<u64>,
    memory_mib: u32,
) -> Option<Pressure> {
    let left = u128::from(available_bytes?) + u128::from(replaced_used_bytes?);
    Some(if left < u128::from(memory_mib) * MIB { Pressure::Critical } else { Pressure::Normal })
}

/// `MemAvailable` in the text of a `/proc/meminfo`, which a helper or
/// `wsl.exe` may have read. `None` when the line is missing or is not a number
/// of kB.
pub fn available_bytes(meminfo: &str) -> Option<u64> {
    let value = meminfo.lines().find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let digits = value.trim().strip_suffix(" kB")?.trim_end();
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(1024)
}

/// What running services were promised, in bytes. `None`: one of them has a
/// number that is not known, so no sum is.
struct Promised {
    limits: Option<u128>,
    /// The limits less what is used already, each at least 0.
    unspent: Option<u128>,
}

impl Default for Promised {
    fn default() -> Self {
        Self { limits: Some(0), unspent: Some(0) }
    }
}

impl Promised {
    fn add(&mut self, running: &Running) {
        // Without a limit it may take everything.
        let limit = Some(u128::from(running.limit_bytes)).filter(|limit| *limit != 0);
        self.limits = self.limits.zip(limit).map(|(sum, limit)| sum + limit);
        self.unspent = self
            .unspent
            .zip(limit)
            .zip(running.used_bytes)
            .map(|((sum, limit), used)| sum + limit.saturating_sub(u128::from(used)));
    }

    fn add_unused(&mut self, limit: u128) {
        self.limits = self.limits.map(|sum| sum + limit);
        self.unspent = self.unspent.map(|sum| sum + limit);
    }
}

fn whole_mib(mib: u128) -> u64 {
    u64::try_from(mib).unwrap_or(MOST_MIB).min(MOST_MIB)
}

#[cfg(test)]
mod tests {
    use super::{super::random::Random, *};
    use Pressure::*;

    const M: u64 = 1 << 20;
    /// For the containers of one random round.
    const IDS: [&str; 7] = ["0", "1", "2", "3", "4", "5", "6"];

    /// The only container of `service`, whose name is its ID here.
    fn runs(service: &str, limit: u64, used: u64) -> Running<'_> {
        Running { id: service, service, owned: true, limit_bytes: limit * M, used_bytes: Some(used * M) }
    }

    fn kernel(total: u64, available: u64) -> Kernel<'static> {
        Kernel { boot_id: "here", total_bytes: Some(total * M), available_bytes: Some(available * M) }
    }

    /// `admission_decide` with the default limits (host/core/admission.h).
    fn admits(measured: &Measured, memory_mib: u32) -> bool {
        let (Some(total), Some(running), Some(pressure)) =
            (measured.total_mib, measured.running_mib, measured.pressure)
        else {
            return false;
        };
        pressure == Normal && running.checked_add(memory_mib.into()).expect("C would wrap") <= total
    }

    /// Requirement 13.3: total, available, what runs, the service "web" with
    /// its memory; then the sum, what is left, and whether it starts.
    #[test]
    fn the_sum_and_what_is_left_decide() {
        type Row<'a> = (&'a str, u64, u64, &'a [Running<'a>], u32, u64, u64, bool);
        let table: &[Row] = &[
            ("nothing runs", 4096, 3000, &[], 1024, 0, 3000, true),
            ("exactly what is left", 4096, 1024, &[], 1024, 0, 1024, true),
            ("one MiB less", 4096, 1023, &[], 1024, 0, 1023, false),
            ("the sum is the total", 4096, 4000, &[runs("db", 3072, 3072)], 1024, 3072, 4000, true),
            ("the sum exceeds the total", 4096, 4000, &[runs("db", 3073, 3073)], 1024, 3073, 4000, false),
            // db was just switched on: its memory is free and is promised.
            ("the unspent share is promised", 4096, 3500, &[runs("db", 2048, 48)], 1600, 2048, 1500, false),
            ("the same once db has used it", 4096, 1700, &[runs("db", 2048, 2048)], 1600, 2048, 1700, true),
            ("more used than allowed owes nothing", 4096, 2000, &[runs("db", 512, 600)], 1024, 512, 2000, true),
            ("more promised than there is", 4096, 100, &[runs("db", 2048, 0)], 128, 2048, 0, false),
            // Replacements of web (tasks.md 15).
            ("same size, uses little", 4096, 1000, &[runs("web", 3072, 100)], 1024, 0, 1100, true),
            ("uses more than is left", 4096, 300, &[runs("web", 2048, 1900)], 2048, 0, 2200, true),
            ("its own unspent share is no debt", 4096, 1100, &[runs("web", 2048, 1000)], 2048, 0, 2100, true),
            ("grows beyond the total", 4096, 4000, &[runs("web", 2048, 10)], 4097, 0, 4010, false),
            ("others still count", 4096, 1000, &[runs("web", 1024, 500), runs("db", 1024, 24)], 600, 1024, 500, false),
        ];
        for &(name, total, available, running, memory, sum, left, starts) in table {
            let measured = measure("web", memory, &kernel(total, available), Some(running), &[], Computer::Linux);
            assert_eq!(measured.running_mib, Some(sum), "{name}");
            assert_eq!(measured.left_mib, Some(left), "{name}");
            assert_eq!(measured.windows_left_mib, None, "{name}");
            assert_eq!(admits(&measured, memory), starts, "{name}");
        }
    }

    #[test]
    fn what_cannot_be_read_refuses() {
        let good = kernel(4096, 4000);
        let start = |kernel: &Kernel, own: Option<&[Running]>, others: &[Other]| {
            measure("web", 128, kernel, own, others, Computer::Linux)
        };
        assert!(admits(&start(&good, Some(&[]), &[]), 128));
        // The engine of the service does not answer.
        let silent = start(&good, None, &[]);
        assert_eq!((silent.total_mib, silent.running_mib, silent.pressure), (None, None, None));
        let no_total = start(&Kernel { total_bytes: None, ..good }, Some(&[]), &[]);
        assert_eq!((no_total.total_mib, no_total.pressure), (None, None));
        let no_available = start(&Kernel { available_bytes: None, ..good }, Some(&[]), &[]);
        assert_eq!((no_available.total_mib, no_available.pressure), (Some(4096), None));
        // A container without a limit may take everything, so no sum is true.
        let unlimited = start(&good, Some(&[runs("db", 0, 10)]), &[]);
        assert_eq!((unlimited.running_mib, unlimited.pressure), (None, None));
        let unknown = Running { used_bytes: None, ..runs("db", 256, 0) };
        let measured = start(&good, Some(&[unknown]), &[]);
        assert_eq!((measured.running_mib, measured.pressure), (Some(256), None));
        let replaced = start(&good, Some(&[Running { service: "web", ..unknown }]), &[]);
        assert_eq!((replaced.running_mib, replaced.pressure), (Some(0), None));
        let same_kernel = [Other::Answers { boot_id: "here", running: &[unknown] }];
        assert_eq!(start(&good, Some(&[]), &same_kernel).pressure, None);
        for refused in [silent, no_total, no_available, unlimited, measured, replaced] {
            assert!(!admits(&refused, 128), "{refused:?}");
        }
    }

    #[test]
    fn engines_with_the_same_kernel_share_its_memory() {
        let db = [runs("db", 1024, 24)];
        let start = |others: &[Other]| measure("web", 512, &kernel(4096, 2000), Some(&[]), others, Computer::Linux);
        let same = start(&[Other::Answers { boot_id: "here", running: &db }]);
        assert_eq!((same.running_mib, same.left_mib), (Some(1024), Some(1000)));
        let another = start(&[Other::Answers { boot_id: "there", running: &db }]);
        assert_eq!((another.running_mib, another.left_mib), (Some(0), Some(2000)));
        // The name of a service means nothing in another engine: only its own
        // engine has the container that a start replaces.
        let web = [runs("web", 1024, 24)];
        let namesake = start(&[Other::Answers { boot_id: "here", running: &web }]);
        assert_eq!(namesake.running_mib, Some(1024));
    }

    /// `docker rename` takes nothing out of the sum. And the start of web does
    /// not stop a container that is not owned, so it gets no memory of it.
    #[test]
    fn a_renamed_container_counts_and_gives_nothing_back() {
        let start = |own: &[Running], computer| measure("web", 1024, &kernel(4096, 1100), Some(own), &[], computer);
        for (service, limit, used) in [("db", 3072, 3000), ("web", 3072, 3000)] {
            let renamed = Running { owned: false, ..runs(service, limit, used) };
            let measured = start(&[renamed], Computer::Linux);
            assert_eq!((measured.running_mib, measured.left_mib), (Some(3072), Some(1028)), "{service}");
            assert!(admits(&measured, 1024) && !admits(&start(&[renamed], Computer::Linux), 1025), "{service}");
        }
        // The container of web, and an old one that the user renamed.
        let old = Running { id: "old", owned: false, ..runs("web", 512, 500) };
        let both = start(&[old, runs("web", 2048, 900)], Computer::Windows { available_bytes: Some(200 * M) });
        assert_eq!((both.running_mib, both.left_mib, both.windows_left_mib), (Some(512), Some(1988), Some(1088)));
        // One without a limit, such as a copy that the user runs, may take all.
        let copy = Running { limit_bytes: 0, ..old };
        assert_eq!(start(&[copy], Computer::Linux).running_mib, None);
    }

    /// `/run/docker.sock` and `/var/run/docker.sock`, for example.
    #[test]
    fn a_container_that_two_addresses_show_counts_once() {
        let (web, db) = (runs("web", 2048, 1000), runs("db", 1024, 24));
        let start = |own: &[Running], others: &[Other]| {
            let computer = Computer::Windows { available_bytes: Some(2500 * M) };
            measure("web", 2048, &kernel(4096, 2100), Some(own), others, computer)
        };
        let once = start(&[web, db], &[]);
        assert_eq!((once.running_mib, once.left_mib, once.windows_left_mib), (Some(1024), Some(2100), Some(2500)));
        assert!(admits(&once, 2048));
        // The same engine again, and a third time, with web that is replaced.
        let again = Other::Answers { boot_id: "here", running: &[db, web] };
        assert_eq!(start(&[web, db], &[again]), once);
        assert_eq!(start(&[web, db], &[again, again]), once);
        // The later answer has other numbers: the first one is taken.
        let later = [Running { used_bytes: None, ..db }, Running { limit_bytes: 0, ..web }];
        assert_eq!(start(&[web, db], &[Other::Answers { boot_id: "here", running: &later }]), once);
        // Two addresses of an engine that is not the one of web, on each kernel.
        for boot_id in ["here", "there"] {
            let other = Other::Answers { boot_id, running: &[db] };
            assert_eq!(start(&[web], &[other, other]), start(&[web], &[other]));
        }
        // Another container with the same labels is another one.
        let second = Running { id: "second", ..db };
        assert_eq!(start(&[web, db], &[Other::Answers { boot_id: "here", running: &[second] }]).running_mib, Some(2048));
    }

    #[test]
    fn a_silent_engine_counts_its_recorded_services_in_full() {
        let on = [
            Record { boot_id: "here", memory_mib: 1024 },
            Record { boot_id: "here", memory_mib: 256 },
            // Switched on before that computer started again, or elsewhere.
            Record { boot_id: "before", memory_mib: 2048 },
        ];
        let others = [Other::Silent { recorded: &on }];
        let measured = measure("web", 512, &kernel(4096, 2000), Some(&[]), &others, Computer::Linux);
        assert_eq!((measured.running_mib, measured.left_mib), (Some(1280), Some(720)));
        assert!(admits(&measured, 512));
        // Nothing recorded: an engine that is gone keeps nobody off.
        let measured = measure("web", 512, &kernel(4096, 2000), Some(&[]), &[Other::Silent { recorded: &[] }], Computer::Linux);
        assert_eq!((measured.running_mib, measured.left_mib), (Some(0), Some(2000)));
    }

    /// Requirement 15.12.
    #[test]
    fn windows_has_to_have_the_memory_too() {
        let start = |own: &[Running], others: &[Other], windows: Option<u64>| {
            let computer = Computer::Windows { available_bytes: windows.map(|mib| mib * M) };
            measure("web", 1024, &kernel(8192, 7000), Some(own), others, computer)
        };
        assert_eq!(start(&[], &[], Some(1024)).pressure, Some(Normal));
        assert_eq!(start(&[], &[], Some(1023)).pressure, Some(Critical));
        assert_eq!(start(&[], &[], None).pressure, None);
        // More free than the engine has in total is not cut down.
        assert_eq!(start(&[], &[], Some(20000)).windows_left_mib, Some(20000));
        // db woke at the same moment and passed first.
        let db = [runs("db", 1024, 24)];
        let both = start(&db, &[], Some(2000));
        assert_eq!((both.windows_left_mib, both.pressure), (Some(1000), Some(Critical)));
        // Another kernel (Docker Desktop beside a distribution) takes its
        // memory from the same Windows, but not from this engine.
        let elsewhere = start(&[], &[Other::Answers { boot_id: "there", running: &db }], Some(2000));
        assert_eq!((elsewhere.running_mib, elsewhere.left_mib), (Some(0), Some(7000)));
        assert_eq!((elsewhere.windows_left_mib, elsewhere.pressure), (Some(1000), Some(Critical)));
        let replaced = start(&[runs("web", 1024, 900)], &[], Some(200));
        assert_eq!((replaced.windows_left_mib, replaced.pressure), (Some(1100), Some(Normal)));
        // Linux is short, Windows is not.
        let tight = measure("web", 1024, &kernel(8192, 1000), Some(&[]), &[], Computer::Windows { available_bytes: Some(9000 * M) });
        assert_eq!(tight.pressure, Some(Critical));
    }

    #[test]
    fn the_first_look_at_windows_refuses_early() {
        assert_eq!(windows_first_look(Some(1024 * M), Some(0), 1024), Some(Normal));
        assert_eq!(windows_first_look(Some(1024 * M - 1), Some(0), 1024), Some(Critical));
        assert_eq!(windows_first_look(Some(24 * M), Some(1000 * M), 1024), Some(Normal));
        assert_eq!(windows_first_look(None, Some(0), 1024), None);
        assert_eq!(windows_first_look(Some(u64::MAX), None, 1024), None);
        assert_eq!(windows_first_look(Some(u64::MAX), Some(u64::MAX), u32::MAX), Some(Normal));
    }

    #[test]
    fn a_part_of_a_mib_never_helps() {
        let odd = Running { limit_bytes: 100 * M + 1, ..runs("db", 0, 0) };
        let kernel = Kernel { boot_id: "here", total_bytes: Some(1024 * M - 1), available_bytes: Some(612 * M) };
        let measured = measure("web", 512, &kernel, Some(&[odd]), &[], Computer::Linux);
        assert_eq!(measured.running_mib, Some(101));
        assert_eq!(measured.total_mib, Some(1023));
        // One byte short of 512 MiB.
        assert_eq!((measured.left_mib, measured.pressure), (Some(511), Some(Critical)));
    }

    /// Whatever an engine answers: no overflow here or in C, one more running
    /// service never lets a start through, and none starts beyond the total or
    /// what the kernel and the replaced service have.
    #[test]
    fn no_answer_of_an_engine_makes_room() {
        let mut random = Random(20261223);
        let sizes = [0, 1, M - 1, M, 128 * M, 512 * M, 1024 * M, 4096 * M, u64::MAX / 2, u64::MAX];
        let mut admitted = 0;
        for round in 0..20_000 {
            let mut ids = IDS.iter();
            let size = |random: &mut Random| {
                if random.below(3) == 0 { *random.pick(&sizes) } else { random.below(4096) * M + random.below(3) }
            };
            let mut service = |random: &mut Random| Running {
                id: ids.next().unwrap(),
                service: *random.pick(&["web", "db", "api"]),
                owned: random.below(4) != 0,
                limit_bytes: size(random),
                used_bytes: (random.below(20) != 0).then(|| size(random)),
            };
            let own: Vec<_> = (0..random.below(3)).map(|_| service(&mut random)).collect();
            let running: Vec<_> = (0..random.below(3)).map(|_| service(&mut random)).collect();
            let recorded = [Record { boot_id: *random.pick(&["here", "there"]), memory_mib: random.next() as u32 }];
            let mut others = vec![Other::Answers { boot_id: *random.pick(&["here", "there"]), running: &running }];
            if random.below(4) == 0 {
                others.push(Other::Silent { recorded: &recorded });
            }
            let kernel = Kernel {
                boot_id: "here",
                total_bytes: Some(size(&mut random)),
                available_bytes: Some(size(&mut random)),
            };
            let computer = if random.below(2) == 0 {
                Computer::Linux
            } else {
                Computer::Windows { available_bytes: Some(size(&mut random)) }
            };
            let memory = random.below(2048) as u32 + 128;
            let starts = admits(&measure("web", memory, &kernel, Some(&own), &others, computer), memory);
            if starts {
                admitted += 1;
                let wanted = u128::from(memory) * MIB;
                let used: u128 = own.iter().filter(|running| running.owned && running.service == "web")
                    .map(|running| u128::from(running.used_bytes.unwrap())).sum();
                assert!(wanted <= u128::from(kernel.total_bytes.unwrap()), "round {round}");
                assert!(wanted <= u128::from(kernel.available_bytes.unwrap()) + used, "round {round}");
            }
            let more = Running { service: "more", ..service(&mut random) };
            let mut with_more = own.clone();
            with_more.push(more);
            let still = admits(&measure("web", memory, &kernel, Some(&with_more), &others, computer), memory);
            assert!(starts || !still, "round {round}: {more:?} made room for web");
        }
        assert!(admitted > 1000, "only {admitted} starts were admitted");
    }

    /// Requirements 13.3 and 15.12 written out as they stand there, in whole
    /// MiB: a start that they allow is not refused either.
    #[test]
    fn a_start_is_admitted_exactly_when_the_requirements_allow_it() {
        let mut random = Random(20261224);
        let mut seen = [0, 0];
        for round in 0..50_000 {
            let mut ids = IDS.iter();
            let mut services = |names: &[&'static str]| -> Vec<Running<'static>> {
                (0..random.below(3))
                    .map(|_| Running {
                        id: ids.next().unwrap(),
                        service: random.pick(names),
                        owned: random.below(4) != 0,
                        limit_bytes: if random.below(40) == 0 { 0 } else { (random.below(1024) + 128) * M },
                        used_bytes: (random.below(40) != 0).then(|| random.below(1200) * M),
                    })
                    .collect()
            };
            let (own, same, elsewhere) = (services(&["web", "db", "api"]), services(&["web", "x"]), services(&["web", "y"]));
            let recorded = [
                Record { boot_id: "here", memory_mib: random.below(512) as u32 + 128 },
                Record { boot_id: "there", memory_mib: random.below(512) as u32 + 128 },
            ];
            let recorded = &recorded[..random.below(3) as usize];
            let (total, available, windows) = (random.below(6144) + 1, random.below(6144), random.below(6144));
            let (total, available) = (total.max(available), total.min(available));
            let on_windows = random.below(2) == 0;
            let memory = random.below(1024) as u32 + 128;

            let limit = |running: &Running| (running.limit_bytes != 0).then_some((running.limit_bytes / M) as i64);
            let used = |running: &Running| running.used_bytes.map(|used| (used / M) as i64);
            let promised = |running: &Running| Some((limit(running)? - used(running)?).max(0));
            let allowed = || -> Option<bool> {
                let (replaced, stay): (Vec<_>, Vec<_>) = own.iter().partition(|running| running.owned && running.service == "web");
                let given_back = replaced.into_iter().map(used).sum::<Option<i64>>()?;
                let here: Vec<_> = stay.into_iter().chain(&same).collect();
                let record = |kernel| -> i64 {
                    recorded.iter().filter(|record| record.boot_id == kernel).map(|record| i64::from(record.memory_mib)).sum()
                };
                let limits = here.iter().map(|running| limit(running)).sum::<Option<i64>>()? + record("here");
                let unspent = here.iter().map(|running| promised(running)).sum::<Option<i64>>()? + record("here");
                let memory = i64::from(memory);
                let engine = limits + memory <= total as i64 && available as i64 + given_back - unspent >= memory;
                if !on_windows {
                    return Some(engine);
                }
                let unspent = unspent + elsewhere.iter().map(promised).sum::<Option<i64>>()? + record("there");
                Some(engine && windows as i64 + given_back - unspent >= memory)
            };

            // Whoever answers at a second address too makes no difference.
            let others = [
                Other::Answers { boot_id: "here", running: &same },
                Other::Answers { boot_id: "here", running: if random.below(2) == 0 { &own } else { &same } },
                Other::Answers { boot_id: "there", running: &elsewhere },
                Other::Answers { boot_id: "there", running: if random.below(2) == 0 { &elsewhere } else { &[] } },
                Other::Silent { recorded },
            ];
            let computer =
                if on_windows { Computer::Windows { available_bytes: Some(windows * M) } } else { Computer::Linux };
            let measured = measure("web", memory, &kernel(total, available), Some(&own), &others, computer);
            let expected = allowed().unwrap_or(false);
            assert_eq!(admits(&measured, memory), expected, "round {round}: {own:?} {others:?} {total} {available} {computer:?}");
            seen[usize::from(expected)] += 1;
        }
        assert!(seen.iter().all(|seen| *seen > 5_000), "{seen:?}");
    }

    #[test]
    fn reads_the_available_memory_of_a_kernel() {
        let text = "MemTotal:        2969380 kB\nMemFree:          168788 kB\nMemAvailable:    2222240 kB\nBuffers: 1 kB\n";
        assert_eq!(available_bytes(text), Some(2_222_240 * 1024));
        assert_eq!(available_bytes("MemAvailable: 0 kB"), Some(0));
        assert_eq!(available_bytes(&text.replace('\n', "\r\n")), Some(2_222_240 * 1024));
        for bad in [
            "", "MemTotal: 5 kB\n", "MemAvailable:\n", "MemAvailable: kB\n", "MemAvailable: 12\n", "MemAvailable: -1 kB\n",
            "MemAvailable: +1 kB\n", "MemAvailable: 1.5 kB\n", "MemAvailable: 1 2 kB\n", "MemAvailable: 12 MB\n",
            "XMemAvailable: 12 kB\n", "MemAvailable: 18446744073709551615 kB\n", "MemAvailable: 99999999999999999999 kB\n",
        ] {
            assert_eq!(available_bytes(bad), None, "{bad:?}");
        }
    }
}
