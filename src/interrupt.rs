//! Cooperative handling of SIGINT, SIGTERM, SIGHUP and SIGQUIT so active test workers
//! are stopped and reaped before `cargo tmt` exits.
//!
//! The children of a run live in process groups of their own, so a signal sent to this
//! process (or to its foreground group when a terminal closes) does not reach them. If
//! this process died by a signal's default action they would be left without the parent
//! that enforces their timeout, still holding the work directory's lock. Every signal
//! that can be caught and normally ends a process is therefore handled the same way.
//! SIGKILL and an out-of-memory kill cannot be caught: see `runner::die_with_parent`.

use std::fmt;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

/// Bounded grace period given to owned child process groups after SIGTERM on
/// the first interrupt signal before escalating to SIGKILL.
pub const INTERRUPT_GRACE: Duration = Duration::from_secs(2);

const SIG_NONE: u8 = 0;
const SIG_HUP: u8 = 1;
const SIG_INT: u8 = 2;
const SIG_QUIT: u8 = 3;
const SIG_TERM: u8 = 15;

/// Error returned when execution stops due to an interrupting signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "interrupted by {}", signal_name())
    }
}

impl std::error::Error for Interrupted {}

/// What the signal handler records: how many interrupting signals arrived, and which
/// one was first. The process has one (`RECEIVED`); a test makes its own, so that it
/// never changes what the rest of the process polls.
struct Received {
    count: AtomicUsize,
    first: AtomicU8,
}

impl Received {
    const fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            first: AtomicU8::new(SIG_NONE),
        }
    }

    /// Records one signal. Only atomic operations: safe in a signal handler.
    fn record(&self, signal: u8) {
        let _ = self
            .first
            .compare_exchange(SIG_NONE, signal, Ordering::SeqCst, Ordering::Acquire);
        self.count.fetch_add(1, Ordering::SeqCst);
    }

    fn is_interrupted(&self) -> bool {
        self.count.load(Ordering::Acquire) > 0
    }

    fn force_kill_requested(&self) -> bool {
        self.count.load(Ordering::Acquire) >= 2
    }

    fn signal_name(&self) -> &'static str {
        match self.first.load(Ordering::Acquire) {
            SIG_TERM => "SIGTERM",
            SIG_HUP => "SIGHUP",
            SIG_QUIT => "SIGQUIT",
            _ => "SIGINT",
        }
    }

    /// `128 + signal`, as a shell reports a process that a signal ended.
    fn exit_code(&self) -> u8 {
        match self.first.load(Ordering::Acquire) {
            SIG_TERM => 143,
            SIG_HUP => 129,
            SIG_QUIT => 131,
            _ => 130,
        }
    }
}

static RECEIVED: Received = Received::new();

/// Returns true if `err` (or any cause in its chain) is [`Interrupted`].
pub fn is_interrupted_err(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<Interrupted>())
}

/// Returns true once at least one interrupting signal has been received.
pub fn is_interrupted() -> bool {
    RECEIVED.is_interrupted()
}

/// Returns true if a second (or subsequent) interrupting signal requested immediate
/// SIGKILL escalation without waiting out the grace period.
pub fn force_kill_requested() -> bool {
    RECEIVED.force_kill_requested()
}

/// Name of the first interrupting signal received (`"SIGINT"`, `"SIGTERM"`, `"SIGHUP"`
/// or `"SIGQUIT"`).
pub fn signal_name() -> &'static str {
    RECEIVED.signal_name()
}

/// Process exit code corresponding to the first interrupting signal (`130` for SIGINT,
/// `143` for SIGTERM, `129` for SIGHUP, `131` for SIGQUIT).
pub fn exit_code() -> u8 {
    RECEIVED.exit_code()
}

/// Returns `Err(Interrupted)` if an interrupting signal has been received.
pub fn check() -> anyhow::Result<()> {
    if is_interrupted() {
        Err(Interrupted.into())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::c_int;
    use std::os::fd::RawFd;
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, Ordering};

    use super::{RECEIVED, SIG_HUP, SIG_INT, SIG_QUIT, SIG_TERM};

    const SIGHUP: c_int = 1;
    const SIGINT: c_int = 2;
    const SIGQUIT: c_int = 3;
    const SIGTERM: c_int = 15;
    /// `SIG_IGN`, the disposition of a signal that is ignored.
    const IGNORED: usize = 1;
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;
    const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    const O_NONBLOCK: c_int = 0x0004;

    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    ))]
    const O_NONBLOCK: c_int = 0o4000;

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "riscv64"
            )
        )
    )))]
    const O_NONBLOCK: c_int = 0;

    static INSTALL: Once = Once::new();
    static WAKE_READ_FD: AtomicI32 = AtomicI32::new(-1);
    static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    unsafe extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn write(fd: c_int, buf: *const std::ffi::c_void, count: usize) -> isize;
        fn signal(sig: c_int, handler: usize) -> usize;
        fn siginterrupt(sig: c_int, flag: c_int) -> c_int;
        fn sigaction(sig: c_int, act: *const SigactionBuffer, old: *mut SigactionBuffer) -> c_int;
    }

    /// Room for a `struct sigaction` of any supported system (16 bytes on macOS, 152
    /// with glibc), aligned for its pointers. Only its first field is read: the handler,
    /// which is where every supported layout puts it (glibc and musl on the
    /// architectures below, macOS and the BSDs; not MIPS, where `sa_flags` comes
    /// first).
    #[repr(C, align(16))]
    struct SigactionBuffer([u8; 256]);

    /// Whether `sig` is ignored now, asked without changing what is done with it: a
    /// signal that arrived while it was set to be ignored, only to be read, would be
    /// lost.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )
    ))]
    pub(super) fn is_ignored(sig: c_int) -> Option<bool> {
        let mut old = SigactionBuffer([0; 256]);
        // SAFETY: a null `act` only reads the disposition into `old`, which is larger
        // than the system's `struct sigaction` and aligned for it.
        if unsafe { sigaction(sig, std::ptr::null(), &mut old) } != 0 {
            return None;
        }
        let mut handler = [0u8; std::mem::size_of::<usize>()];
        handler.copy_from_slice(&old.0[..std::mem::size_of::<usize>()]);
        Some(usize::from_ne_bytes(handler) == IGNORED)
    }

    /// Where the layout is not known, it is not asked.
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64"
            )
        )
    )))]
    pub(super) fn is_ignored(_: c_int) -> Option<bool> {
        None
    }

    extern "C" fn handle_signal(sig: c_int) {
        RECEIVED.record(match sig {
            SIGTERM => SIG_TERM,
            SIGHUP => SIG_HUP,
            SIGQUIT => SIG_QUIT,
            _ => SIG_INT,
        });
        let fd = WAKE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write(2)` on a non-blocking pipe fd with a 1-byte stack
            // buffer is async-signal-safe per POSIX.
            let _ = unsafe { write(fd, (&byte as *const u8).cast(), 1) };
        }
    }

    pub(super) fn install() {
        INSTALL.call_once(|| {
            if O_NONBLOCK != 0 {
                let mut fds = [-1 as c_int; 2];
                // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
                if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
                    let mut ok = true;
                    for &fd in &fds {
                        // SAFETY: `fd` is a valid open pipe descriptor.
                        if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } < 0 {
                            ok = false;
                        }
                        let flags = unsafe { fcntl(fd, F_GETFL) };
                        if flags < 0 || unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
                            ok = false;
                        }
                    }
                    if ok {
                        WAKE_READ_FD.store(fds[0], Ordering::Release);
                        WAKE_WRITE_FD.store(fds[1], Ordering::Release);
                    } else {
                        unsafe {
                            let _ = close(fds[0]);
                            let _ = close(fds[1]);
                        }
                    }
                }
            }
            // SAFETY: `handle_signal` only performs async-signal-safe operations
            // (atomic RMW and non-blocking 1-byte `write(2)`).
            let handler = handle_signal as extern "C" fn(c_int) as usize;
            unsafe {
                let _ = signal(SIGINT, handler);
                let _ = siginterrupt(SIGINT, 1);
                let _ = signal(SIGTERM, handler);
                let _ = siginterrupt(SIGTERM, 1);
            }
            for sig in [SIGHUP, SIGQUIT] {
                // A signal that whoever started this process had ignored stays ignored
                // (`nohup`, a shell's background job). That is asked without changing
                // it. Only where it cannot be asked so is it ignored first and handled
                // second (a signal that comes in between is lost, but a run that was to
                // survive a hangup is never stopped by one).
                // SAFETY: as above.
                unsafe {
                    let ignored = match is_ignored(sig) {
                        Some(ignored) => ignored,
                        None => signal(sig, IGNORED) == IGNORED,
                    };
                    if !ignored {
                        let _ = signal(sig, handler);
                        let _ = siginterrupt(sig, 1);
                    }
                }
            }
        });
    }

    pub(super) fn wake_read_fd() -> Option<RawFd> {
        let fd = WAKE_READ_FD.load(Ordering::Acquire);
        (fd >= 0).then_some(fd)
    }
}

/// Installs the process-wide signal handlers. Safe to call multiple times.
pub fn install() {
    #[cfg(unix)]
    unix::install();
}

/// Returns the non-blocking self-pipe read descriptor woken on an interrupting signal, if installed.
#[cfg(unix)]
pub(crate) fn wake_read_fd() -> Option<std::os::fd::RawFd> {
    unix::wake_read_fd()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_flags_and_error_detection_follow_signal_count() {
        let received = Received::new();
        assert!(!received.is_interrupted());
        assert!(!received.force_kill_requested());
        assert_eq!(received.signal_name(), "SIGINT");
        assert_eq!(received.exit_code(), 130);

        received.record(SIG_INT);
        assert!(received.is_interrupted());
        assert!(!received.force_kill_requested());
        assert_eq!(received.signal_name(), "SIGINT");
        assert_eq!(received.exit_code(), 130);

        received.record(SIG_INT);
        assert!(received.is_interrupted());
        assert!(received.force_kill_requested());
    }

    #[test]
    fn interrupted_is_found_anywhere_in_an_error_chain() {
        let err = anyhow::Error::from(Interrupted);
        assert!(is_interrupted_err(&err));
        assert!(err.to_string().starts_with("interrupted by SIG"));
        let wrapped = err.context("running baseline");
        assert!(is_interrupted_err(&wrapped));
        assert!(!is_interrupted_err(&anyhow::anyhow!("other error")));
    }

    #[test]
    fn each_signal_has_its_name_and_the_exit_code_a_shell_would_report() {
        for (signal, name, code) in [
            (SIG_HUP, "SIGHUP", 129),
            (SIG_INT, "SIGINT", 130),
            (SIG_QUIT, "SIGQUIT", 131),
            (SIG_TERM, "SIGTERM", 143),
        ] {
            let received = Received::new();
            received.record(signal);
            assert!(received.is_interrupted());
            assert!(!received.force_kill_requested());
            assert_eq!(received.signal_name(), name);
            assert_eq!(received.exit_code(), code);
            assert_eq!(u32::from(code), 128 + u32::from(signal));
        }
    }

    #[test]
    fn a_second_signal_escalates_without_replacing_the_first() {
        let received = Received::new();
        received.record(SIG_TERM);
        received.record(SIG_INT);
        assert!(received.force_kill_requested());
        assert_eq!(received.signal_name(), "SIGTERM");
        assert_eq!(received.exit_code(), 143);

        let received = Received::new();
        received.record(SIG_HUP);
        received.record(SIG_QUIT);
        assert!(received.force_kill_requested());
        assert_eq!(received.signal_name(), "SIGHUP");
        assert_eq!(received.exit_code(), 129);
    }

    /// What is done with a signal is read without being changed. (SIGUSR2, which
    /// nothing in this process uses.)
    #[cfg(unix)]
    #[test]
    fn whether_a_signal_is_ignored_is_read_without_changing_it() {
        use std::ffi::c_int;
        unsafe extern "C" {
            fn signal(sig: c_int, handler: usize) -> usize;
        }
        #[cfg(target_os = "linux")]
        const SIGUSR2: c_int = 12;
        #[cfg(not(target_os = "linux"))]
        const SIGUSR2: c_int = 31;
        const DEFAULT: usize = 0;
        const IGNORED: usize = 1;
        // SAFETY: SIGUSR2 is not used by this process; it is put back as it was.
        let before = unsafe { signal(SIGUSR2, IGNORED) };
        assert_eq!(unix::is_ignored(SIGUSR2), Some(true));
        assert_eq!(unix::is_ignored(SIGUSR2), Some(true));
        assert_eq!(
            unsafe { signal(SIGUSR2, DEFAULT) },
            IGNORED,
            "changed by reading"
        );
        assert_eq!(unix::is_ignored(SIGUSR2), Some(false));
        assert_eq!(unix::is_ignored(SIGUSR2), Some(false));
        assert_eq!(
            unsafe { signal(SIGUSR2, before) },
            DEFAULT,
            "changed by reading"
        );
    }

    /// The tests above never touch what the rest of the process polls.
    #[test]
    fn the_state_of_a_test_is_not_the_state_of_the_process() {
        let received = Received::new();
        received.record(SIG_TERM);
        received.record(SIG_TERM);
        assert!(!is_interrupted());
        assert!(!force_kill_requested());
        assert!(check().is_ok());
    }
}
