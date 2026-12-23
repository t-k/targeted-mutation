//! How much processor time a running process has used on one thread, and its memory.
//!
//! Not on all threads together: that sum passes the time that went by where threads compute
//! side by side, also if each of them then waits. A thread that computed for 90% of the time
//! waited for no more than the rest.

use std::time::Duration;

/// What a process has used so far. Each is `None` where the system does not say.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Usage {
    /// [`max_thread_cpu_time`].
    pub(super) computed: Option<Duration>,
    /// [`max_thread_wanted_time`].
    pub(super) wanted: Option<Duration>,
    /// [`resident_bytes`].
    pub(super) resident: Option<u64>,
}

impl Usage {
    pub(super) fn of(pid: u32) -> Self {
        Self {
            computed: max_thread_cpu_time(pid),
            wanted: max_thread_wanted_time(pid),
            resident: resident_bytes(pid),
        }
    }
}

/// The time that the busiest of the threads of `pid` has computed so far, of those that have
/// not ended. `None` where the system does not say.
#[cfg(target_os = "linux")]
pub(super) fn max_thread_cpu_time(pid: u32) -> Option<Duration> {
    unsafe extern "C" {
        fn sysconf(name: std::ffi::c_int) -> std::ffi::c_long;
    }
    const SC_CLK_TCK: std::ffi::c_int = 2;
    // SAFETY: reads a constant of the system.
    let ticks = u64::try_from(unsafe { sysconf(SC_CLK_TCK) }).ok()?;
    // A thread can end while they are looked at: it is not the one that goes on.
    let used = std::fs::read_dir(format!("/proc/{pid}/task"))
        .ok()?
        .filter_map(|thread| {
            ticks_in_stat(&std::fs::read_to_string(thread.ok()?.path().join("stat")).ok()?)
        })
        .max()?;
    (ticks > 0).then(|| Duration::from_secs_f64(used as f64 / ticks as f64))
}

/// `utime + stime` of `/proc/<pid>/task/<tid>/stat`. The name of the thread, in parentheses,
/// can have spaces and parentheses of its own.
#[cfg(any(target_os = "linux", test))]
fn ticks_in_stat(stat: &str) -> Option<u64> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    user.checked_add(system)
}

/// The longest time that one thread of `pid` has computed or been ready to and waited for a
/// processor, of those that have not ended. A thread that sleeps, or waits for a lock or for
/// a file, wants none.
#[cfg(target_os = "linux")]
fn max_thread_wanted_time(pid: u32) -> Option<Duration> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .ok()?
        .filter_map(|thread| {
            wanted_in_schedstat(
                &std::fs::read_to_string(thread.ok()?.path().join("schedstat")).ok()?,
            )
        })
        .max()
}

#[cfg(not(target_os = "linux"))]
fn max_thread_wanted_time(_pid: u32) -> Option<Duration> {
    None
}

/// The first two numbers of `/proc/<pid>/task/<tid>/schedstat`, both in nanoseconds: how long
/// the thread computed, and how long it was ready and waited. A kernel that does not count
/// them writes zeros.
#[cfg(any(target_os = "linux", test))]
fn wanted_in_schedstat(schedstat: &str) -> Option<Duration> {
    let mut fields = schedstat.split_ascii_whitespace();
    let computed: u64 = fields.next()?.parse().ok()?;
    let waited: u64 = fields.next()?.parse().ok()?;
    (computed > 0).then(|| Duration::from_nanos(computed.saturating_add(waited)))
}

/// The memory of `pid` that is not swapped out, in bytes. Not that of its children.
#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> Option<u64> {
    resident_in_status(&std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
}

/// `VmRSS` of `/proc/<pid>/status`, which is in units of 1024 bytes on every system. A process
/// that has ended has none.
#[cfg(any(target_os = "linux", test))]
fn resident_in_status(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(target_os = "macos")]
fn resident_bytes(pid: u32) -> Option<u64> {
    /// `struct proc_taskinfo` of `<sys/proc_info.h>`.
    #[repr(C)]
    struct TaskInfo {
        virtual_size: u64,
        /// In bytes.
        resident_size: u64,
        times: [u64; 4],
        others: [i32; 12],
    }
    const PROC_PIDTASKINFO: std::ffi::c_int = 4;

    let mut info = std::mem::MaybeUninit::<TaskInfo>::uninit();
    let size = size_of::<TaskInfo>() as std::ffi::c_int;
    // SAFETY: given a structure of the layout it writes, alive for the call.
    let written = unsafe {
        proc_pidinfo(
            std::ffi::c_int::try_from(pid).ok()?,
            PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: all of it was written, and every value of its fields is one.
    (written == size).then(|| unsafe { info.assume_init() }.resident_size)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resident_bytes(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pidinfo(
        pid: std::ffi::c_int,
        flavor: std::ffi::c_int,
        arg: u64,
        buffer: *mut std::ffi::c_void,
        size: std::ffi::c_int,
    ) -> std::ffi::c_int;
}

#[cfg(target_os = "macos")]
pub(super) fn max_thread_cpu_time(pid: u32) -> Option<Duration> {
    use std::ffi::c_int;

    /// `struct proc_threadinfo` of `<sys/proc_info.h>`.
    #[repr(C)]
    struct ThreadInfo {
        /// In nanoseconds.
        user_time: u64,
        system_time: u64,
        others: [i32; 8],
        name: [u8; 64],
    }
    const PROC_PIDTHREADINFO: c_int = 5;
    const PROC_PIDLISTTHREADS: c_int = 6;
    /// More threads than a process may have.
    const MOST: usize = 1 << 16;

    let pid = c_int::try_from(pid).ok()?;
    let mut threads = vec![0u64; 256];
    loop {
        let size = c_int::try_from(size_of_val(&threads[..])).ok()?;
        // SAFETY: the buffer is alive for the call, and as long as `size` says.
        let written = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTTHREADS,
                0,
                threads.as_mut_ptr().cast(),
                size,
            )
        };
        let listed = usize::try_from(written).ok()? / size_of::<u64>();
        if listed == 0 {
            return None;
        }
        // A list that fills the buffer may have been cut short.
        if listed < threads.len() || threads.len() >= MOST {
            threads.truncate(listed);
            break;
        }
        threads = vec![0; threads.len() * 2];
    }
    let used = |thread: u64| -> Option<u64> {
        let mut info = std::mem::MaybeUninit::<ThreadInfo>::uninit();
        let size = size_of::<ThreadInfo>() as c_int;
        // SAFETY: given a structure of the layout it writes, alive for the call.
        let written = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDTHREADINFO,
                thread,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: all of it was written, and every value of its fields is one.
        let info = unsafe { info.assume_init() };
        info.user_time.checked_add(info.system_time)
    };
    // A thread can end while they are looked at: it is not the one that goes on.
    let most = threads.into_iter().filter_map(used).max()?;
    Some(Duration::from_nanos(most))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn max_thread_cpu_time(_pid: u32) -> Option<Duration> {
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

    #[test]
    fn the_wait_for_a_processor_is_added_to_the_time_computed() {
        let wanted = |text| wanted_in_schedstat(text);
        assert_eq!(wanted("600 400 7\n"), Some(Duration::from_nanos(1000)));
        assert_eq!(wanted("600 0 7\n"), Some(Duration::from_nanos(600)));
        // Not counted by this kernel, which is not a thread that wants nothing.
        assert_eq!(wanted("0 0 0\n"), None);
        for text in ["", "600", "600 x 7", "-1 4 7"] {
            assert_eq!(wanted(text), None, "{text}");
        }
    }

    #[test]
    fn the_resident_size_is_found_among_the_others() {
        let status = "Name:\tVmRSS: 1 kB\nVmHWM:\t  9000 kB\nVmRSS:\t  2048 kB\nRssAnon:\t 7 kB\n";
        assert_eq!(resident_in_status(status), Some(2 << 20));
        // A process that has ended, and what is not a size.
        for status in ["Name:\ttests\nState:\tZ (zombie)\n", "VmRSS:\t 12\n", ""] {
            assert_eq!(resident_in_status(status), None, "{status}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_memory_of_this_process_is_known_in_bytes() {
        let held = vec![1u8; 64 << 20];
        let resident = Usage::of(std::process::id()).resident.unwrap();
        // Of the vector alone, and no more than a unit too large would give.
        assert!(resident >= 60 << 20, "{resident}");
        assert!(resident < 32 << 30, "{resident}");
        assert!(std::hint::black_box(held).iter().all(|&byte| byte == 1));
        assert_eq!(Usage::of(u32::MAX).resident, None);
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
        while max_thread_cpu_time(busy.0.id()).unwrap() < enough {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "not in the unit it is in"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // One thread computes for no longer than it exists (and a tick).
        let computed = max_thread_cpu_time(busy.0.id()).unwrap();
        assert!(computed <= started.elapsed() + Duration::from_millis(20));
        assert!(max_thread_cpu_time(idle.0.id()).unwrap() < Duration::from_millis(250));
        assert_eq!(max_thread_cpu_time(u32::MAX), None);
    }
}
