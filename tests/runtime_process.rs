//! The injected runtime in programs of their own: each is built by `rustc` with the
//! runtime as a module, the way an instrumented crate has it, and run as a process, so
//! that what the runtime does at its start, at the end of a thread and at the exit of the
//! process is what a test binary would see.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{OutputWithinLimit, fixture_command};

const RUNTIME: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/runtime/tmt_rt.rs");

fn work_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("runtime-process-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Builds `program` with the runtime as its `__tmt_rt` module.
fn build(dir: &Path, name: &str, flags: &[&str], program: &str) -> PathBuf {
    let source = dir.join(format!("{name}.rs"));
    let text = format!(
        "#![allow(unused)]\nextern crate std as __tmt_std;\n#[path = {RUNTIME:?}]\nmod __tmt_rt;\n{program}"
    );
    fs::write(&source, text).unwrap();
    let exe = dir.join(name);
    let output = fixture_command("rustc")
        .args(["--edition", "2021", "-o"])
        .arg(&exe)
        .args(flags)
        // Another `cc` first on the PATH may link programs that cannot unwind.
        .args(cfg!(target_os = "macos").then_some("-Clinker=/usr/bin/cc"))
        .arg(&source)
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "rustc failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    exe
}

struct Ended {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs the program; `None` when it has not ended in time (it is killed then).
fn run(exe: &Path, args: &[&str], envs: &[(&str, &Path)], limit: Duration) -> Option<Ended> {
    let mut command = fixture_command(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in envs {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            let output = common::wait_within_limit(child).unwrap();
            return Some(Ended {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The trace lines of one site: the fields after the kind and the site.
fn lines_of(trace: &str, kind: &str, site: u32) -> Vec<Vec<String>> {
    let head = format!("{kind}\t{site}\t");
    trace
        .lines()
        .filter_map(|line| line.strip_prefix(&head))
        .map(|rest| rest.split('\t').map(str::to_string).collect())
        .collect()
}

const LIMIT: Duration = Duration::from_secs(60);

/// A global allocator with instrumented code in it, the probes written as the
/// instrumenter renders them: a statement (site 3), a comparison (site 5000, a number
/// past the tables a thread has so far, so that recording it has to allocate), and a
/// statement in `dealloc` (site 4). `main` allocates, also on a thread with a name (which
/// keeps a backlog and writes it at its end), and has a site of its own (site 7).
const COUNTING_ALLOCATOR: &str = r#"
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use crate::__tmt_rt::{ValAny, ValNum};

static COUNTED: AtomicUsize = AtomicUsize::new(0);
static LARGE: AtomicUsize = AtomicUsize::new(0);
static FREED: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if crate::__tmt_rt::live(3u32) { COUNTED.fetch_add(1, Ordering::Relaxed); }
        let size = layout.size();
        if (match (&size, &64usize) { (__tmt_l, __tmt_r) => {
            #[allow(unused_imports)] use crate::__tmt_rt::{ValAny as _, ValNum as _};
            crate::__tmt_rt::ord(5000u32, 2u8, __tmt_l, __tmt_r, (&crate::__tmt_rt::W(__tmt_l)).tmt_val(), (&crate::__tmt_rt::W(__tmt_r)).tmt_val()) } }) {
            LARGE.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if crate::__tmt_rt::live(4u32) { FREED.fetch_add(1, Ordering::Relaxed); }
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn main() {
    // The runtime has read its settings by now: the program allocated before `main`,
    // or does so here.
    drop(Box::new(0u8));
    let before = COUNTED.load(Ordering::Relaxed);
    let boxes: Vec<Box<u64>> = (0..100u64).map(Box::new).collect();
    let counted = COUNTED.load(Ordering::Relaxed) - before;
    let worker = std::thread::Builder::new()
        .name("worker".to_string())
        .spawn(|| {
            let mut kept = Vec::new();
            for round in 0..200usize {
                kept.push(vec![0u8; 200 - round]);
            }
            kept.len()
        })
        .unwrap();
    let rounds = worker.join().unwrap();
    if crate::__tmt_rt::live(7u32) { println!("counted {} boxes {} rounds {}", counted >= 100, boxes.len(), rounds); }
}
"#;

#[test]
fn probes_inside_the_global_allocator_do_not_stop_a_traced_run() {
    let dir = work_dir("allocator-trace");
    let exe = build(&dir, "counting", &[], COUNTING_ALLOCATOR);
    let trace = dir.join("trace");
    let ended = run(&exe, &[], &[("TMT_TRACE", &trace)], LIMIT).expect(
        "the traced program waits for itself: a probe in the allocator re-entered the runtime",
    );
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(ended.stdout, "counted true boxes 100 rounds 200\n");
    let trace = fs::read_to_string(&trace).unwrap();
    // The sites in the allocator are recorded where the program itself allocates and
    // frees, and so is the site outside of it.
    for site in [3, 4, 7] {
        assert!(
            !lines_of(&trace, "R", site).is_empty(),
            "site {site} is not in the trace:\n{trace}"
        );
    }
    // Both outcomes of the comparison in the allocator were seen (the worker allocates
    // from 200 bytes down to 1), by the thread that made them.
    let by_worker: Vec<_> = lines_of(&trace, "O", 5000)
        .into_iter()
        .filter(|fields| fields[0] == "worker")
        .collect();
    let relations = by_worker
        .iter()
        .fold(0u8, |all, fields| all | fields[1].parse::<u8>().unwrap());
    assert_eq!(relations, 1 | 2 | 4, "{trace}");
    // The nearest distances on both sides: 65 and 63 bytes against 64.
    assert!(by_worker.iter().any(|fields| fields[4] == "1"), "{trace}");
    assert!(by_worker.iter().any(|fields| fields[3] == "-1"), "{trace}");
}

#[test]
fn a_mutant_inside_the_global_allocator_is_applied_and_the_run_ends() {
    let dir = work_dir("allocator-mutant");
    let exe = build(&dir, "counting", &[], COUNTING_ALLOCATOR);
    // The statement in `alloc` is deleted: nothing is counted once the runtime knows.
    let ended = run(&exe, &[], &[("TMT_MUTANT", Path::new("3:del"))], LIMIT)
        .expect("the program with a mutant in its allocator waits for itself");
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(ended.stdout, "counted false boxes 100 rounds 200\n");
    // A mutant elsewhere leaves the allocator as it is.
    let ended = run(&exe, &[], &[("TMT_MUTANT", Path::new("99:del"))], LIMIT)
        .expect("the program with a mutant outside its allocator waits for itself");
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(ended.stdout, "counted true boxes 100 rounds 200\n");
    // A mutant and a trace at once, as the effect traces of a survivor are taken.
    let trace = dir.join("trace");
    let ended = run(
        &exe,
        &[],
        &[("TMT_MUTANT", Path::new("7:del")), ("TMT_TRACE", &trace)],
        LIMIT,
    )
    .expect("the traced program with a mutant waits for itself");
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(ended.stdout, "");
    let trace = fs::read_to_string(&trace).unwrap();
    assert!(!lines_of(&trace, "R", 3).is_empty(), "{trace}");
    assert!(lines_of(&trace, "R", 7).is_empty(), "{trace}");
}

/// `x.abs()` as the instrumenter renders it (site 7), for a width and a kind of value
/// named by the arguments.
const ABS: &str = r#"
macro_rules! abs_of {
    ($ty:ty, $value:expr) => {{
        let x: $ty = match $value {
            "min" => <$ty>::MIN,
            "negative" => -5,
            "zero" => 0,
            _ => 5,
        };
        let x = std::hint::black_box(x);
        let result = (match (&(x)) { __tmt_a => {
            #[allow(unused_imports)] use crate::__tmt_rt::{AnyAbs as _, AbsPrim as _};
            (&crate::__tmt_rt::AbsWrap(__tmt_a)).tmt_abs(7u32, || (*__tmt_a).abs()) } });
        // What the mutant `x` would give in place of `x.abs()`.
        println!("{}", if result == x { "same" } else { "differs" });
    }};
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = args[2].as_str();
    match args[1].as_str() {
        "i8" => abs_of!(i8, value),
        "i16" => abs_of!(i16, value),
        "i32" => abs_of!(i32, value),
        "i64" => abs_of!(i64, value),
        "i128" => abs_of!(i128, value),
        "isize" => abs_of!(isize, value),
        other => panic!("unknown width {other}"),
    }
}
"#;

#[test]
fn abs_of_the_least_value_differs_from_its_mutant_in_every_profile() {
    const SAME: &str = "1";
    const DIFFERS: &str = "2";
    let dir = work_dir("abs-overflow");
    let mut built = std::collections::HashMap::new();
    for row in include_str!("data/abs_overflow.pict.tsv").lines().skip(1) {
        let fields: Vec<&str> = row.trim_end().split('\t').collect();
        let [width, value, overflow_checks, debug_assertions] = fields.as_slice() else {
            panic!("bad PICT row: {row}");
        };
        let exe = built
            .entry((*overflow_checks, *debug_assertions))
            .or_insert_with(|| {
                build(
                    &dir,
                    &format!("abs-{overflow_checks}-{debug_assertions}"),
                    &[
                        "-C",
                        &format!("overflow-checks={overflow_checks}"),
                        "-C",
                        &format!("debug-assertions={debug_assertions}"),
                    ],
                    ABS,
                )
            });
        let trace = dir.join("trace");
        let _ = fs::remove_file(&trace);
        let ended = run(exe, &[width, value], &[("TMT_TRACE", &trace)], LIMIT).expect(row);
        // The original: it panics on the least value exactly where overflow is checked,
        // whatever the other flag says, and gives the value back where it is not.
        let (panics, original) = match (*value, *overflow_checks) {
            ("min", "on") => (true, ""),
            ("min", "off") | ("zero", _) | ("positive", _) => (false, "same\n"),
            ("negative", _) => (false, "differs\n"),
            other => panic!("unknown row {other:?}"),
        };
        assert_eq!(ended.code != Some(0), panics, "{row}: {}", ended.stderr);
        assert_eq!(
            ended.stderr.contains("attempt to negate with overflow"),
            panics,
            "{row}: {}",
            ended.stderr
        );
        assert_eq!(ended.stdout, original, "{row}");
        // What the probe recorded. A test that feeds the least value is taken to tell the
        // mutant apart in every profile: where overflow is not checked that asks for a run
        // the mutant passes, and never hides one it would fail.
        let expected = match *value {
            "min" | "negative" => DIFFERS,
            _ => SAME,
        };
        let recorded = fs::read_to_string(&trace).unwrap();
        let bits = lines_of(&recorded, "A", 7);
        assert_eq!(bits.len(), 1, "{row}: {recorded}");
        assert_eq!(bits[0][1], expected, "{row}: {recorded}");
    }
    assert_eq!(built.len(), 4);
}

/// A worker with a name counts towards a bound it does not reach (`i < 1000` at site 5,
/// true in every round: the difference comes nearer to zero and nothing else is new) and
/// tells `main` when it is done. What happens
/// then is the argument: `exit` leaves at once with the worker alive, `join` lets the
/// worker end first, `wait` leaves the worker alive and waits for the argument's file to
/// have the nearest difference.
const COUNTING_WORKER: &str = r#"
use crate::__tmt_rt::{ValAny, ValNum};

fn below(i: u64, bound: u64) -> bool {
    (match (&i, &bound) { (__tmt_l, __tmt_r) => {
        #[allow(unused_imports)] use crate::__tmt_rt::{ValAny as _, ValNum as _};
        crate::__tmt_rt::ord(5u32, 0u8, __tmt_l, __tmt_r, (&crate::__tmt_rt::W(__tmt_l)).tmt_val(), (&crate::__tmt_rt::W(__tmt_r)).tmt_val()) } })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let stay = args[1] != "join";
    let (done, is_done) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("pool-worker".to_string())
        .spawn(move || {
            let mut rounds = 0u64;
            for round in 0..1000 {
                rounds += below(round, 1000) as u64;
            }
            done.send(rounds).unwrap();
            while stay {
                std::thread::park();
            }
        })
        .unwrap();
    assert_eq!(is_done.recv().unwrap(), 1000);
    match args[1].as_str() {
        "exit" => {}
        "join" => worker.join().unwrap(),
        _ => {
            let nearest = "\t-1\t";
            let started = std::time::Instant::now();
            while !std::fs::read_to_string(&args[2]).unwrap().contains(nearest) {
                assert!(started.elapsed() < std::time::Duration::from_secs(30), "never written");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}
"#;

/// The differences below zero that the trace has for the worker at site 5.
fn worker_distances(trace: &Path) -> Vec<i128> {
    let trace = fs::read_to_string(trace).unwrap();
    let lines = lines_of(&trace, "O", 5);
    assert!(
        lines.iter().all(|fields| fields[0] == "pool-worker"),
        "{trace}"
    );
    // The one outcome there was, in every line.
    assert!(lines.iter().all(|fields| fields[1] == "1"), "{trace}");
    lines
        .iter()
        .filter_map(|fields| fields[3].parse().ok())
        .collect()
}

/// A known limit, kept here so that a change of it is seen. A thread with a name keeps
/// back the summaries that only bring a known difference nearer to zero; they are written
/// when a thread ends and every 20 ms. A process that exits with such a thread alive,
/// sooner than that, leaves without them. What the trace then says is less than what
/// happened, never more: the site is there with every outcome that was seen (news of
/// that kind is written at once, with the nearest differences known by then), with a
/// difference further from zero. The analysis may ask for an input a test already gave (a
/// gap that is not one); it cannot miss a gap for it.
///
/// This is a program that a test starts. The test binary itself, which the driver starts,
/// writes everything when it exits (`a_test_binary_writes_everything_it_kept_when_it_exits`).
#[test]
fn a_thread_alive_at_the_exit_may_leave_nearer_differences_unwritten_but_no_outcome() {
    let dir = work_dir("exit-backlog");
    let exe = build(&dir, "worker", &[], COUNTING_WORKER);
    let trace = dir.join("trace-exit");
    let ended = run(&exe, &["exit"], &[("TMT_TRACE", &trace)], LIMIT).unwrap();
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let distances = worker_distances(&trace);
    // The site and its outcome are in the trace with the first difference: that was
    // news of its own kind, written at once. The nearest one (-1) is there only if the
    // 20 ms came round before the exit; nothing nearer than what happened ever is.
    assert!(distances.contains(&-1000), "{distances:?}");
    assert!(
        distances.iter().all(|d| (-1000..=-1).contains(d)),
        "{distances:?}"
    );

    // With the worker ended before the exit, the nearest difference is written by its end.
    let trace = dir.join("trace-join");
    let ended = run(&exe, &["join"], &[("TMT_TRACE", &trace)], LIMIT).unwrap();
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let distances = worker_distances(&trace);
    assert!(distances.contains(&-1), "{distances:?}");

    // With the worker alive and the process going on, it is written within the 20 ms
    // (the program waits until it reads it in the trace).
    let trace = dir.join("trace-wait");
    let ended = run(
        &exe,
        &["wait", trace.to_str().unwrap()],
        &[("TMT_TRACE", &trace)],
        LIMIT,
    )
    .unwrap();
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let distances = worker_distances(&trace);
    assert!(distances.contains(&-1), "{distances:?}");
}

/// Probes at as many sites as asked for, so that each is news and takes the locks, on
/// threads that all do so at once; `errno` is what the failed call left, every time.
/// Whether a lock that is waited for changes `errno` depends on the system, so the
/// allocator, which the runtime uses for every line, always does.
#[cfg(unix)]
const ERRNO: &str = r#"
use crate::__tmt_rt::{ValAny, ValNum};
use std::os::raw::{c_char, c_int};

unsafe extern "C" {
    fn access(path: *const c_char, mode: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
}

struct Failing;

unsafe impl std::alloc::GlobalAlloc for Failing {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        unsafe { close(-1); std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { close(-1); std::alloc::System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Failing = Failing;

fn is_minus_one(site: u32, value: c_int) -> bool {
    crate::__tmt_rt::eq(site, 4, &value, &-1, crate::__tmt_rt::W(&value).tmt_val(), crate::__tmt_rt::W(&-1i32).tmt_val())
}

fn main() {
    let missing = std::ffi::CString::new("/no/such/file/anywhere").unwrap();
    let start = std::sync::Arc::new(std::sync::Barrier::new(16));
    let threads: Vec<_> = (0..16u32)
        .map(|thread| {
            let (missing, start) = (missing.clone(), start.clone());
            std::thread::Builder::new()
                .name(format!("test-{thread}"))
                .spawn(move || {
                    start.wait();
                    let mut wrong = 0;
                    for round in 0..2000u32 {
                        let value = unsafe { access(missing.as_ptr(), 0) };
                        use crate::__tmt_rt::{ADD, ArithNum, ret};
                        ret(2001, true);
                        // Both replacements differ first. Later agreement with multiplication is redundant.
                        let (a, b) = if round == 0 { (3, 1) } else { (2, 2) };
                        i32::tmt_run(2002, ADD, a, b);
                        if is_minus_one(round, value) && is_minus_one(round, value) {
                            let error = std::io::Error::last_os_error();
                            wrong += (error.kind() != std::io::ErrorKind::NotFound) as u32;
                        }
                    }
                    wrong
                })
                .unwrap()
        })
        .collect();
    let wrong: u32 = threads.into_iter().map(|thread| thread.join().unwrap()).sum();
    println!("wrong {wrong}");
}
"#;

#[cfg(unix)]
#[test]
fn a_probe_leaves_errno_as_the_failed_call_set_it() {
    let dir = work_dir("errno");
    let exe = build(&dir, "errno", &[], ERRNO);
    let driver = PathBuf::from(std::process::id().to_string());
    // As a program that a test starts (a write for each line) and as the test binary.
    for as_test_binary in [false, true] {
        let trace = dir.join(format!("trace-{as_test_binary}"));
        let mut envs = vec![("TMT_TRACE", trace.as_path())];
        if as_test_binary {
            envs.push(("TMT_DRIVER", &driver));
        }
        let ended = run(&exe, &[], &envs, LIMIT).unwrap();
        assert_eq!(ended.stdout, "wrong 0\n", "{}", ended.stderr);
        let recorded = fs::read_to_string(&trace).unwrap();
        assert_eq!(recorded.matches("O\t").count(), 16 * 2000);
        let arithmetic: Vec<_> = recorded
            .lines()
            .filter(|line| line.starts_with("A\t2002\t"))
            .collect();
        assert_eq!(arithmetic.len(), 16);
        assert!(arithmetic.iter().all(|line| line.ends_with("\t18")));
    }
}

/// The first probe comes after the limit of open files was lowered to one more than are
/// open: the code can open its file only if the trace took none of what is left.
#[cfg(unix)]
const LIMITED: &str = r#"
use std::os::raw::{c_int, c_ulonglong};
use std::os::unix::io::AsRawFd;

#[repr(C)]
struct Limit { soft: c_ulonglong, hard: c_ulonglong }

unsafe extern "C" {
    fn setrlimit(resource: c_int, limit: *const Limit) -> c_int;
}

const RLIMIT_NOFILE: c_int = if cfg!(target_os = "linux") { 7 } else { 8 };

fn main() {
    let next = std::fs::File::open("/dev/null").unwrap().as_raw_fd() as c_ulonglong;
    let limit = Limit { soft: next + 1, hard: next + 1 };
    assert_eq!(unsafe { setrlimit(RLIMIT_NOFILE, &limit) }, 0);
    assert!(crate::__tmt_rt::live(3));
    std::fs::File::open("/dev/null").unwrap();
    println!("opened");
}
"#;

#[cfg(unix)]
#[test]
fn a_program_that_limits_its_open_files_has_the_same_number_left_when_traced() {
    let dir = work_dir("limited");
    let exe = build(&dir, "limited", &[], LIMITED);
    let trace = dir.join("trace");
    for envs in [&[][..], &[("TMT_TRACE", trace.as_path())][..]] {
        let ended = run(&exe, &[], envs, LIMIT).unwrap();
        assert_eq!(ended.stdout, "opened\n", "{envs:?}: {}", ended.stderr);
    }
    let recorded = fs::read_to_string(&trace).unwrap();
    assert_eq!(lines_of(&recorded, "R", 3).len(), 1, "{recorded}");
}

/// Closes the descriptors it finds open, as a daemon does, and opens a file of its own in
/// their place before the first probe.
#[cfg(unix)]
const CLOSES_ALL: &str = r#"
use std::io::Write;
unsafe extern "C" { fn close(fd: i32) -> i32; }

fn main() {
    for fd in 3..64 { unsafe { close(fd); } }
    let mut own = std::fs::File::create(std::env::args().nth(1).unwrap()).unwrap();
    assert!(crate::__tmt_rt::live(3));
    own.write_all(b"mine").unwrap();
}
"#;

#[cfg(unix)]
#[test]
fn a_descriptor_that_became_another_file_is_not_written_to() {
    let dir = work_dir("closes-all");
    let exe = build(&dir, "closes", &[], CLOSES_ALL);
    let (trace, own) = (dir.join("trace"), dir.join("own"));
    let ended = run(
        &exe,
        &[own.to_str().unwrap()],
        &[("TMT_TRACE", &trace)],
        LIMIT,
    )
    .unwrap();
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    assert_eq!(fs::read_to_string(&own).unwrap(), "mine");
    let recorded = fs::read_to_string(&trace).unwrap();
    assert_eq!(lines_of(&recorded, "R", 3).len(), 1, "{recorded}");
}

/// A process without a standard stream gives its number to the next file opened: that
/// must not be the trace, or what the program prints would go there.
#[cfg(unix)]
#[test]
fn the_trace_does_not_take_the_place_of_a_closed_standard_stream() {
    let dir = work_dir("closed-stdout");
    let exe = build(
        &dir,
        "prints",
        &[],
        r#"fn main() { println!("printed"); assert!(crate::__tmt_rt::live(3)); println!("printed"); }"#,
    );
    let trace = dir.join("trace");
    let status = fixture_command("sh")
        .args(["-c", "exec \"$0\" >&-"])
        .arg(&exe)
        .env("TMT_TRACE", &trace)
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
    assert_eq!(fs::read_to_string(&trace).unwrap(), "R\t3\t?\t1\n");
}

/// Threads record at many sites, more than the buffer holds, and one of them stays alive
/// with nearer differences in its backlog. Then the process ends as the argument says.
#[cfg(unix)]
const MANY_LINES: &str = r#"
use crate::__tmt_rt::{ValAny, ValNum};
unsafe extern "C" { fn fork() -> i32; fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32; }

fn below(i: u64, bound: u64) -> bool {
    crate::__tmt_rt::ord(5, 0, &i, &bound, crate::__tmt_rt::W(&i).tmt_val(), crate::__tmt_rt::W(&bound).tmt_val())
}

fn main() {
    let how = std::env::args().nth(1).unwrap();
    let workers: Vec<_> = (0..4u32)
        .map(|worker| {
            std::thread::Builder::new()
                .name(format!("a-test-with-quite-a-long-name-{worker}"))
                .spawn(|| for site in 100..2100 { assert!(crate::__tmt_rt::live(site)); })
                .unwrap()
        })
        .collect();
    for worker in workers { worker.join().unwrap(); }
    let (done, is_done) = std::sync::mpsc::channel();
    let by_worker = how == "exit-in-thread";
    std::thread::Builder::new()
        .name("pool-worker".to_string())
        .spawn(move || {
            for round in 0..1000 { assert!(below(round, 1000)); }
            if by_worker { std::process::exit(7); }
            done.send(()).unwrap();
            loop { std::thread::park(); }
        })
        .unwrap();
    is_done.recv().unwrap();
    assert!(crate::__tmt_rt::live(3));
    match how.as_str() {
        "return" => {}
        "exit" => std::process::exit(7),
        // As the test harness does: the test's thread panics, and the process says so.
        "panic" => {
            let test = std::thread::Builder::new().name("panics".to_string());
            let test = test.spawn(|| { panic!("on purpose") }).unwrap();
            assert!(test.join().is_err());
            std::process::exit(101)
        }
        "abort" => std::process::abort(),
        "exec" => panic!("{}", std::os::unix::process::CommandExt::exec(&mut std::process::Command::new("true"))),
        // The child leaves through `exit` with a copy of the parent's buffer.
        "fork" => unsafe {
            let child = fork();
            if child == 0 { std::process::exit(0); }
            let mut status = 0;
            assert_eq!(waitpid(child, &mut status, 0), child);
            assert_eq!(status, 0);
        },
        other => panic!("{other}"),
    }
}
"#;

/// The trace of `MANY_LINES`, each line whole and there once.
#[cfg(unix)]
fn assert_all_sites(trace: &Path, how: &str) -> String {
    let recorded = fs::read_to_string(trace).unwrap();
    assert!(recorded.ends_with('\n'), "{how}");
    let mut sites = std::collections::HashMap::new();
    for line in recorded.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["R", site, test, "1"] => {
                *sites
                    .entry((site.to_string(), test.to_string()))
                    .or_insert(0) += 1
            }
            ["T", "5", _, _, _, _] => {}
            ["O", "5", "pool-worker", ..] if fields.len() == 10 => {}
            _ => panic!("{how}: not a line of the trace: {line:?}"),
        }
    }
    assert!(sites.values().all(|times| *times == 1), "{how}");
    let of_workers = sites.keys().filter(|(site, _)| site != "3").count();
    assert_eq!(of_workers, 4 * 2000, "{how}");
    recorded
}

#[cfg(unix)]
#[test]
fn a_test_binary_writes_everything_it_kept_when_it_exits() {
    let dir = work_dir("kept-lines");
    let exe = build(&dir, "lines", &[], MANY_LINES);
    let driver = PathBuf::from(std::process::id().to_string());
    for (how, code) in [
        ("return", 0),
        ("exit", 7),
        ("exit-in-thread", 7),
        ("panic", 101),
        ("fork", 0),
    ] {
        let trace = dir.join(format!("trace-{how}"));
        let ended = run(
            &exe,
            &[how],
            &[("TMT_TRACE", &trace), ("TMT_DRIVER", &driver)],
            LIMIT,
        )
        .unwrap();
        assert_eq!(ended.code, Some(code), "{how}: {}", ended.stderr);
        let recorded = assert_all_sites(&trace, how);
        let main = lines_of(&recorded, "R", 3).len();
        assert_eq!(main, usize::from(how != "exit-in-thread"), "{how}");
        // Also what the thread that is still alive had put off.
        assert!(worker_distances(&trace).contains(&-1), "{how}");
    }
}

/// A program that a test starts may be stopped in ways nothing in it hears of. It has the
/// variable of the test binary, but not its parent, and writes each line at once.
#[cfg(unix)]
#[test]
fn a_program_started_by_a_test_loses_no_line_however_it_ends() {
    let dir = work_dir("program-lines");
    let exe = build(&dir, "lines", &[], MANY_LINES);
    let not_the_parent = PathBuf::from(std::os::unix::process::parent_id().to_string());
    for how in ["abort", "exec", "return"] {
        let trace = dir.join(format!("trace-{how}"));
        run(
            &exe,
            &[how],
            &[("TMT_TRACE", &trace), ("TMT_DRIVER", &not_the_parent)],
            LIMIT,
        )
        .unwrap();
        let recorded = assert_all_sites(&trace, how);
        assert_eq!(lines_of(&recorded, "R", 3).len(), 1, "{how}");
    }
}

/// Comparisons as the instrumenter renders them, at a site for each pair of types.
const COMPARED_TYPES: &str = r#"
use crate::__tmt_rt::{ValAny, ValNum};

macro_rules! alike {
    ($site:expr, $a:expr, $b:expr) => {
        (match (&$a, &$b) { (__tmt_l, __tmt_r) => {
            #[allow(unused_imports)] use crate::__tmt_rt::{ValAny as _, ValNum as _};
            crate::__tmt_rt::eq($site, 4u8, __tmt_l, __tmt_r, (&crate::__tmt_rt::W(__tmt_l)).tmt_val(), (&crate::__tmt_rt::W(__tmt_r)).tmt_val()) } })
    };
}

/// Without data, but what it equals goes by something else.
struct Flag;
static SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
impl PartialEq for Flag {
    fn eq(&self, _: &Flag) -> bool {
        SET.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn main() {
    let empty: &[u8] = &[];
    assert!(alike!(1, [0u8; 0], [0u8; 0]));
    assert!(alike!(2, (), ()));
    // The types of these have other values.
    assert!(alike!(3, *empty, *empty));
    assert!(alike!(4, *"", *""));
    assert!(alike!(5, *empty, [0u8; 0]));
    assert!(alike!(6, [0u8; 1], [0u8; 1]));
    assert!(alike!(7, empty, empty));
    assert!(alike!(8, Vec::<u8>::new(), [0u8; 0]));
    assert!(alike!(9, Flag, Flag));
    assert!(alike!(10, [Flag], [Flag]));
}
"#;

/// An empty array and an empty slice look the same to a test, but only the slice can be
/// longer in another one.
#[test]
fn only_types_without_data_are_noted_as_such() {
    let dir = work_dir("no-data");
    let exe = build(&dir, "no-data", &[], COMPARED_TYPES);
    let trace = dir.join("trace.tsv");
    let ended = run(&exe, &[], &[("TMT_TRACE", &trace)], LIMIT).unwrap();
    assert_eq!(ended.code, Some(0), "{}", ended.stderr);
    let trace = fs::read_to_string(&trace).unwrap();
    for site in 1..=10 {
        assert!(!lines_of(&trace, "O", site).is_empty(), "{site}: {trace}");
        let noted = !lines_of(&trace, "Z", site).is_empty();
        assert_eq!(noted, site <= 2, "{site}: {trace}");
    }
}
