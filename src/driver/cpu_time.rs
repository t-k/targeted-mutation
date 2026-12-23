//! How much processor time a running process has used.

use std::time::Duration;

/// The time that `pid` has computed so far, on all its threads: not that of programs it
/// started. `None` where the system does not say.
#[cfg(target_os = "linux")]
pub(super) fn used(pid: u32) -> Option<Duration> {
    unsafe extern "C" {
        fn sysconf(name: std::ffi::c_int) -> std::ffi::c_long;
    }
    const SC_CLK_TCK: std::ffi::c_int = 2;
    // SAFETY: reads a constant of the system.
    let ticks = u64::try_from(unsafe { sysconf(SC_CLK_TCK) }).ok()?;
    let used = ticks_in_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
    (ticks > 0).then(|| Duration::from_secs_f64(used as f64 / ticks as f64))
}

/// `utime + stime` of `/proc/<pid>/stat`. The name of the program, in parentheses, can have
/// spaces and parentheses of its own.
#[cfg(any(target_os = "linux", test))]
fn ticks_in_stat(stat: &str) -> Option<u64> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    user.checked_add(system)
}

#[cfg(target_os = "macos")]
pub(super) fn used(pid: u32) -> Option<Duration> {
    use std::ffi::c_int;

    /// `struct rusage_info_v0` of `<sys/resource.h>`.
    #[repr(C)]
    #[derive(Default)]
    struct Usage {
        uuid: [u8; 16],
        user_time: u64,
        system_time: u64,
        others: [u64; 8],
    }
    #[repr(C)]
    #[derive(Default)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut Usage) -> c_int;
        fn mach_timebase_info(info: *mut Timebase) -> c_int;
    }
    const RUSAGE_INFO_V0: c_int = 0;
    let pid = c_int::try_from(pid).ok()?;
    let (mut usage, mut base) = (Usage::default(), Timebase::default());
    // SAFETY: both are given a structure of the layout they write, alive for the call.
    let failed = unsafe {
        proc_pid_rusage(pid, RUSAGE_INFO_V0, &mut usage) != 0 || mach_timebase_info(&mut base) != 0
    };
    if failed || base.denom == 0 {
        return None;
    }
    // In ticks of the clock of the processor, not in nanoseconds.
    let ticks = u128::from(usage.user_time) + u128::from(usage.system_time);
    let nanos = ticks * u128::from(base.numer) / u128::from(base.denom);
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn used(_pid: u32) -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ticks_follow_the_name_of_the_program() {
        let after = " R 1 2 3 4 5 6 7 8 9 10 300 25 0 0 20 0 1 0 99";
        for name in ["(tests)", "(a b)", "(a) R 1 (b))"] {
            assert_eq!(ticks_in_stat(&format!("42 {name}{after}")), Some(325));
        }
        assert_eq!(ticks_in_stat("42 (tests) R 1 2"), None);
        assert_eq!(ticks_in_stat(""), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_program_that_computes_uses_time_and_one_that_sleeps_does_not() {
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;
        struct Stopped(Child);
        impl Drop for Stopped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let started = Instant::now();
        let start = |script: &str| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]).stdout(Stdio::null());
            Stopped(command.spawn().unwrap())
        };
        let (busy, idle) = (start("while :; do :; done"), start("exec sleep 60"));
        let enough = Duration::from_millis(500);
        while used(busy.0.id()).unwrap() < enough {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "not in the unit it is in"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // One thread computes for no longer than it exists (and a tick).
        let computed = used(busy.0.id()).unwrap();
        assert!(computed <= started.elapsed() + Duration::from_millis(20));
        assert!(used(idle.0.id()).unwrap() < Duration::from_millis(250));
        assert_eq!(used(u32::MAX), None);
    }
}
