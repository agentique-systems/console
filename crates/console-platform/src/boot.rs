//! When the operating system last started (spec §10.4): a kernel session recorded as live
//! whose host is gone when the daemon starts ended with the machine's restart if the machine
//! booted after the session started ("Session ended — system restart"), and with the engine
//! otherwise ("— engine stopped").
//!
//! The boot time is the wall-clock time now minus the time since boot (Windows, macOS) or the
//! kernel's own record of it (Linux `btime`), so it moves with the wall clock and is exact to
//! about a second. On Windows a shutdown with Fast Startup hibernates the system instead of
//! restarting it, so the boot time stays where it was.

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// When the operating system booted.
pub fn boot_time() -> io::Result<SystemTime> {
    sys::boot_time()
}

/// The `btime` line of Linux's `/proc/stat`: the boot time in seconds since the Unix epoch.
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "parsed on Linux only"))]
fn parse_btime(stat: &str) -> Option<u64> {
    stat.lines().find_map(|line| line.strip_prefix("btime ")).and_then(|v| v.trim().parse().ok())
}

/// `now - uptime`, refused when the uptime is longer than the time since the epoch.
#[cfg_attr(target_os = "linux", allow(dead_code, reason = "Linux reads btime"))]
fn since_uptime(now: SystemTime, uptime: Duration) -> io::Result<SystemTime> {
    now.checked_sub(uptime)
        .filter(|boot| *boot >= UNIX_EPOCH)
        .ok_or_else(|| io::Error::other("the uptime is longer than the wall clock's time"))
}

#[cfg(target_os = "linux")]
mod sys {
    use std::io;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub(super) fn boot_time() -> io::Result<SystemTime> {
        let stat = std::fs::read_to_string("/proc/stat")?;
        let seconds = super::parse_btime(&stat)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no btime in /proc/stat"))?;
        Ok(UNIX_EPOCH + Duration::from_secs(seconds))
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::io;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub(super) fn boot_time() -> io::Result<SystemTime> {
        let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
        let mut value = libc::timeval { tv_sec: 0, tv_usec: 0 };
        let mut len = std::mem::size_of::<libc::timeval>();
        // SAFETY: `name` holds the two integers the call reads; `value` is a `timeval` and
        // `len` its size, which the call writes at most; no new value is set.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                2,
                std::ptr::from_mut(&mut value).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let seconds = u64::try_from(value.tv_sec)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a boot time before 1970"))?;
        let micros = u64::try_from(value.tv_usec).unwrap_or(0);
        Ok(UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_micros(micros))
    }
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::time::{Duration, SystemTime};

    use windows::Win32::System::SystemInformation::GetTickCount64;

    pub(super) fn boot_time() -> io::Result<SystemTime> {
        // SAFETY: takes no argument and only reads the system's tick count.
        let uptime = Duration::from_millis(unsafe { GetTickCount64() });
        super::since_uptime(SystemTime::now(), uptime)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod sys {
    use std::io;
    use std::time::SystemTime;

    pub(super) fn boot_time() -> io::Result<SystemTime> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no boot time on this platform"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boot_time_is_in_the_past_and_not_long_ago() {
        let boot = boot_time().expect("the boot time is known");
        let now = SystemTime::now();
        assert!(boot <= now, "{boot:?} is after {now:?}");
        let up = now.duration_since(boot).unwrap();
        assert!(up < Duration::from_secs(10 * 365 * 24 * 3600), "up for {up:?}");
        // Asked twice, it is the same instant within the precision of the sources.
        let again = boot_time().unwrap();
        let apart = again.duration_since(boot).unwrap_or_else(|e| e.duration());
        assert!(apart <= Duration::from_secs(2), "{apart:?}");
    }

    #[test]
    fn btime_is_read_from_its_line() {
        let stat = "cpu  1 2 3\nintr 9\nbtime 1795000000\nprocesses 7\n";
        assert_eq!(parse_btime(stat), Some(1_795_000_000));
        assert_eq!(parse_btime("cpu 1\n"), None);
        assert_eq!(parse_btime("btime x\n"), None);
    }

    #[test]
    fn an_uptime_longer_than_the_epoch_is_refused() {
        let now = UNIX_EPOCH + Duration::from_secs(100);
        assert_eq!(
            since_uptime(now, Duration::from_secs(40)).unwrap(),
            UNIX_EPOCH + Duration::from_secs(60)
        );
        assert!(since_uptime(now, Duration::from_secs(101)).is_err());
    }
}
