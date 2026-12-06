//! A corpus of common ways of writing code that the instrumentation once broke: every
//! probe of it must compile in editions 2021 and 2024 with no site disabled (no repair
//! round), the instrumented program must compute what the original does, and every source
//! mutant of it must parse.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

/// What the corpus computes, also written out here so that the instrumented build can be
/// checked against it.
fn xorshift(mut x: u64) -> u64 {
    x ^= x >> 33;
    x ^= x << 13;
    x ^= x >> 7;
    x
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

const CORPUS: &str = r#"
pub struct Lexer {
    pos: usize,
    buf: Vec<u8>,
}

impl Lexer {
    fn peek_len(&self) -> usize {
        if self.pos < self.buf.len() { 2 } else { 0 }
    }
    pub fn advance(&mut self) -> usize {
        self.pos += self.peek_len();
        self.pos
    }
}

pub fn xorshift(mut x: u64) -> u64 {
    x ^= x >> 33;
    x ^= x << 13;
    x ^= x >> 7;
    x
}

pub fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

pub fn at_least(i: u32, n: usize) -> bool {
    i as usize >= n
}

pub fn above(i: u32, n: usize) -> bool {
    i as usize > n
}

pub fn at_most(i: u32, n: usize) -> bool {
    i as usize <= n
}

pub fn high_bits(x: u32) -> u64 {
    x as u64 >> 8
}

pub fn sum_above(a: usize, i: u32, n: usize) -> bool {
    a + i as usize > n
}

fn is_end(word: &str) -> bool {
    word == "end"
}

pub fn says_end(line: &str) -> bool {
    is_end(line.to_lowercase().trim())
}

pub fn says_end_too(line: &str) -> bool {
    line.to_string().trim_end() == "end"
}

pub fn pick(fast: bool, a: u32, b: u32) -> u32 {
    let total;
    if fast {
        total = a + 1;
    } else {
        total = b;
    }
    let mut acc;
    acc = total;
    for step in 0..a {
        acc = acc + step;
    }
    acc
}

fn limit() -> u32 {
    4
}

pub static OVER_LIMIT: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| limit() > 3);

pub const CHECK: fn(u32) -> bool = |n| n > 3;

pub const fn checker() -> fn(u32) -> bool {
    |n| n > 7
}

pub struct Gauge;

const _: () = {
    impl Gauge {
        pub fn full(&self, level: u32) -> bool {
            level >= 9
        }
    }
};

pub fn traced(a: u32) -> u32 {
    #[cfg(test)]
    {
        if a > 10 {
            return a - 10;
        }
    }
    #[cfg(test)]
    if a > 20 {
        return a;
    }
    #[cfg_attr(test, mutants::skip)]
    std::hint::black_box(a * 3);
    a + 1
}
"#;

fn main_checks() -> String {
    let lexer_result = 2;
    format!(
        r#"
fn main() {{
    let mut lexer = Lexer {{ pos: 0, buf: vec![1, 2, 3] }};
    assert_eq!(lexer.advance(), {lexer_result});
    assert_eq!(xorshift(7), {xorshift7}u64);
    assert_eq!(xorshift(0x1234_5678_9abc), {xorshift_big}u64);
    assert_eq!(fnv(b"tmt"), {fnv_tmt}u64);
    assert!(at_least(3, 3) && !at_least(2, 3));
    assert!(above(4, 3) && !above(3, 3));
    assert!(at_most(3, 3) && !at_most(4, 3));
    assert_eq!(high_bits(0x1234), 0x12);
    assert!(sum_above(1, 3, 3) && !sum_above(0, 3, 3));
    assert!(says_end("  END ") && !says_end("ends"));
    assert!(says_end_too("end  ") && !says_end_too(" end"));
    assert_eq!(pick(true, 3, 9), 7);
    assert_eq!(pick(false, 2, 9), 10);
    assert!(*OVER_LIMIT);
    assert!(CHECK(4) && !CHECK(3));
    assert!(checker()(8) && !checker()(7));
    assert!(Gauge.full(9) && !Gauge.full(8));
    assert_eq!(traced(5), 6);
}}
"#,
        xorshift7 = xorshift(7),
        xorshift_big = xorshift(0x1234_5678_9abc),
        fnv_tmt = fnv(b"tmt"),
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tmt-compile-corpus-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Builds `main.rs` (and the runtime beside it) as a program of the given edition and runs
/// it. Panics with the compiler's output when the build fails.
fn build_and_run(dir: &Path, source: &str, edition: &str) {
    std::fs::write(dir.join("main.rs"), source).unwrap();
    std::fs::write(dir.join(format!("{RUNTIME_MOD}.rs")), crate::RUNTIME_SOURCE).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = Command::new(rustc)
        .args([
            "--edition",
            edition,
            "--crate-type",
            "bin",
            "-C",
            "opt-level=0",
        ])
        .args(["--crate-name", "corpus", "-o"])
        .arg(dir.join("corpus"))
        .arg(dir.join("main.rs"))
        .env_remove("TMT_MUTANT")
        .env_remove("TMT_TRACE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "edition {edition}: the instrumented corpus does not compile:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = Command::new(dir.join("corpus"))
        .env_remove("TMT_MUTANT")
        .env_remove("TMT_TRACE")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "edition {edition}: the instrumented corpus computes otherwise:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

fn site_at<'a>(sites: &'a [Site], text: &str) -> Option<&'a Site> {
    sites.iter().find(|site| site.text == text)
}

#[test]
fn common_code_is_instrumented_without_a_repair_round_in_both_editions() {
    let found = discover(CORPUS, 0).unwrap();
    // The sites the corpus is about are probes, not left to a build of their own.
    for text in [
        "x ^= x >> 33",
        "x ^= x << 13",
        "self.pos += self.peek_len()",
        "hash ^= *byte as u64",
        "limit() > 3",
        "n > 3",
        "n > 7",
        "level >= 9",
        "i as usize >= n",
        "x as u64 >> 8",
    ] {
        assert!(
            site_at(&found.sites, text).is_some(),
            "no probe for `{text}`: {:#?}",
            found
                .rebuild_sites
                .iter()
                .map(|s| &s.text)
                .collect::<Vec<_>>()
        );
    }
    assert!(
        found
            .sites
            .iter()
            .any(|site| matches!(site.kind, SiteKind::StrTrim { .. })
                && site.text.contains("to_lowercase")),
        "no trim probe"
    );
    // Nothing under `#[cfg(test)]` or `#[mutants::skip]` is a site.
    for text in ["a > 10", "a - 10", "a > 20", "a * 3"] {
        assert!(
            site_at(&found.sites, text).is_none() && site_at(&found.rebuild_sites, text).is_none(),
            "`{text}` is test-only or skipped"
        );
    }
    // The assignments that initialise a `let` written without a value are not deleted;
    // a later assignment, after the first one on the way, is.
    for text in ["total = a + 1;", "total = b;", "acc = total;"] {
        assert!(
            !found
                .sites
                .iter()
                .chain(&found.rebuild_sites)
                .any(|site| matches!(site.kind, SiteKind::Stmt) && site.text == text),
            "`{text}` initialises a deferred `let`"
        );
    }
    assert!(
        found
            .sites
            .iter()
            .any(|site| matches!(site.kind, SiteKind::Stmt) && site.text == "acc = acc + step;"),
        "a reassignment of an initialised variable is still deleted"
    );

    let rendered = render(CORPUS, &found.sites, &|_| true).text;
    for edition in ["2021", "2024"] {
        let dir = scratch(edition);
        let program = format!(
            "{rendered}\n{}\n#[doc(hidden)]\nextern crate std as __tmt_std;\n#[doc(hidden)]\nmod {RUNTIME_MOD};\n",
            main_checks()
        );
        build_and_run(&dir, &program, edition);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Applies a source mutant to the text it was made for.
pub(super) fn apply(source: &str, mutant: &SourceMutant) -> String {
    format!(
        "{}{}{}",
        &source[..mutant.start],
        mutant.replacement,
        &source[mutant.end..]
    )
}

/// Every source mutant of a site, in each way the driver makes them.
pub(super) fn all_source_mutants(source: &str, site: &Site) -> Vec<SourceMutant> {
    let mut plain = source_mutants(site);
    plain.extend(source_boundary_mutant(site));
    let mut literal = plain.clone();
    literal_operator_mutants(source, site, &mut literal);
    plain.extend(literal);
    keep_line_ends(source, &mut plain);
    plain
}

#[test]
fn every_source_mutant_of_the_corpus_parses() {
    let found = discover(CORPUS, 0).unwrap();
    for site in found.sites.iter().chain(&found.rebuild_sites) {
        for mutant in all_source_mutants(CORPUS, site) {
            let mutated = apply(CORPUS, &mutant);
            assert!(
                syn::parse_file(&mutated).is_ok(),
                "`{}` with `{}` for `{}` does not parse: `{}`",
                site.text,
                mutant.into,
                mutant.what,
                &mutated[mutant.start.saturating_sub(10)
                    ..(mutant.start + mutant.replacement.len() + 10).min(mutated.len())]
            );
        }
    }
}
