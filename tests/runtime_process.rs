//! The injected runtime in programs of their own: each is built by `rustc` with the
//! runtime as a module, the way an instrumented crate has it, and run as a process, so
//! that what the runtime does at its start, at the end of a thread and at the exit of the
//! process is what a test binary would see.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::fixture_command;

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
        .arg(&source)
        .output()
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
            let output = child.wait_with_output().unwrap();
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
    for row in include_str!("data/abs-overflow.pict.tsv").lines().skip(1) {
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
