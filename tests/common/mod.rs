// Each test target compiles this module on its own and uses only part of it.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The outer Cargo build may have custom output paths. Fixture subprocesses
/// use their own Cargo defaults unless a test explicitly sets an override.
pub fn fixture_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for name in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
        "TMT_MUTANT",
        "TMT_TRACE",
    ] {
        command.env_remove(name);
    }
    command
}

/// Variables that a hook, a linked work tree, `git rebase --exec` or a wrapper may export
/// and that would point a test's git at another repository, index, work tree or object
/// store, change what its arguments mean, or inject configuration.
pub const GIT_ENVIRONMENT: [&str; 25] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_DIFF_OPTS",
    "GIT_EXTERNAL_DIFF",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_SYSTEM",
];

/// Git run on the repository that `dir` is in and nothing else: whatever the environment
/// of `cargo test` says, it reads neither the user's nor the system's configuration (no
/// hooks path, no signing, no injected settings), signs no commit and no tag, and commits
/// under a fixed identity. A test that wants a setting passes it after this.
pub fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for name in GIT_ENVIRONMENT {
        command.env_remove(name);
    }
    command
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "user.name=tmt-test",
            "-c",
            "user.email=tmt-test@example.com",
        ]);
    command
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// How long a test waits for a run of `cargo tmt` (or another process it starts) before it
/// stops it and fails. Generous: the slowest runs build and test a fixture many times on a
/// loaded machine; the point is that a hung run fails with its output instead of holding
/// the test binary until the CI job is cancelled without a log.
pub const PROCESS_LIMIT: Duration = Duration::from_secs(20 * 60);

/// How long a process stopped at the limit is given to exit after SIGTERM before it is
/// killed.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// `Command::output`, bounded by [`PROCESS_LIMIT`].
pub trait OutputWithinLimit {
    /// Runs the command as `output()` does (no stdin, stdout and stderr captured). If it is
    /// still running, or its output is still held open, after [`PROCESS_LIMIT`], it is
    /// stopped and the test panics with what it wrote until then.
    fn output_within_limit(&mut self) -> io::Result<Output>;
}

impl OutputWithinLimit for Command {
    fn output_within_limit(&mut self) -> io::Result<Output> {
        output_within(self, PROCESS_LIMIT)
    }
}

/// `Command::output` with a limit; see [`OutputWithinLimit`].
pub fn output_within(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok(wait_within(child, limit))
}

/// `Child::wait_with_output`, bounded by [`PROCESS_LIMIT`].
pub fn wait_within_limit(child: Child) -> io::Result<Output> {
    Ok(wait_within(child, PROCESS_LIMIT))
}

/// `Child::wait_with_output` with a limit: past `limit` from now, the child is sent
/// SIGTERM, then killed if it is still there after a grace period, reaped, and the test
/// panics with the output collected so far. A child that exits in time but leaves a
/// process holding its stdout or stderr open past the limit fails the same way.
pub fn wait_within(mut child: Child, limit: Duration) -> Output {
    let deadline = Instant::now() + limit;
    // As `wait_with_output` does: a child that reads its stdin to the end gets the end.
    drop(child.stdin.take());
    let stdout = Collector::start(child.stdout.take());
    let stderr = Collector::start(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let status = stop(&mut child).map_or("not reaped".to_string(), |s| s.to_string());
                panic!(
                    "process {} still running after {limit:?}; stopped ({status})\n--- stdout\n{}\n--- stderr\n{}",
                    child.id(),
                    stdout.text(),
                    stderr.text()
                );
            }
            Err(err) => panic!("cannot wait for process {}: {err}", child.id()),
        }
    };
    let (out, err) = (stdout.finish(deadline), stderr.finish(deadline));
    match (out, err) {
        (Some(stdout), Some(stderr)) => Output {
            status,
            stdout,
            stderr,
        },
        _ => panic!(
            "process {} exited ({status}) but its output was still held open {limit:?} after it started, by a process it left behind\n--- stdout\n{}\n--- stderr\n{}",
            child.id(),
            stdout.text(),
            stderr.text()
        ),
    }
}

/// SIGTERM, a grace period, then SIGKILL; the child is reaped in every case.
fn stop(child: &mut Child) -> Option<ExitStatus> {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let given = Instant::now();
        while given.elapsed() < STOP_GRACE {
            if let Ok(Some(status)) = child.try_wait() {
                return Some(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.kill();
    child.wait().ok()
}

/// Reads a pipe to its end on a thread of its own, so that what was read can be shown
/// even when the end never comes.
struct Collector {
    bytes: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Collector {
    fn start<R: Read + Send + 'static>(pipe: Option<R>) -> Collector {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let reader = pipe.map(|mut pipe| {
            let bytes = Arc::clone(&bytes);
            thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                loop {
                    match pipe.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => bytes.lock().unwrap().extend_from_slice(&buffer[..n]),
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            })
        });
        Collector { bytes, reader }
    }

    /// Everything, once the pipe has reached its end, or `None` if it has not by
    /// `deadline`.
    fn finish(&self, deadline: Instant) -> Option<Vec<u8>> {
        if let Some(reader) = &self.reader {
            while !reader.is_finished() {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        Some(self.bytes.lock().unwrap().clone())
    }

    /// What was read so far, as text, for a failure message.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().unwrap()).into_owned()
    }
}
