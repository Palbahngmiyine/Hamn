//! The time of `policy::Machine`, and which boot of this computer it is.
use super::policy::{Deadline, Time};
use std::{io, time::Duration};

/// Milliseconds of CLOCK_BOOTTIME and CLOCK_MONOTONIC (Linux),
/// QueryInterruptTime and QueryUnbiasedInterruptTime (Windows),
/// CLOCK_MONOTONIC_RAW and CLOCK_UPTIME_RAW (macOS, tests only: its
/// CLOCK_MONOTONIC follows the network time and falls behind the other).
pub fn now() -> Time {
    #[cfg(target_os = "linux")]
    let (elapsed, awake) = (libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC);
    #[cfg(target_os = "macos")]
    let (elapsed, awake) = (libc::CLOCK_MONOTONIC_RAW, libc::CLOCK_UPTIME_RAW);
    #[cfg(unix)]
    return Time { elapsed_ms: read(elapsed), awake_ms: read(awake) };
    #[cfg(windows)]
    windows::now()
}
#[cfg(unix)]
fn read(clock: libc::clockid_t) -> u64 {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `time` is valid for the write.
    let status = unsafe { libc::clock_gettime(clock, &mut time) };
    // It fails for an unknown clock only, and no kernel that Hamn runs on lacks
    // one of these.
    assert_eq!(status, 0, "clock {clock}: {}", io::Error::last_os_error());
    time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
}

/// Milliseconds since 1970, for records that people and other boots read.
pub fn wall_ms() -> i64 {
    // 0 on a computer whose clock is before 1970.
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// Ends when `deadline` has passed on its clock; never for `None`. An elapsed
/// deadline is looked at again at least every 60 s, because the timers of
/// tokio stand still while the computer sleeps. Safe to drop.
pub async fn reached(deadline: Option<Deadline>) {
    let Some(deadline) = deadline else { return std::future::pending().await };
    loop {
        let now = now();
        let left = match deadline {
            Deadline::Elapsed(at) => at.saturating_sub(now.elapsed_ms).min(60_000),
            Deadline::Awake(at) => at.saturating_sub(now.awake_ms),
        };
        if left == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(left)).await;
    }
}

/// Another text after each boot of this computer: boot_id on Linux; on
/// Windows the start time in seconds, which setting the clock moves. Compare
/// with `same_boot`.
pub fn boot() -> io::Result<String> {
    #[cfg(target_os = "linux")]
    return Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim_end().to_owned());
    #[cfg(target_os = "macos")]
    return macos_boot();
    #[cfg(windows)]
    return Ok(((wall_ms() - now().elapsed_ms as i64) / 1000).to_string());
}
/// Whether two texts of `boot` are of one boot. For times that is so within 60 s.
pub fn same_boot(one: &str, other: &str) -> bool {
    match (one.parse::<i64>(), other.parse::<i64>()) {
        (Ok(one), Ok(other)) => one.abs_diff(other) <= 60,
        _ => one == other,
    }
}
/// Another text after each login of the user, where the end of the session is
/// that of its processes: on Windows. `None`: elsewhere, or not known.
pub fn session() -> Option<String> {
    #[cfg(windows)]
    return windows::session();
    #[cfg(unix)]
    None
}
#[cfg(target_os = "macos")]
fn macos_boot() -> io::Result<String> {
    let mut text = [0u8; 64];
    let mut length = text.len();
    // SAFETY: the name ends with a NUL, and `length` is the size of `text`.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            text.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf8_lossy(&text[..length]).trim_end_matches('\0').to_owned())
}

#[cfg(windows)]
mod windows {
    use super::Time;

    // Under their documented names: the features of windows-sys that hold the
    // two bring some hundred other functions along.
    #[link(name = "api-ms-win-core-realtime-l1-1-1", kind = "raw-dylib")]
    unsafe extern "system" {
        fn QueryInterruptTime(time: *mut u64);
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryUnbiasedInterruptTime(time: *mut u64) -> i32;
    }

    pub fn now() -> Time {
        let (mut elapsed, mut awake) = (0, 0);
        // SAFETY: both are valid for the write. The second fails for NULL only.
        unsafe {
            QueryInterruptTime(&mut elapsed);
            QueryUnbiasedInterruptTime(&mut awake);
        }
        // Both count 100 ns.
        Time { elapsed_ms: elapsed / 10_000, awake_ms: awake / 10_000 }
    }

    /// The number of the session and the time of its login: numbers are used
    /// again. The LUID of the token would not do, since a terminal with the
    /// rights of an administrator has another one.
    pub fn session() -> Option<String> {
        use std::ptr::null_mut;
        use windows_sys::Win32::System::RemoteDesktop::{
            WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOW, WTSQuerySessionInformationW,
            WTSSessionInfo,
        };
        let (mut info, mut bytes) = (null_mut(), 0);
        // SAFETY: both are valid for the write.
        let is_known = unsafe {
            WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSSessionInfo,
                &mut info,
                &mut bytes,
            )
        } != 0;
        if !is_known || info.is_null() {
            return None;
        }
        let text = (bytes as usize >= size_of::<WTSINFOW>()).then(|| {
            // SAFETY: it has the size of a WTSINFOW, which is what was asked for.
            let info = unsafe { info.cast::<WTSINFOW>().read_unaligned() };
            format!("{}-{}", info.SessionId, info.LogonTime)
        });
        // SAFETY: it was given by the call above, and is freed once.
        unsafe { WTSFreeMemory(info.cast()) };
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn both_clocks_go_in_milliseconds_and_the_awake_one_is_never_ahead() {
        let (before, instant) = (now(), Instant::now());
        std::thread::sleep(Duration::from_millis(60));
        let (after, passed) = (now(), instant.elapsed().as_millis() as u64);
        for (from, to) in [(before.elapsed_ms, after.elapsed_ms), (before.awake_ms, after.awake_ms)] {
            // The readings lie around those of `Instant`, and each is cut to a
            // whole millisecond.
            assert!((59..=passed + 20).contains(&(to - from)), "{from} to {to}, {passed} ms");
        }
        assert!(after.elapsed_ms + 1 >= after.awake_ms, "{after:?}");
    }

    #[test]
    fn the_wall_clock_counts_from_1970() {
        // From 2026-01-01 to the year 2100: another unit would be far outside.
        assert!((1_767_225_600_000..4_102_444_800_000).contains(&wall_ms()), "{}", wall_ms());
    }

    #[tokio::test]
    async fn a_deadline_ends_on_its_own_clock_and_not_before() {
        for past in [Deadline::Elapsed(0), Deadline::Awake(0), Deadline::Elapsed(now().elapsed_ms)] {
            tokio::time::timeout(Duration::from_secs(5), reached(Some(past))).await.unwrap();
        }
        let start = now();
        reached(Some(Deadline::Awake(start.awake_ms + 40))).await;
        assert!(now().awake_ms >= start.awake_ms + 40);
        reached(Some(Deadline::Elapsed(start.elapsed_ms + 80))).await;
        assert!(now().elapsed_ms >= start.elapsed_ms + 80);
    }

    #[tokio::test]
    async fn no_deadline_never_ends_and_a_far_one_does_not_overflow() {
        for never in [None, Some(Deadline::Elapsed(u64::MAX)), Some(Deadline::Awake(u64::MAX))] {
            let ended = tokio::time::timeout(Duration::from_millis(30), reached(never)).await;
            assert!(ended.is_err(), "{never:?}");
        }
    }

    #[test]
    fn a_start_time_may_move_with_the_clock_and_a_boot_id_may_not() {
        for (one, other, same) in [
            ("1767225600", "1767225660", true),
            ("1767225660", "1767225600", true),
            ("1767225600", "1767225661", false),
            ("0fa4e000-0000-4000-8000-000000000000", "0fa4e000-0000-4000-8000-000000000000", true),
            ("0fa4e000-0000-4000-8000-000000000000", "0fa4e000-0000-4000-8000-000000000001", false),
            ("1767225600", "", false),
            ("-9223372036854775808", "9223372036854775807", false),
        ] {
            assert_eq!(same_boot(one, other), same, "{one} {other}");
        }
    }

    #[test]
    fn a_session_has_one_name() {
        assert_eq!(session(), session());
        assert_eq!(session().is_some(), cfg!(windows));
    }

    #[test]
    fn a_boot_has_one_name() {
        let name = boot().unwrap();
        assert!(!name.is_empty() && !name.contains(char::is_whitespace), "{name:?}");
        #[cfg(unix)]
        assert_eq!(boot().unwrap(), name);
        #[cfg(windows)]
        assert!((boot().unwrap().parse::<i64>().unwrap() - name.parse::<i64>().unwrap()).abs() <= 1);
        // The kernel writes a UUID.
        #[cfg(unix)]
        assert_eq!((name.len(), name.matches('-').count()), (36, 4), "{name}");
    }
}
