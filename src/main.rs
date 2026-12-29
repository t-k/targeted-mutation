use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Parser;
use targeted_mutation::{config, driver, explain, report, rules};

const HEADING_TARGET: &str = "Target & Scope";
const HEADING_MUTATION: &str = "Mutation Mode";
const HEADING_TESTS: &str = "Test Execution & Selection";
const HEADING_OUTPUT: &str = "Output & Baselines";
const HEADING_BUILD: &str = "Performance & Cargo Build";
const HEADING_WORK: &str = "Work Directory & Fixtures";

const SHORT_EXAMPLES: &str = "\
Examples:
  cargo tmt                               Analyse the current package
  cargo tmt --since main                  Analyse changes since `main`
  cargo tmt --rebuild                     Also build source-only mutants and witnesses
  cargo tmt --format sarif > tmt.sarif    Write SARIF 2.1.0 output

Run `cargo tmt --help` for detailed option descriptions and exit codes.";

const LONG_EXAMPLES: &str = "\
Examples:
  cargo tmt                               Analyse the current package
  cargo tmt --since main                  Analyse changes since `main`
  cargo tmt --rebuild                     Also build source-only mutants and witnesses
  cargo tmt --workspace --format jsonl    Stream one JSON record per workspace member
  cargo tmt --format sarif > tmt.sarif    Write SARIF 2.1.0 for code scanning
  cargo tmt --source-only --shard 0/4     Run one shard in CI

Exit codes:
  0    No gap fails the run (none found, or the gap gate is off with --no-fail-on-gaps)
  1    Analysis, configuration or CLI error (invalid arguments or baseline tests failed)
  2    Test gaps found
  3    Incomplete evaluation (unconfirmed timeouts, unstable predictions, audit discrepancies,
       no mutants executed, every mutant unreached, source-only timeout/unevaluated,
       or a file changed since --since REV that was not evaluated)
  129  Interrupted by SIGHUP (partial report)
  130  Interrupted by SIGINT (partial report)
  131  Interrupted by SIGQUIT (partial report)
  143  Interrupted by SIGTERM (partial report)
  Precedence: interrupted > 1 > 3 > 2 > 0, also between the members of a workspace

Config file:
  Auto-discovered from the target directory upward to the directory that holds `.git`,
  that directory included; outside a repository, to the nearest workspace root
  (`[workspace]` in Cargo.toml); with neither, only the target directory is searched:
    tmt.toml, .config/tmt.toml, .cargo/tmt.toml
  The first directory with one of them decides; two of them in one directory are an error.
  Settings go into `[rust]` and `[rust.package.<name>]`. The tables of the other TMT tools
  ([c], [go], [kotlin], [swift], [python], [ts], [fstar]) are left to them. A file without
  any of these tables may have the settings at its top level and in [package.<name>].
  Precedence: built-in defaults < [rust] < [rust.package.<name>] < CLI flags.
  Use --config FILE to load a specific file, or --no-config to disable discovery.

Report counts (JSON):
  mutants_run = mutants_killed + mutants_survived
  mutants_timed_out is a subset of mutants_killed (mutants_timed_out <= mutants_killed)
  mutants_survived = survivor_breakdown.{reported + suppressed + redundant_constant + preexisting_unchanged + unchanged_not_compared + unconfirmed_gap}
  evaluation is \"partial\" when mutants_not_built, mutants_not_evaluated, skipped_sites, unparseable_source, unchanged_not_compared, unconfirmed timeouts, source-only timeouts, or weakened-test narrowing/capping remain";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum OutputFormat {
    /// Human-readable terminal report.
    #[default]
    Text,
    /// Pretty-printed JSON report.
    Json,
    /// One compact JSON record per completed package (streamed).
    Jsonl,
    /// SARIF 2.1.0 for code scanning tools.
    Sarif,
    /// GitHub-flavored Markdown report with per-file summary table.
    Markdown,
    /// Compact GitHub-flavored Markdown PR summary with folded `<details>` findings.
    MarkdownSummary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Sharding {
    Slice,
    RoundRobin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum TimeoutRecheck {
    Serial,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum TestTool {
    #[default]
    Cargo,
    Nextest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
enum ExplainFormat {
    #[default]
    Text,
    Json,
}

/// Inspect a single finding from a JSON or JSONL report in detail.
#[derive(Parser)]
#[command(
    name = "cargo-tmt explain",
    bin_name = "cargo tmt explain",
    version,
    about = "Inspect a single finding from a JSON or JSONL report (or piped stdin)"
)]
struct ExplainCli {
    /// Finding ID, `file:line:column` site, or unique ID prefix.
    id: String,

    /// Read the JSON or JSONL report from FILE instead of stdin.
    #[arg(long, value_name = "FILE")]
    from: Option<PathBuf>,

    /// Output format.
    #[arg(long, value_enum, value_name = "FORMAT", default_value_t = ExplainFormat::Text)]
    format: ExplainFormat,
}

fn run_explain(args: Vec<std::ffi::OsString>) -> ExitCode {
    let cli = match ExplainCli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            if err.use_stderr() {
                eprint!("{}", report::sanitize_terminal(&err.render().to_string()));
                return ExitCode::FAILURE;
            }
            let _ = err.print();
            return ExitCode::SUCCESS;
        }
    };
    let text = match explain::read_report_input(cli.from.as_deref()) {
        Ok(text) => text,
        Err(err) => {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return ExitCode::FAILURE;
        }
    };
    let findings = match explain::parse_findings(&text) {
        Ok(findings) => findings,
        Err(err) => {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return ExitCode::FAILURE;
        }
    };
    let found = match explain::resolve_findings(&findings, &cli.id) {
        Ok(found) => found,
        Err(err) => {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return ExitCode::FAILURE;
        }
    };
    use std::io::Write as _;
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    let write_res: std::io::Result<()> = match cli.format {
        ExplainFormat::Text => (|| {
            for (idx, item) in found.iter().enumerate() {
                if idx > 0 {
                    writeln!(stdout)?;
                }
                write!(stdout, "{}", explain::render_explanation_text(item))?;
            }
            stdout.flush()
        })(),
        ExplainFormat::Json => (|| {
            writeln!(stdout, "{}", explain::render_explanations_json(&found))?;
            stdout.flush()
        })(),
    };
    if let Err(err) = write_res {
        eprintln!(
            "tmt: error: failed to write report: {}",
            report::sanitize_terminal(&err.to_string())
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Targeted mutation testing: finds the wrong implementations your tests would let
/// through, and says which input or assertion would catch them.
#[derive(Parser)]
#[command(
    name = "cargo-tmt",
    bin_name = "cargo tmt",
    version,
    after_help = SHORT_EXAMPLES,
    after_long_help = LONG_EXAMPLES
)]
struct Cli {
    // ── Target & Scope ────────────────────────────────────────────────────────
    /// Directory of the Cargo package or workspace to analyse.
    #[arg(default_value = ".")]
    dir: PathBuf,

    /// Directory of the Cargo package or workspace to analyse.
    #[arg(
        short = 'd',
        long = "dir",
        value_name = "DIR",
        conflicts_with = "dir",
        help_heading = HEADING_TARGET
    )]
    directory: Option<PathBuf>,

    /// Workspace member to analyse (repeatable or comma-separated).
    #[arg(
        short,
        long,
        value_name = "PACKAGE",
        value_delimiter = ',',
        conflicts_with = "workspace",
        help_heading = HEADING_TARGET
    )]
    package: Vec<String>,

    /// Analyse all workspace members.
    #[arg(long, help_heading = HEADING_TARGET)]
    workspace: bool,

    /// Analyse only code changed since the merge base of REV and HEAD, plus untracked files.
    #[arg(long, value_name = "REV", help_heading = HEADING_TARGET)]
    since: Option<String>,

    /// Skip weakened-test checks in unchanged lines of files whose unit tests changed (`--since`).
    #[arg(long, conflicts_with = "weakened_tests", help_heading = HEADING_TARGET)]
    no_weakened_tests: bool,

    /// Strategy for unchanged-line weakened-test checks under `--since` (default: auto).
    ///
    /// When capped (by default on oversized diffs at 200, or by explicit `--max-weakened-mutants`),
    /// `auto` prioritizes predicted gaps and sites reached by changed test functions while keeping
    /// other unchanged-line sites eligible up to the cap.
    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        conflicts_with = "no_weakened_tests",
        help_heading = HEADING_TARGET
    )]
    weakened_tests: Option<targeted_mutation::weakened_scope::WeakenedTestsMode>,

    /// Maximum number of unchanged-line weakened-test mutants to evaluate under `--since`.
    #[arg(
        long,
        value_name = "N",
        value_parser = parse_positive_usize,
        help_heading = HEADING_TARGET
    )]
    max_weakened_mutants: Option<usize>,

    /// Analyse only these lines: FILE:FROM-TO, FILE:LINE, or FILE (repeatable).
    ///
    /// Paths may be relative to the analysed package or the workspace root.
    #[arg(long, value_name = "FILE:FROM-TO", help_heading = HEADING_TARGET)]
    lines: Vec<String>,

    /// Only mutants of this rule, such as `comparison-boundary` (repeatable; see --list-rules).
    #[arg(
        long = "rule",
        value_name = "RULE",
        value_parser = parse_rule,
        help_heading = HEADING_TARGET
    )]
    rules: Vec<String>,

    /// Leave out the mutants of this rule, after --rule has selected (repeatable).
    #[arg(
        long = "exclude-rule",
        value_name = "RULE",
        value_parser = parse_rule,
        help_heading = HEADING_TARGET
    )]
    exclude_rules: Vec<String>,

    /// Print the name of every mutation rule and what it changes, then exit.
    #[arg(long, help_heading = HEADING_TARGET)]
    list_rules: bool,

    /// Exclude matching package-relative files from mutation (glob: *, ?, **; repeatable).
    #[arg(long, value_name = "PATTERN", help_heading = HEADING_TARGET)]
    exclude_file: Vec<String>,

    /// Configuration file to load instead of auto-discovering `tmt.toml`.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "no_config",
        help_heading = HEADING_TARGET
    )]
    config: Option<PathBuf>,

    /// Disable automatic discovery of `tmt.toml`, `.config/tmt.toml`, and `.cargo/tmt.toml`.
    #[arg(long, help_heading = HEADING_TARGET)]
    no_config: bool,

    // ── Mutation Mode ─────────────────────────────────────────────────────────
    /// Also build source-only mutants and verify distinguishing witnesses (slower).
    ///
    /// Runs mutants that cannot be expressed as runtime probes (such as `const fn`,
    /// `impl Iterator` bodies, and shared-target modules) and synthesizes concrete
    /// distinguishing inputs or assertions for supported survivors.
    #[arg(long, help_heading = HEADING_MUTATION)]
    rebuild: bool,

    /// Build every supported mutant directly from source instead of using probes.
    ///
    /// Useful when tests spawn children that clear environment variables. Slower than
    /// probes and omits trace-based input or assertion suggestions.
    #[arg(
        long,
        conflicts_with_all = ["rebuild", "audit", "no_verify"],
        help_heading = HEADING_MUTATION
    )]
    source_only: bool,

    /// Preview source mutation candidates without building or running tests.
    #[arg(
        long,
        conflicts_with_all = ["sarif", "baseline", "write_baseline"],
        help_heading = HEADING_MUTATION
    )]
    list: bool,

    /// Also replace `Result` returns with `Err(EXPR)` (repeatable).
    ///
    /// EXPR is Rust code evaluated in the function's scope (e.g. `"mutated".into()`).
    #[arg(
        long = "error",
        value_name = "EXPR",
        allow_hyphen_values = true,
        help_heading = HEADING_MUTATION
    )]
    error_values: Vec<String>,

    /// Replace only the operator token without parenthesizing operands (`--source-only`).
    #[arg(long, help_heading = HEADING_MUTATION)]
    literal_operators: bool,

    /// Select zero-based source-only shard K/N (`--source-only`).
    #[arg(long, value_name = "K/N", help_heading = HEADING_MUTATION)]
    shard: Option<report::Shard>,

    /// Method for distributing candidates across shards (default: slice).
    #[arg(
        long,
        requires = "shard",
        value_enum,
        value_name = "METHOD",
        help_heading = HEADING_MUTATION
    )]
    sharding: Option<Sharding>,

    /// Trust the trace without re-running tests against predicted survivors.
    #[arg(long, help_heading = HEADING_MUTATION)]
    no_verify: bool,

    /// Skip effect tracing on surviving mutants.
    #[arg(long, help_heading = HEADING_MUTATION)]
    no_effects: bool,

    /// Stop starting effect traces after this many seconds (0 skips all, default unlimited).
    #[arg(long, value_name = "SECONDS", help_heading = HEADING_MUTATION)]
    effects_budget: Option<u64>,

    /// Audit up to N survivors and probe mutants against full test runs.
    ///
    /// Re-runs up to N surviving mutants against every test binary, compares up to N
    /// probe mutants against fresh source builds, and records tests a second time to
    /// detect nondeterminism. Discrepancies exit with code 3.
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "no_verify",
        help_heading = HEADING_MUTATION
    )]
    audit: Option<usize>,

    // ── Test Execution & Selection ────────────────────────────────────────────
    /// Also run tests from this workspace package (repeatable).
    #[arg(long, value_name = "PACKAGE", help_heading = HEADING_TESTS)]
    also_test: Vec<String>,

    /// Also run tests of workspace packages depending on this package.
    #[arg(long, help_heading = HEADING_TESTS)]
    dependents: bool,

    /// Run tests from all workspace members against every mutation.
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        help_heading = HEADING_TESTS
    )]
    test_workspace: Option<bool>,

    /// Also run doc tests (recompiled per reached mutant; slower).
    #[arg(long, help_heading = HEADING_TESTS)]
    doc: bool,

    /// Test runner (`nextest` requires `--source-only`).
    #[arg(
        long,
        value_enum,
        value_name = "TOOL",
        help_heading = HEADING_TESTS
    )]
    test_tool: Option<TestTool>,

    /// Nextest profile for `--test-tool nextest`.
    #[arg(long, value_name = "PROFILE", help_heading = HEADING_TESTS)]
    nextest_profile: Option<String>,

    /// Run each selected libtest test in its own process.
    #[arg(long, help_heading = HEADING_TESTS)]
    isolate_tests: bool,

    /// Test only the package's library target.
    #[arg(long, help_heading = HEADING_TESTS)]
    lib: bool,

    /// Test all binary targets.
    #[arg(long, help_heading = HEADING_TESTS)]
    bins: bool,

    /// Test only the specified integration test target (repeatable).
    #[arg(long = "test", value_name = "NAME", help_heading = HEADING_TESTS)]
    integration_test: Vec<String>,

    /// Cargo test targets to run and build when possible (repeatable).
    #[arg(long, value_name = "TARGET", help_heading = HEADING_TESTS)]
    test_target: Vec<String>,

    /// Include libtest tests whose name contains PATTERN (repeatable).
    #[arg(long, value_name = "PATTERN", help_heading = HEADING_TESTS)]
    test_filter: Vec<String>,

    /// Include exact libtest test names (repeatable).
    #[arg(long, value_name = "NAME", help_heading = HEADING_TESTS)]
    include_test: Vec<String>,

    /// Exclude exact libtest test names (repeatable).
    #[arg(long, value_name = "NAME", help_heading = HEADING_TESTS)]
    exclude_test: Vec<String>,

    /// Also run tests marked `#[ignore]`.
    #[arg(long, help_heading = HEADING_TESTS)]
    include_ignored: bool,

    /// Workspace-relative wrapper invoked with each test binary.
    #[arg(long, value_name = "PATH", help_heading = HEADING_TESTS)]
    test_wrapper: Option<PathBuf>,

    /// Grace period for `--test-wrapper` on Unix timeout (default: 2; 0 kills immediately).
    #[arg(long, value_name = "SECONDS", help_heading = HEADING_TESTS)]
    wrapper_grace: Option<u64>,

    // ── Output & Baselines ────────────────────────────────────────────────────
    /// Output format (default: text).
    #[arg(
        long,
        value_enum,
        value_name = "FORMAT",
        help_heading = HEADING_OUTPUT
    )]
    format: Option<OutputFormat>,

    /// Also list mutation sites that no test executed.
    #[arg(long, help_heading = HEADING_OUTPUT)]
    show_unreached: bool,

    /// Suppress progress output on stderr.
    #[arg(short, long, help_heading = HEADING_OUTPUT)]
    quiet: bool,

    /// Suppress findings already recorded in this baseline file.
    #[arg(long, value_name = "FILE", help_heading = HEADING_OUTPUT)]
    baseline: Option<PathBuf>,

    /// Save this run's findings to a baseline file for future `--baseline` runs.
    #[arg(long, value_name = "FILE", help_heading = HEADING_OUTPUT)]
    write_baseline: Option<PathBuf>,

    /// Write Rust `#[test] #[ignore]` stubs for findings to a new file (refuses to overwrite).
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "list",
        help_heading = HEADING_OUTPUT
    )]
    emit_todos: Option<PathBuf>,

    /// Also write the machine-readable JSON report to FILE regardless of stdout `--format`.
    #[arg(long, value_name = "FILE", help_heading = HEADING_OUTPUT)]
    json_out: Option<PathBuf>,

    /// Exit with 2 while a gap is open (the default).
    ///
    /// The last of `--fail-on-gaps` and `--no-fail-on-gaps` counts, and either one
    /// overrides `fail_on_gaps` of the config file.
    #[arg(
        long,
        overrides_with_all = ["fail_on_gaps", "no_fail_on_gaps"],
        help_heading = HEADING_OUTPUT
    )]
    fail_on_gaps: bool,

    /// Report gaps without failing the run: exit with 0 in place of 2.
    ///
    /// Errors (1) and an incomplete evaluation (3) still fail it.
    #[arg(
        long,
        overrides_with_all = ["fail_on_gaps", "no_fail_on_gaps"],
        help_heading = HEADING_OUTPUT
    )]
    no_fail_on_gaps: bool,

    /// Exclude single-edit, non-weakened `likely_equivalent` findings from the exit-code gate.
    ///
    /// Findings are still reported and tallied in the summary; weakened tests and bundled
    /// multi-edit findings are never ignored.
    #[arg(long, help_heading = HEADING_OUTPUT)]
    ignore_likely_equivalent: bool,

    /// Shorthand for `--format json`.
    #[arg(
        long,
        conflicts_with_all = ["format", "jsonl", "sarif", "markdown_summary"],
        help_heading = HEADING_OUTPUT
    )]
    json: bool,

    /// Shorthand for `--format jsonl`.
    #[arg(
        long,
        conflicts_with_all = ["format", "json", "sarif", "markdown_summary"],
        help_heading = HEADING_OUTPUT
    )]
    jsonl: bool,

    /// Shorthand for `--format sarif`.
    #[arg(
        long,
        conflicts_with_all = ["format", "json", "jsonl", "markdown_summary"],
        help_heading = HEADING_OUTPUT
    )]
    sarif: bool,

    /// Shorthand for `--format markdown-summary`.
    #[arg(
        long,
        conflicts_with_all = ["format", "json", "jsonl", "sarif"],
        help_heading = HEADING_OUTPUT
    )]
    markdown_summary: bool,

    // ── Performance & Cargo Build ─────────────────────────────────────────────
    /// Mutants to run in parallel (default: 1).
    ///
    /// Raise this only when tests can run concurrently with themselves (no fixed ports
    /// or shared files).
    #[arg(
        short,
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..),
        help_heading = HEADING_BUILD
    )]
    jobs: Option<u32>,

    /// Concurrent baseline test binaries or isolated tests (default: 1).
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..),
        help_heading = HEADING_BUILD
    )]
    baseline_jobs: Option<u32>,

    /// Time budget per baseline trace invocation, in seconds (default: 3600).
    #[arg(
        long,
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = HEADING_BUILD
    )]
    baseline_timeout: Option<u64>,

    /// Timeout per test runner invocation under a mutant, in seconds.
    #[arg(
        long,
        value_name = "SECONDS",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = HEADING_BUILD
    )]
    timeout: Option<u64>,

    /// Policy for rechecking parallel worker timeouts (default: serial).
    #[arg(
        long,
        value_enum,
        value_name = "POLICY",
        help_heading = HEADING_BUILD
    )]
    timeout_recheck: Option<TimeoutRecheck>,

    /// Save each completed mutant outcome, and continue from the saved ones.
    ///
    /// With FILE they are kept in that file (made if it does not exist, with its key beside
    /// it in FILE.key, or checkpoint.key for checkpoint.jsonl); without it, in `checkpoint.jsonl` of the work directory. Outcomes are
    /// reused only while the sources, the settings, the environment, the tools and the
    /// work directory are the same.
    #[arg(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        conflicts_with = "list",
        help_heading = HEADING_BUILD
    )]
    checkpoint: Option<Option<PathBuf>>,

    /// Override Cargo optimisation level for test builds (0 to 3).
    ///
    /// Applies to both probe and `--source-only` builds. Probes have near-zero overhead
    /// when optimised, which helps loop-heavy tests, at the cost of slower builds and
    /// tests differing from plain `cargo test`.
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u8).range(0..=3),
        help_heading = HEADING_BUILD
    )]
    opt_level: Option<u8>,

    /// Cargo features to enable, comma-separated (repeatable).
    #[arg(
        long,
        short = 'F',
        value_name = "FEATURES",
        value_delimiter = ',',
        help_heading = HEADING_BUILD
    )]
    features: Vec<String>,

    /// Build with all Cargo features enabled.
    #[arg(
        long,
        conflicts_with_all = ["features", "no_default_features"],
        help_heading = HEADING_BUILD
    )]
    all_features: bool,

    /// Build without default Cargo features.
    #[arg(long, help_heading = HEADING_BUILD)]
    no_default_features: bool,

    /// Pass `--locked` to Cargo so `Cargo.lock` stays unchanged.
    #[arg(long, help_heading = HEADING_BUILD)]
    locked: bool,

    // ── Work Directory & Fixtures ─────────────────────────────────────────────
    /// Directory for the isolated working copy and build (default: `<target-dir>/tmt`).
    #[arg(long, value_name = "DIR", help_heading = HEADING_WORK)]
    work_dir: Option<PathBuf>,

    /// Also copy gitignored files into the working copy.
    ///
    /// Needed when the build reads generated, untracked files. Git metadata,
    /// `node_modules`, and build caches remain excluded by default.
    #[arg(long, help_heading = HEADING_WORK)]
    all_files: bool,

    /// Create an independent Git index in the working copy for commands like `git ls-files`.
    #[arg(long, help_heading = HEADING_WORK)]
    git_index: bool,

    /// Copy a workspace-relative path even if gitignored (repeatable).
    #[arg(long, value_name = "PATH", help_heading = HEADING_WORK)]
    copy_fixture: Vec<PathBuf>,

    /// Exclude a workspace-relative path from `--copy-fixture` (repeatable).
    #[arg(long, value_name = "PATH", help_heading = HEADING_WORK)]
    copy_fixture_exclude: Vec<PathBuf>,

    /// Stage workspace path FROM at TO relative to isolated Cargo output (repeatable).
    #[arg(long, value_name = "FROM=TO", help_heading = HEADING_WORK)]
    copy_output_fixture: Vec<targeted_mutation::output_fixture::Fixture>,

    /// Stage an external parent-relative path into the isolated work copy (repeatable).
    ///
    /// Accepts either `PATH` (e.g. `../../proto`) or `SRC=REL` (e.g. `/abs/proto=../../proto`),
    /// where `REL` ascends above the workspace via `..`.
    #[arg(long, value_name = "SRC[=REL]", help_heading = HEADING_WORK)]
    stage_external: Vec<driver::StageExternal>,
}

impl From<OutputFormat> for config::OutputFormat {
    fn from(value: OutputFormat) -> Self {
        match value {
            OutputFormat::Text => Self::Text,
            OutputFormat::Json => Self::Json,
            OutputFormat::Jsonl => Self::Jsonl,
            OutputFormat::Sarif => Self::Sarif,
            OutputFormat::Markdown => Self::Markdown,
            OutputFormat::MarkdownSummary => Self::MarkdownSummary,
        }
    }
}

impl From<config::OutputFormat> for OutputFormat {
    fn from(value: config::OutputFormat) -> Self {
        match value {
            config::OutputFormat::Text => Self::Text,
            config::OutputFormat::Json => Self::Json,
            config::OutputFormat::Jsonl => Self::Jsonl,
            config::OutputFormat::Sarif => Self::Sarif,
            config::OutputFormat::Markdown => Self::Markdown,
            config::OutputFormat::MarkdownSummary => Self::MarkdownSummary,
        }
    }
}

impl From<TimeoutRecheck> for config::TimeoutRecheck {
    fn from(value: TimeoutRecheck) -> Self {
        match value {
            TimeoutRecheck::Serial => Self::Serial,
            TimeoutRecheck::None => Self::None,
        }
    }
}

impl From<TestTool> for config::TestTool {
    fn from(value: TestTool) -> Self {
        match value {
            TestTool::Cargo => Self::Cargo,
            TestTool::Nextest => Self::Nextest,
        }
    }
}

impl Cli {
    fn explicit_output_format(&self) -> Option<OutputFormat> {
        if let Some(format) = self.format {
            Some(format)
        } else if self.json {
            Some(OutputFormat::Json)
        } else if self.jsonl {
            Some(OutputFormat::Jsonl)
        } else if self.sarif {
            Some(OutputFormat::Sarif)
        } else if self.markdown_summary {
            Some(OutputFormat::MarkdownSummary)
        } else {
            None
        }
    }

    fn output_format(&self) -> OutputFormat {
        self.explicit_output_format().unwrap_or_default()
    }

    fn target_dir(&self) -> PathBuf {
        self.directory.clone().unwrap_or_else(|| self.dir.clone())
    }

    /// The FILE of `--checkpoint FILE`.
    fn checkpoint_file(&self) -> Option<&std::path::Path> {
        self.checkpoint.as_ref()?.as_deref()
    }

    fn to_settings(&self) -> config::Settings {
        let non_empty_vec = |v: &[String]| (!v.is_empty()).then(|| v.to_vec());
        let non_empty_paths = |v: &[PathBuf]| (!v.is_empty()).then(|| v.to_vec());
        config::Settings {
            exclude_file: non_empty_vec(&self.exclude_file),
            rebuild: self.rebuild.then_some(true),
            source_only: self.source_only.then_some(true),
            error: non_empty_vec(&self.error_values),
            literal_operators: self.literal_operators.then_some(true),
            verify: self.no_verify.then_some(false),
            effects: self.no_effects.then_some(false),
            effects_budget: self.effects_budget,
            weakened_tests: if self.no_weakened_tests {
                Some(targeted_mutation::weakened_scope::WeakenedTestsMode::Off)
            } else {
                self.weakened_tests
            },
            max_weakened_mutants: self.max_weakened_mutants,
            audit: self.audit,
            rule: non_empty_vec(&self.rules),
            exclude_rule: non_empty_vec(&self.exclude_rules),
            also_test: non_empty_vec(&self.also_test),
            dependents: self.dependents.then_some(true),
            test_workspace: self.test_workspace,
            doc: self.doc.then_some(true),
            test_tool: self.test_tool.map(Into::into),
            nextest_profile: self.nextest_profile.clone(),
            isolate_tests: self.isolate_tests.then_some(true),
            lib: self.lib.then_some(true),
            bins: self.bins.then_some(true),
            test: non_empty_vec(&self.integration_test),
            test_target: non_empty_vec(&self.test_target),
            test_filter: non_empty_vec(&self.test_filter),
            include_test: non_empty_vec(&self.include_test),
            exclude_test: non_empty_vec(&self.exclude_test),
            include_ignored: self.include_ignored.then_some(true),
            test_wrapper: self.test_wrapper.clone(),
            wrapper_grace: self.wrapper_grace,
            format: self.explicit_output_format().map(Into::into),
            show_unreached: self.show_unreached.then_some(true),
            quiet: self.quiet.then_some(true),
            baseline: self.baseline.clone(),
            ignore_likely_equivalent: self.ignore_likely_equivalent.then_some(true),
            // Each clears the other: the last one given is set.
            fail_on_gaps: match (self.fail_on_gaps, self.no_fail_on_gaps) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            },
            jobs: self.jobs,
            baseline_jobs: self.baseline_jobs,
            baseline_timeout: self.baseline_timeout,
            timeout: self.timeout,
            timeout_recheck: self.timeout_recheck.map(Into::into),
            checkpoint: self.checkpoint.is_some().then_some(true),
            opt_level: self.opt_level,
            features: non_empty_vec(&self.features),
            all_features: self.all_features.then_some(true),
            no_default_features: self.no_default_features.then_some(true),
            locked: self.locked.then_some(true),
            work_dir: self.work_dir.clone(),
            all_files: self.all_files.then_some(true),
            git_index: self.git_index.then_some(true),
            copy_fixture: non_empty_paths(&self.copy_fixture),
            copy_fixture_exclude: non_empty_paths(&self.copy_fixture_exclude),
            copy_output_fixture: (!self.copy_output_fixture.is_empty()).then(|| {
                self.copy_output_fixture
                    .iter()
                    .map(|f| format!("{}={}", f.from.display(), f.to.display()))
                    .collect()
            }),
            stage_external: (!self.stage_external.is_empty()).then(|| {
                self.stage_external
                    .iter()
                    .map(|s| format!("{}={}", s.from.display(), s.rel.display()))
                    .collect()
            }),
        }
    }

    fn validate(&self) -> Result<(), clap::Error> {
        use clap::{CommandFactory, error::ErrorKind};

        if matches!(self.test_tool, Some(TestTool::Cargo)) && self.nextest_profile.is_some() {
            return Err(Cli::command().error(
                ErrorKind::MissingRequiredArgument,
                "--nextest-profile requires --test-tool nextest",
            ));
        }
        if self.list && self.output_format() == OutputFormat::Sarif {
            return Err(Cli::command().error(
                ErrorKind::ArgumentConflict,
                "the argument '--list' cannot be used with '--format sarif'",
            ));
        }
        Ok(())
    }
}

/// The rules that a run is about, which have to be ones that its kind of run has mutants of.
fn selected_rules(cli: &Cli, effective: &config::Settings) -> Result<rules::RuleFilter> {
    let source_only = effective.source_only.unwrap_or(false);
    let selected = effective.rule_filter()?;
    if selected.names(rules::PR_REVERT) {
        let builds = effective.rebuild.unwrap_or(false) || source_only;
        if cli.since.is_none() || !builds {
            bail!(
                "the rule `{}` needs --since with --rebuild or --source-only: no other run puts changes back",
                rules::PR_REVERT
            );
        }
        if cli.shard.is_some() || cli.list {
            bail!(
                "the rule `{}` cannot be combined with --shard or --list: changes are put back only in a run of the whole",
                rules::PR_REVERT
            );
        }
    }
    if source_only && let Some(rule) = selected.first_that_needs_probes() {
        bail!(
            "the rule `{rule}` cannot be combined with --source-only: only probes make its mutants"
        );
    }
    Ok(selected)
}

/// The options of a run with the settings `effective`. `is_final` is false for the settings
/// that the members of a workspace share, over which each one's own are laid: what depends
/// on several of them together is then checked once that is done, for every member before
/// any is started.
fn build_driver_options(
    cli: &Cli,
    effective: &config::Settings,
    is_final: bool,
) -> Result<driver::Options> {
    let source_only = effective.source_only.unwrap_or(false);
    if is_final && cli.shard.is_some() && !source_only {
        bail!("--shard requires --source-only (or `source_only = true` in config)");
    }
    let output_format: OutputFormat = effective.format.unwrap_or_default().into();
    if cli.list && output_format == OutputFormat::Sarif {
        // Explicit CLI `--list --format sarif` is already rejected in `Cli::validate()`.
        // When `format = "sarif"` comes from `tmt.toml`, fall back to text with a warning
        // so `--list` works without needing `--no-config`.
        if cli.output_format() == OutputFormat::Sarif {
            bail!("the argument '--list' cannot be used with '--format sarif'");
        }
    }
    let selected_rules = if is_final {
        selected_rules(cli, effective)?
    } else {
        rules::RuleFilter::default()
    };
    let nextest = matches!(effective.test_tool, Some(config::TestTool::Nextest));
    let output_fixtures = if !cli.copy_output_fixture.is_empty() {
        cli.copy_output_fixture.clone()
    } else {
        effective.parsed_output_fixtures()?
    };
    let stage_external = if !cli.stage_external.is_empty() {
        cli.stage_external.clone()
    } else {
        effective.parsed_stage_external()?
    };
    Ok(driver::Options {
        dir: cli.target_dir(),
        package: cli.package.first().cloned(),
        list: cli.list,
        test_workspace: effective.test_workspace.unwrap_or(false),
        verify: effective.verify.unwrap_or(true),
        work_dir: effective.work_dir.clone(),
        progress: !effective.quiet.unwrap_or(false),
        since: cli.since.clone(),
        weakened_tests: effective.weakened_tests.unwrap_or_default(),
        max_weakened_mutants: effective.max_weakened_mutants,
        lines: cli.lines.clone(),
        exclude_files: effective.exclude_file.clone().unwrap_or_default(),
        baseline: if cli.list {
            None
        } else {
            effective.baseline.clone()
        },
        write_baseline: cli.write_baseline.clone(),
        also_test: effective.also_test.clone().unwrap_or_default(),
        dependents: effective.dependents.unwrap_or(false),
        effects: effective.effects.unwrap_or(true),
        effects_budget: effective.effects_budget,
        speed_hint: output_format == OutputFormat::Text,
        rebuild: effective.rebuild.unwrap_or(false),
        error_values: effective.error.clone().unwrap_or_default(),
        source_only,
        literal_operators: effective.literal_operators.unwrap_or(false),
        shard: cli.shard.map(|mut shard| {
            shard.round_robin = matches!(cli.sharding, Some(Sharding::RoundRobin));
            shard
        }),
        nextest: nextest.then_some(report::Nextest {
            profile: effective.nextest_profile.clone(),
        }),
        test_selection: driver::TestSelection {
            isolate: effective.isolate_tests.unwrap_or(false),
            lib: effective.lib.unwrap_or(false),
            bins: effective.bins.unwrap_or(false),
            integration_tests: effective.test.clone().unwrap_or_default(),
            targets: effective.test_target.clone().unwrap_or_default(),
            include: effective.include_test.clone().unwrap_or_default(),
            filter: effective.test_filter.clone().unwrap_or_default(),
            exclude: effective.exclude_test.clone().unwrap_or_default(),
            include_ignored: effective.include_ignored.unwrap_or(false),
            wrapper: effective.test_wrapper.clone(),
        },
        opt_level: effective.opt_level,
        timeout_seconds: effective.timeout,
        baseline_timeout_seconds: effective.baseline_timeout,
        baseline_jobs: effective.baseline_jobs.unwrap_or(1) as usize,
        serial_timeout_rechecks: !matches!(
            effective.timeout_recheck,
            Some(config::TimeoutRecheck::None)
        ),
        wrapper_grace: std::time::Duration::from_secs(effective.wrapper_grace.unwrap_or(2)),
        audit: effective.audit,
        cargo: driver::CargoConfig {
            features: effective.features.clone().unwrap_or_default(),
            all_features: effective.all_features.unwrap_or(false),
            no_default_features: effective.no_default_features.unwrap_or(false),
            locked: effective.locked.unwrap_or(false),
        },
        jobs: effective.jobs.unwrap_or(1) as usize,
        all_files: effective.all_files.unwrap_or(false),
        git_index: effective.git_index.unwrap_or(false),
        copy_fixtures: effective.copy_fixture.clone().unwrap_or_default(),
        copy_fixture_excludes: effective.copy_fixture_exclude.clone().unwrap_or_default(),
        output_fixtures,
        stage_external,
        checkpoint: if cli.list {
            false
        } else {
            effective.checkpoint.unwrap_or(false)
        },
        rules: selected_rules,
        checkpoint_file: match cli.checkpoint_file() {
            Some(file) => Some(std::path::absolute(file)?),
            None => None,
        },
        doc: effective.doc.unwrap_or(false),
    })
}

fn resolve_settings(
    loaded: Option<&config::LoadedConfig>,
    package: Option<&str>,
    cli_settings: &config::Settings,
) -> Result<config::Settings> {
    match loaded {
        Some(cfg) => cfg.resolve(package, cli_settings),
        None => config::resolve_without_config(cli_settings),
    }
}

fn resolve_workspace_base_settings(
    loaded: Option<&config::LoadedConfig>,
    cli_settings: &config::Settings,
) -> Result<config::Settings> {
    match loaded {
        Some(cfg) => cfg.resolve_workspace_base(cli_settings),
        None => config::resolve_workspace_base_without_config(cli_settings),
    }
}

/// Parses and validates CLI arguments.
///
/// Help and version requests print to stdout and return `Err(ExitCode::SUCCESS)`.
/// All argument parse and validation errors print to stderr and return
/// `Err(ExitCode::FAILURE)` (exit code 1) so they are never confused with exit code 2
/// (test gaps found).
fn parse_positive_usize(s: &str) -> std::result::Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("invalid integer `{s}` (expected >= 1)"))?;
    if n == 0 {
        return Err("must be at least 1".to_string());
    }
    Ok(n)
}

/// A name of `--rule` or `--exclude-rule`, without the `/v1` of older names.
fn parse_rule(name: &str) -> std::result::Result<String, String> {
    rules::canonical(name)
        .map(str::to_owned)
        .map_err(|err| err.to_string())
}

fn parse_cli(given: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Cli, ExitCode> {
    let cli = match Cli::try_parse_from(arguments(given)) {
        Ok(cli) => cli,
        Err(err) => {
            if err.use_stderr() {
                eprint!("{}", report::sanitize_terminal(&err.render().to_string()));
                return Err(ExitCode::FAILURE);
            }
            let _ = err.print();
            return Err(ExitCode::SUCCESS);
        }
    };
    if let Err(err) = cli.validate() {
        eprint!("{}", report::sanitize_terminal(&err.render().to_string()));
        return Err(ExitCode::FAILURE);
    }
    Ok(cli)
}

/// Exit codes: 0 no gaps, 1 analysis/CLI error, 2 gaps found, 3 incomplete evaluation,
/// 129 SIGHUP, 130 SIGINT, 131 SIGQUIT, 143 SIGTERM. An interruption comes before
/// everything else, a failure to write the report included.
fn exit_interrupted(checkpoint: bool) -> ExitCode {
    eprintln!(
        "tmt: interrupted ({})",
        targeted_mutation::interrupt::signal_name()
    );
    if checkpoint {
        eprintln!("tmt: rerun with the same --checkpoint and work dir to reuse completed outcomes");
    }
    ExitCode::from(targeted_mutation::interrupt::exit_code())
}

/// What became of a run once its report has been written, or could not be: the facts
/// every output path (single package, workspace, JSONL) hands to [`finish_run`], so
/// that the exit code, the resume hint and `--emit-todos` do not depend on the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ending {
    /// A signal stopped the run.
    interrupted: bool,
    /// The run, or a member of it, failed.
    failed: bool,
    /// The report could not be written to stdout or to `--json-out`.
    write_failed: bool,
    /// The exit code the reports give when none of the above applies.
    code: u8,
    /// A checkpoint was in use: the base settings', or any member's.
    checkpoint: bool,
}

/// What becomes of `--emit-todos`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Todos {
    NotRequested,
    Write,
    /// Not written, and said so: a stub file of part of the findings would also make
    /// the same command refuse to start next time (the file is never overwritten).
    SkipInterrupted,
    SkipFailed,
}

/// How the process ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// The code of the signal (129, 130, 131 or 143), with the resume hint if a
    /// checkpoint was in use.
    Interrupted {
        resume_hint: bool,
    },
    Code(u8),
}

/// The order of the README: interrupted > 1 (error, a report that could not be
/// written included) > the code of the reports.
fn decide(ending: Ending, emit_todos: bool) -> (Exit, Todos) {
    let broken = ending.failed || ending.write_failed;
    let exit = if ending.interrupted {
        Exit::Interrupted {
            resume_hint: ending.checkpoint,
        }
    } else if broken {
        Exit::Code(1)
    } else {
        Exit::Code(ending.code)
    };
    let todos = if !emit_todos {
        Todos::NotRequested
    } else if ending.interrupted {
        Todos::SkipInterrupted
    } else if broken {
        Todos::SkipFailed
    } else {
        Todos::Write
    };
    (exit, todos)
}

/// Ends the run: writes `--emit-todos` if it is to be written, says why if it is not,
/// and gives the exit code.
fn finish_run(
    ending: Ending,
    emit_todos: Option<&std::path::Path>,
    reports: &[report::Report],
) -> ExitCode {
    // A signal that came while the report was being written still decides the end.
    let ending = Ending {
        interrupted: ending.interrupted || targeted_mutation::interrupt::is_interrupted(),
        ..ending
    };
    let (exit, todos) = decide(ending, emit_todos.is_some());
    let skipped = |why: &str| {
        if let Some(path) = emit_todos {
            eprintln!(
                "tmt: {why}; skipped writing {}",
                report::sanitize_inline(&path.display().to_string())
            );
        }
    };
    match todos {
        Todos::NotRequested => {}
        Todos::SkipInterrupted => skipped("the run was interrupted"),
        Todos::SkipFailed => skipped("the run failed"),
        Todos::Write => {
            if let Err(err) = emit_todos_if_requested(emit_todos, reports) {
                eprintln!(
                    "tmt: error: {}",
                    report::sanitize_terminal(&format!("{err:#}"))
                );
                return ExitCode::FAILURE;
            }
        }
    }
    match exit {
        Exit::Interrupted { resume_hint } => exit_interrupted(resume_hint),
        Exit::Code(code) => ExitCode::from(code),
    }
}

fn emit_todos_if_requested(
    path: Option<&std::path::Path>,
    reports: &[report::Report],
) -> Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let written = explain::write_todo_stubs(path, reports)?;
    if written == 0 {
        eprintln!(
            "tmt: no findings; skipped writing {}",
            report::sanitize_inline(&path.display().to_string())
        );
    } else {
        eprintln!(
            "tmt: wrote {written} test stub(s) to {}",
            report::sanitize_inline(&path.display().to_string())
        );
    }
    Ok(())
}

fn is_explain_subcommand(raw_args: &[std::ffi::OsString]) -> bool {
    if !raw_args.get(1).is_some_and(|first| first == "explain") {
        return false;
    }
    if !std::path::Path::new("explain").is_dir() {
        return true;
    }
    // When a directory named `explain/` exists in cwd, preserve legacy `cargo tmt explain [ANALYSIS_FLAGS]`
    // while still routing explicit `explain` subcommand invocations (positional ID, `--from`, `--format`, `-h`).
    let Some(next) = raw_args.get(2).and_then(|s| s.to_str()) else {
        return false;
    };
    !next.starts_with('-')
        || matches!(
            next,
            "--from" | "--format" | "-h" | "--help" | "-V" | "--version"
        )
        || next.starts_with("--from=")
        || next.starts_with("--format=")
}

fn main() -> ExitCode {
    let raw_args = arguments(std::env::args_os());
    if is_explain_subcommand(&raw_args) {
        let mut explain_args = raw_args;
        explain_args.remove(1);
        return run_explain(explain_args);
    }
    targeted_mutation::interrupt::install();
    let cli = match parse_cli(std::env::args_os()) {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    // Asked of the tool and not of a project: whatever its config file is.
    if cli.list_rules {
        use std::io::Write as _;
        let mut stdout = std::io::stdout().lock();
        let written = stdout
            .write_all(rules::list().as_bytes())
            .and_then(|()| stdout.flush());
        return match written {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("tmt: error: failed to write the rules: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(file) = cli.checkpoint_file()
        && let Err(err) = driver::check_checkpoint_file(file)
    {
        eprintln!(
            "tmt: error: {}",
            report::sanitize_terminal(&format!("{err:#}"))
        );
        return ExitCode::FAILURE;
    }
    if let Err(err) = check_destinations(
        cli.emit_todos.as_deref(),
        cli.json_out.as_deref(),
        std::path::Path::new(""),
    ) {
        eprintln!(
            "tmt: error: {}",
            report::sanitize_terminal(&format!("{err:#}"))
        );
        return ExitCode::FAILURE;
    }
    let target_dir = cli.target_dir();
    let loaded = match config::load_for_dir(&target_dir, cli.config.as_deref(), cli.no_config) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return ExitCode::FAILURE;
        }
    };
    // A `[package.<name>]` section that names no package would be a run with defaults.
    let workspace = match loaded.as_ref().filter(|cfg| !cfg.file.package.is_empty()) {
        Some(_) => match config::workspace_packages(&target_dir) {
            Ok(workspace) => workspace,
            Err(_) => {
                return finish_run(
                    Ending {
                        interrupted: true,
                        failed: false,
                        write_failed: false,
                        code: 1,
                        checkpoint: false,
                    },
                    cli.emit_todos.as_deref(),
                    &[],
                );
            }
        },
        None => None,
    };
    let member_names = workspace.as_ref().map(|workspace| workspace.names.clone());
    if let Some(cfg) = loaded.as_ref()
        && let Some(workspace) = workspace
    {
        match cfg.check_package_sections(&workspace) {
            Ok(warnings) => {
                for warning in warnings {
                    eprintln!("tmt: warning: {}", report::sanitize_terminal(&warning));
                }
            }
            Err(err) => {
                eprintln!(
                    "tmt: error: {}",
                    report::sanitize_terminal(&format!("{err:#}"))
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let cli_settings = cli.to_settings();
    let is_workspace = cli.workspace || cli.package.len() > 1;
    let mut single_package = if is_workspace {
        None
    } else {
        cli.package
            .first()
            .cloned()
            .or_else(|| config::detect_package_name(&target_dir))
    };
    // For a single-member virtual workspace using glob `members` (e.g. `crates/*`),
    // ask Cargo which package is selected when the config has per-package overrides.
    if !is_workspace
        && single_package.is_none()
        && loaded
            .as_ref()
            .is_some_and(|cfg| !cfg.file.package.is_empty())
        && let Ok(base_eff) = resolve_workspace_base_settings(loaded.as_ref(), &cli_settings)
    {
        let base_cargo = driver::CargoConfig {
            features: base_eff.features.unwrap_or_default(),
            all_features: base_eff.all_features.unwrap_or(false),
            no_default_features: base_eff.no_default_features.unwrap_or(false),
            locked: base_eff.locked.unwrap_or(false),
        };
        single_package = driver::select_single_package_name(&target_dir, &base_cargo);
    }
    let effective = match if is_workspace {
        resolve_workspace_base_settings(loaded.as_ref(), &cli_settings)
    } else {
        let config_pkg = single_package
            .as_deref()
            .map(|spec| spec.split_once('@').map_or(spec, |(name, _)| name));
        resolve_settings(loaded.as_ref(), config_pkg, &cli_settings)
    } {
        Ok(effective) => effective,
        Err(err) => {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return ExitCode::FAILURE;
        }
    };
    if let Some(cfg) = loaded.as_ref()
        && !effective.quiet.unwrap_or(false)
    {
        eprintln!(
            "tmt: using config file {}",
            report::sanitize_inline(&cfg.path.display().to_string())
        );
    }
    let mut output_format: OutputFormat = effective.format.unwrap_or_default().into();
    if cli.list
        && output_format == OutputFormat::Sarif
        && cli.output_format() != OutputFormat::Sarif
    {
        eprintln!(
            "tmt: warning: ignoring config `format = \"sarif\"` for `--list` (using `text` instead)"
        );
        output_format = OutputFormat::Text;
    }
    let show_unreached = effective.show_unreached.unwrap_or(false);
    let default_gate = gate_policy(&effective);
    let options = match build_driver_options(&cli, &effective, !is_workspace) {
        Ok(options) => options,
        Err(err) => {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return ExitCode::FAILURE;
        }
    };
    // The members a workspace run analyses, where that is known without running it.
    let selected_members = if !is_workspace {
        None
    } else if cli.package.is_empty() {
        member_names
    } else {
        Some(
            cli.package
                .iter()
                .map(|spec| {
                    spec.split_once('@')
                        .map_or(spec.as_str(), |(name, _)| name)
                        .to_owned()
                })
                .collect(),
        )
    };
    if let Err(err) = check_run_files(
        &cli,
        &options,
        is_workspace,
        loaded.as_ref(),
        selected_members.as_deref(),
        &cli_settings,
    ) {
        eprintln!(
            "tmt: error: {}",
            report::sanitize_terminal(&format!("{err:#}"))
        );
        return ExitCode::FAILURE;
    }
    // In a workspace each member's own settings decide (see `per_package`, which the
    // driver calls for every member before it starts any).
    let checkpoint_used = std::cell::Cell::new(!is_workspace && options.checkpoint);
    let member_gates =
        std::cell::RefCell::new(std::collections::BTreeMap::<String, report::GatePolicy>::new());
    let per_package = |name: &str, _base: &driver::Options| -> Result<driver::Options> {
        let member_effective = resolve_settings(loaded.as_ref(), Some(name), &cli_settings)?;
        member_gates
            .borrow_mut()
            .insert(name.to_owned(), gate_policy(&member_effective));
        let member_options = build_driver_options(&cli, &member_effective, true)?;
        if member_options.checkpoint {
            checkpoint_used.set(true);
        }
        Ok(member_options)
    };
    if output_format == OutputFormat::Jsonl {
        return stream_reports(
            &options,
            &cli.package,
            is_workspace,
            cli.emit_todos.as_deref(),
            cli.json_out.as_deref(),
            default_gate,
            &member_gates,
            &checkpoint_used,
            per_package,
        );
    }
    if is_workspace {
        let members = match driver::run_packages_with(&options, &cli.package, per_package) {
            Ok(members) => members,
            Err(err)
                if targeted_mutation::interrupt::is_interrupted()
                    || targeted_mutation::interrupt::is_interrupted_err(&err) =>
            {
                let shown = show_workspace(
                    vec![],
                    false,
                    output_format,
                    show_unreached,
                    true,
                    cli.json_out.as_deref(),
                    default_gate,
                    &member_gates.borrow(),
                );
                return finish_run(
                    Ending {
                        interrupted: true,
                        failed: false,
                        write_failed: shown.write_failed,
                        code: shown.code,
                        checkpoint: checkpoint_used.get(),
                    },
                    cli.emit_todos.as_deref(),
                    &[],
                );
            }
            Err(err) => {
                eprintln!(
                    "tmt: error: {}",
                    report::sanitize_terminal(&format!("{err:#}"))
                );
                return finish_run(
                    Ending {
                        interrupted: false,
                        failed: true,
                        write_failed: false,
                        code: 1,
                        checkpoint: checkpoint_used.get(),
                    },
                    cli.emit_todos.as_deref(),
                    &[],
                );
            }
        };
        let interrupted = targeted_mutation::interrupt::is_interrupted()
            || members
                .iter()
                .any(|(_, res)| res.as_ref().is_ok_and(|r| r.interrupted));
        let shown = show_workspace(
            members,
            cli.package.is_empty(),
            output_format,
            show_unreached,
            interrupted,
            cli.json_out.as_deref(),
            default_gate,
            &member_gates.borrow(),
        );
        return finish_run(
            Ending {
                interrupted,
                failed: shown.failed,
                write_failed: shown.write_failed,
                code: shown.code,
                checkpoint: checkpoint_used.get(),
            },
            cli.emit_todos.as_deref(),
            &shown.reports,
        );
    }
    match driver::run(&options) {
        Ok(mut result) => {
            let (exit_code, gate_reason) = report_exit_with_reason(&result, default_gate);
            if result.mutants.is_none() {
                result.record_gate(default_gate, exit_code, gate_reason);
            }
            // The report on stdout comes first, so that a `--json-out` file that can no
            // longer be written does not cost the run its report as well. Each is
            // attempted whatever became of the other.
            let shown = show_report(&result, output_format, show_unreached);
            let json_written = cli
                .json_out
                .as_deref()
                .map_or(Ok(()), |path| write_json_out(path, &report_json(&result)));
            if let Err(err) = &shown {
                eprintln!(
                    "tmt: error: failed to write report: {}",
                    report::sanitize_terminal(&err.to_string())
                );
            }
            if let Err(err) = &json_written {
                eprintln!(
                    "tmt: error: {}",
                    report::sanitize_terminal(&format!("{err:#}"))
                );
            }
            finish_run(
                Ending {
                    interrupted: result.interrupted
                        || targeted_mutation::interrupt::is_interrupted(),
                    failed: false,
                    write_failed: shown.is_err() || json_written.is_err(),
                    code: exit_code,
                    checkpoint: checkpoint_used.get(),
                },
                cli.emit_todos.as_deref(),
                std::slice::from_ref(&result),
            )
        }
        Err(err)
            if targeted_mutation::interrupt::is_interrupted()
                || targeted_mutation::interrupt::is_interrupted_err(&err) =>
        {
            finish_run(
                Ending {
                    interrupted: true,
                    failed: false,
                    write_failed: false,
                    code: 1,
                    checkpoint: checkpoint_used.get(),
                },
                cli.emit_todos.as_deref(),
                &[],
            )
        }
        Err(err) => {
            if let Some(baseline_err) = err.downcast_ref::<driver::BaselineError>() {
                let value = serde_json::to_value(baseline_err.to_report())
                    .expect("baseline error report serialises");
                if let Some(json_path) = cli.json_out.as_deref()
                    && let Err(write_err) = write_json_out(json_path, &value)
                {
                    eprintln!(
                        "tmt: error: {}",
                        report::sanitize_terminal(&format!("{write_err:#}"))
                    );
                }
                if output_format == OutputFormat::Json {
                    use std::io::Write as _;
                    let mut stdout = std::io::stdout().lock();
                    if let Err(io_err) = writeln!(
                        stdout,
                        "{}",
                        serde_json::to_string_pretty(&value)
                            .expect("baseline error report serialises")
                    )
                    .and_then(|()| stdout.flush())
                    {
                        eprintln!(
                            "tmt: error: failed to write report: {}",
                            report::sanitize_terminal(&io_err.to_string())
                        );
                    }
                }
            }
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            finish_run(
                Ending {
                    interrupted: false,
                    failed: true,
                    write_failed: false,
                    code: 1,
                    checkpoint: checkpoint_used.get(),
                },
                cli.emit_todos.as_deref(),
                &[],
            )
        }
    }
}

fn incomplete_source_run(result: &report::Report) -> bool {
    // A build of a mutant, a change undone or a witness that ended without a verdict,
    // in every mode: the other mutants being run as probes does not make up for it.
    result.failed_builds > 0
        // Only unresolved kills remain after rechecks and source replacements.
        || result.external_sigkills > 0
        || result.timeout_rechecks.unconfirmed > 0
        || result.weakened_checks.as_ref().is_some_and(|wc| {
            wc.skipped_reason
                .is_some_and(report::WeakenedSkipReason::is_baseline_failure)
                || wc.pending_comparison > 0
                || (wc.not_evaluated > 0 && wc.skipped_reason.is_none())
        })
        || (result.analysis.source_only
            && (result.mutants_timed_out > 0 || not_evaluated_mutants(result) > 0))
}

/// The mutants that should have been evaluated and were not. Not those of code that the
/// build leaves out (a `cfg` that is off): no run of this build could judge them. Nor the
/// changes that `--since` could not evaluate: those are counted there too, and have a
/// reason of their own (`unevaluated_changes`). Where both are missing, the mutants decide
/// the reason.
fn not_evaluated_mutants(result: &report::Report) -> usize {
    result
        .mutants_not_evaluated
        .saturating_sub(result.mutants_not_compiled)
        .saturating_sub(result.unevaluated_changes().count())
}

/// Under `--since`, a changed file that no analysis accounts for: the run said nothing
/// about it, so it cannot pass, whatever became of the rest. (`--list` evaluates nothing
/// and names such files among its skipped entries without failing.)
fn has_unevaluated_changes(result: &report::Report) -> bool {
    result.mutants.is_none()
        && result
            .skipped
            .iter()
            .any(|entry| entry.reason == report::SkipReason::ChangeNotEvaluated)
}

/// What decides whether a complete run with gaps passes.
fn gate_policy(effective: &config::Settings) -> report::GatePolicy {
    let default = report::GatePolicy::default();
    report::GatePolicy {
        fail_on_gaps: effective.fail_on_gaps.unwrap_or(default.fail_on_gaps),
        ignore_likely_equivalent: effective
            .ignore_likely_equivalent
            .unwrap_or(default.ignore_likely_equivalent),
    }
}

/// The exit code of one report. Interrupted, then every `3`, then the gap gate, then
/// clean: the gate has no say in what the run could not find out, and a run without a
/// verdict on any mutant has shown nothing about the tests. (A gap is such a verdict, also
/// where no mutant was run for it.)
fn report_exit_with_reason(
    result: &report::Report,
    gate: report::GatePolicy,
) -> (u8, &'static str) {
    if result.interrupted {
        (targeted_mutation::interrupt::exit_code(), "interrupted")
    } else if incomplete_source_run(result) {
        (3, "incomplete_evaluation")
    } else if has_unevaluated_changes(result) {
        (3, "unevaluated_changes")
    } else if result.has_unsettled_results() {
        (3, "unstable_results")
    } else if result.findings.is_empty()
        && result.evaluation == Some(report::Evaluation::NoMutantsExecuted)
    {
        (3, "no_mutants_executed")
    } else if gate.fail_on_gaps && result.has_open_gaps(gate.ignore_likely_equivalent) {
        (2, "gaps_found")
    } else if result.has_open_gaps(gate.ignore_likely_equivalent) {
        (0, "gaps_not_gated")
    } else if !result.findings.is_empty() {
        (0, "only_ignored_likely_equivalent")
    } else {
        (0, "ok")
    }
}

fn report_exit(result: &report::Report, gate: report::GatePolicy) -> u8 {
    report_exit_with_reason(result, gate).0
}

/// Checks, before any work starts, that the files this run is to write at its end can
/// be written: a campaign that takes an hour should not end on "refusing to overwrite".
///
/// - `--emit-todos FILE` must not exist (it is never overwritten) and its directory
///   must exist and be writable.
/// - `--json-out FILE` must not be a symlink or a directory; an existing regular file
///   must be writable, and where there is nothing yet its directory must exist and be
///   writable.
///
/// Nothing is left behind: a directory is tried with a file that is removed again, and
/// an existing file is opened without being changed. The writes at the end keep their
/// own checks (`--emit-todos` creates its file exclusively), since the destination can
/// change while the campaign runs.
///
/// Relative paths are taken from `cwd`.
fn check_destinations(
    emit_todos: Option<&std::path::Path>,
    json_out: Option<&std::path::Path>,
    cwd: &std::path::Path,
) -> Result<()> {
    if let (Some(todos), Some(json)) = (emit_todos, json_out)
        && destination_identity(todos, cwd) == destination_identity(json, cwd)
    {
        bail!(
            "--emit-todos and --json-out name the same file {}",
            report::code_span(&todos.display().to_string())
        );
    }
    if let Some(path) = emit_todos {
        check_destination("--emit-todos", path, cwd, false)?;
    }
    if let Some(path) = json_out {
        check_destination("--json-out", path, cwd, true)?;
    }
    Ok(())
}

/// The files this run reads and writes at its end, as they are in effect (a baseline
/// from `tmt.toml` included, and in a workspace each member's), checked for two that
/// are one file: see [`check_overlapping_files`].
fn check_run_files(
    cli: &Cli,
    options: &driver::Options,
    is_workspace: bool,
    config: Option<&config::LoadedConfig>,
    selected_members: Option<&[String]>,
    cli_settings: &config::Settings,
) -> Result<()> {
    let mut files = vec![];
    let mut named = |role, label: String, path: Option<&std::path::Path>| {
        if let Some(path) = path {
            files.push((role, label, path.to_path_buf()));
        }
    };
    named(
        FileRole::JsonOut,
        "--json-out".into(),
        cli.json_out.as_deref(),
    );
    named(
        FileRole::EmitTodos,
        "--emit-todos".into(),
        cli.emit_todos.as_deref(),
    );
    named(
        FileRole::WriteBaseline,
        "--write-baseline".into(),
        cli.write_baseline.as_deref(),
    );
    let checkpoint_files = options
        .checkpoint_file
        .as_deref()
        .map(driver::checkpoint_files)
        .unwrap_or_default();
    for (path, label) in checkpoint_files
        .iter()
        .zip(["--checkpoint", "the key of --checkpoint"])
    {
        named(FileRole::Checkpoint, label.into(), Some(path));
    }
    let configured = if cli.baseline.is_some() {
        "--baseline".to_owned()
    } else {
        "the `baseline` of the config file".to_owned()
    };
    match config.filter(|_| is_workspace) {
        // A workspace run whose members may have baselines of their own: the baseline
        // each member that runs uses. Where the members are not known, every section's
        // and the top-level one, which is the safe side.
        Some(loaded) if cli.baseline.is_none() && !cli.list => {
            let section = |name: &str| format!("the `baseline` of `[package.{name}]`");
            match selected_members {
                Some(members) => {
                    for name in members {
                        // A section that does not resolve stops the run later, with its
                        // own error.
                        if let Ok(member) = resolve_settings(Some(loaded), Some(name), cli_settings)
                        {
                            let label = if loaded.file.package.contains_key(name) {
                                section(name)
                            } else {
                                configured.clone()
                            };
                            named(FileRole::Baseline, label, member.baseline.as_deref());
                        }
                    }
                }
                None => {
                    named(FileRole::Baseline, configured, options.baseline.as_deref());
                    for name in loaded.file.package.keys() {
                        if let Ok(member) = resolve_settings(Some(loaded), Some(name), cli_settings)
                        {
                            named(
                                FileRole::Baseline,
                                section(name),
                                member.baseline.as_deref(),
                            );
                        }
                    }
                }
            }
        }
        _ => named(FileRole::Baseline, configured, options.baseline.as_deref()),
    }
    let files: Vec<NamedFile<'_>> = files
        .iter()
        .map(|(role, label, path)| NamedFile {
            role: *role,
            label: report::sanitize_inline(label),
            path,
        })
        .collect();
    check_overlapping_files(&files, std::path::Path::new(""))?;
    check_not_checkpoint_files(
        &files,
        &checkpoints_in_work_dirs(cli, options, is_workspace, config, cli_settings),
        std::path::Path::new(""),
    )
}

/// The checkpoints that this run keeps in its work directories. In a workspace the
/// settings of each member decide, as for its baseline: one can have a checkpoint, or a
/// work directory of its own, that the others have not.
fn checkpoints_in_work_dirs(
    cli: &Cli,
    options: &driver::Options,
    is_workspace: bool,
    config: Option<&config::LoadedConfig>,
    cli_settings: &config::Settings,
) -> Vec<PathBuf> {
    let written = [&cli.json_out, &cli.emit_todos, &cli.write_baseline];
    let kept = options.checkpoint
        || is_workspace
            && config.is_some_and(|config| {
                (config.file.package.values()).any(|member| member.checkpoint == Some(true))
            });
    // A file named for the checkpoint is used in place of all of them.
    if cli.list
        || !kept
        || options.checkpoint_file.is_some()
        || written.iter().all(|path| path.is_none())
    {
        return vec![];
    }
    let members = is_workspace.then_some(&cli.package[..]);
    let kept_by = |name: &str| match resolve_settings(config, Some(name), cli_settings) {
        Ok(member) => (member.checkpoint == Some(true), member.work_dir),
        // A section that does not resolve stops the run later, with its own error.
        Err(_) => (false, None),
    };
    // What Cargo or the package names are at fault for ends the run in the same way.
    driver::checkpoints_in_work_dirs(options, members, kept_by).unwrap_or_default()
}

/// Refuses a report, stubs or a new baseline written over one of `checkpoints`, which the
/// run keeps in its work directories, or over the key of one: the report is written last
/// and would cut the log short.
fn check_not_checkpoint_files(
    files: &[NamedFile<'_>],
    checkpoints: &[PathBuf],
    cwd: &std::path::Path,
) -> Result<()> {
    let kept: Vec<_> = (checkpoints.iter())
        .flat_map(|checkpoint| driver::checkpoint_files(checkpoint))
        .map(|path| FileIdentity::of(&path, cwd))
        .collect();
    for file in files
        .iter()
        .filter(|file| !matches!(file.role, FileRole::Baseline | FileRole::Checkpoint))
    {
        let written = FileIdentity::of(file.path, cwd);
        if kept.iter().any(|kept| kept.is_same(&written)) {
            bail!(
                "{} names {}, where the work directory keeps its checkpoint",
                file.label,
                report::code_span(&file.path.display().to_string())
            );
        }
    }
    Ok(())
}

/// What a file named on the command line or in `tmt.toml` is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileRole {
    JsonOut,
    EmitTodos,
    WriteBaseline,
    Baseline,
    Checkpoint,
}

/// A file a run reads or writes, with the flag or setting that names it (for messages).
struct NamedFile<'a> {
    role: FileRole,
    label: String,
    path: &'a std::path::Path,
}

/// Refuses two of `files` that are one file, before the run starts: the report written
/// over the baseline, or the todo stubs over the report, would be found only at the
/// end, and the baseline would be lost. A baseline may be the `--write-baseline` file
/// (that is how a baseline is updated), and members may share one baseline.
fn check_overlapping_files(files: &[NamedFile<'_>], cwd: &std::path::Path) -> Result<()> {
    let may_share = |a: FileRole, b: FileRole| {
        matches!(
            (a, b),
            (
                FileRole::Baseline,
                FileRole::Baseline | FileRole::WriteBaseline
            ) | (FileRole::WriteBaseline, FileRole::Baseline)
        )
    };
    let identities: Vec<_> = files
        .iter()
        .map(|file| FileIdentity::of(file.path, cwd))
        .collect();
    for (i, first) in files.iter().enumerate() {
        for (j, second) in files.iter().enumerate().skip(i + 1) {
            if identities[i].is_same(&identities[j]) && !may_share(first.role, second.role) {
                bail!(
                    "{} and {} name the same file {}",
                    first.label,
                    second.label,
                    report::code_span(&first.path.display().to_string())
                );
            }
        }
    }
    Ok(())
}

/// What tells whether two paths name one file, of which neither need exist.
struct FileIdentity {
    destination: PathBuf,
    existing: Option<(u64, u64)>,
}

impl FileIdentity {
    fn of(path: &std::path::Path, cwd: &std::path::Path) -> FileIdentity {
        FileIdentity {
            destination: destination_identity(path, cwd),
            existing: existing_file_identity(&cwd.join(path)),
        }
    }

    fn is_same(&self, other: &FileIdentity) -> bool {
        self.destination == other.destination
            || self.existing.is_some() && self.existing == other.existing
            || differ_in_case_only(&self.destination, &other.destination)
    }
}

/// Whether two destinations (as [`destination_identity`] gives them) are one file because
/// their names differ in letter case only and their directory ignores case (the macOS
/// default): neither need exist yet, so the files' identities cannot tell. Where the
/// directory does not say whether it ignores case, they are taken for one file.
fn differ_in_case_only(first: &std::path::Path, second: &std::path::Path) -> bool {
    let (Some(dir), Some(a), Some(b)) = (first.parent(), first.file_name(), second.file_name())
    else {
        return false;
    };
    if second.parent() != Some(dir) || a == b {
        return false;
    }
    let (a, b) = (a.to_string_lossy(), b.to_string_lossy());
    a.to_lowercase() == b.to_lowercase() && directory_ignores_case(dir).unwrap_or(true)
}

/// Whether names in `dir` are found whatever their letter case. Asked of the directory
/// itself where it has an entry with a letter in its name: the entry is looked up under
/// the name with every letter's case changed, and found as itself only where case is
/// ignored. An empty directory is asked of the nearest directory at or above it with a
/// letter in its own name (another volume may be mounted there and differ). `None` where
/// nothing tells.
fn directory_ignores_case(dir: &std::path::Path) -> Option<bool> {
    // Only names of ASCII letters are asked about: what the other case of another
    // letter is differs between file systems (`ı`, `ß`).
    let swapped = |name: &std::ffi::OsStr| {
        let name = name.to_str().filter(|name| name.is_ascii())?;
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect();
        (swapped != name).then_some(swapped)
    };
    // The entry itself, not what a link of that name points at.
    let entry = |path: &std::path::Path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::fs::symlink_metadata(path)
                .ok()
                .map(|meta| (meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None::<(u64, u64)>
        }
    };
    let same_entry = |parent: &std::path::Path, name: &std::ffi::OsStr| {
        let other = swapped(name)?;
        let this = entry(&parent.join(name))?;
        Some(entry(&parent.join(other)) == Some(this))
    };
    if let Ok(entries) = std::fs::read_dir(dir) {
        for found in entries.flatten().take(64) {
            if let Some(ignores) = same_entry(dir, &found.file_name()) {
                return Some(ignores);
            }
        }
    }
    dir.ancestors().find_map(|at| {
        let (parent, name) = (at.parent()?, at.file_name()?);
        same_entry(parent, name)
    })
}

/// The file an existing path is, whatever it is called: two hard links to one file, or
/// a symlink and its target, are one file. `None` where nothing is there yet (or the
/// system does not tell).
fn existing_file_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// What a destination path names, for telling whether two of them are one file: its
/// directory, canonical (through `..`, `.` and symlinks), and its file name. Of a
/// directory that is not there yet, the part that is there is canonical.
fn destination_identity(path: &std::path::Path, cwd: &std::path::Path) -> std::path::PathBuf {
    let full = cwd.join(path);
    let (Some(parent), Some(name)) = (full.parent(), full.file_name()) else {
        return full;
    };
    let parent = if parent.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        parent
    };
    let Ok(absolute) = std::path::absolute(parent) else {
        return full;
    };
    let mut dir = PathBuf::new();
    for component in absolute.components() {
        // What precedes is canonical, or is made as a directory and not as a link:
        // `..` is the directory above in either case.
        if component == std::path::Component::ParentDir {
            dir.pop();
            continue;
        }
        dir.push(component);
        if let Ok(there) = std::fs::canonicalize(&dir) {
            dir = there;
        }
    }
    dir.join(name)
}

fn check_destination(
    flag: &str,
    path: &std::path::Path,
    cwd: &std::path::Path,
    may_overwrite: bool,
) -> Result<()> {
    use anyhow::Context as _;
    let full = cwd.join(path);
    if let Ok(meta) = std::fs::symlink_metadata(&full) {
        if !may_overwrite {
            bail!(
                "refusing to overwrite existing path {} (choose a new file path for {flag})",
                report::code_span(&path.display().to_string())
            );
        }
        if meta.file_type().is_symlink() {
            bail!(
                "refusing to write {flag} through symlink {}",
                path.display()
            );
        }
        if meta.is_dir() {
            bail!("{flag} {} is a directory", path.display());
        }
        if meta.is_file() {
            // Opened for appending and closed: the file is as it was.
            std::fs::OpenOptions::new()
                .append(true)
                .open(&full)
                .with_context(|| format!("{flag} {} is not writable", path.display()))?;
        }
        // A device or a pipe (`/dev/null`, a process substitution) is left to the write
        // itself: opening one here could block or consume it.
        return Ok(());
    }
    let parent = match full.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    match std::fs::metadata(&parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!(
            "{flag} {}: {} is not a directory",
            path.display(),
            parent.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "{flag} {}: directory {} does not exist",
            path.display(),
            parent.display()
        ),
        Err(err) => bail!(
            "{flag} {}: cannot use directory {}: {err}",
            path.display(),
            parent.display()
        ),
    }
    try_directory(flag, path, &parent, |probe| std::fs::remove_file(probe))
}

/// Tries that a file can be created in `parent`, with a file that is removed again. A
/// file that cannot be removed (a directory where files can be added but not deleted)
/// is an error that names it, so that it is not left behind unseen.
fn try_directory(
    flag: &str,
    path: &std::path::Path,
    parent: &std::path::Path,
    remove: impl FnOnce(&std::path::Path) -> std::io::Result<()>,
) -> Result<()> {
    use anyhow::Context as _;
    static PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let probe = parent.join(format!(
        ".tmt-write-check-{}-{}",
        std::process::id(),
        PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .with_context(|| {
            format!(
                "{flag} {}: directory {} is not writable",
                path.display(),
                parent.display()
            )
        })?;
    remove(&probe).with_context(|| {
        format!(
            "{flag} {}: could not remove the file {} that tried the directory; remove it, and give a directory where files can be deleted",
            path.display(),
            probe.display()
        )
    })
}

/// `O_NOFOLLOW` where its value is known (`0` elsewhere): opening a symlink then fails,
/// in the same call that creates or truncates the file.
use targeted_mutation::open_flags::O_NOFOLLOW;

fn write_json_out(path: &std::path::Path, value: &serde_json::Value) -> Result<()> {
    use anyhow::Context as _;
    use std::io::Write as _;
    let symlink =
        || std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink());
    // Where the flag is not known, the check before opening is what there is.
    if O_NOFOLLOW == 0 && symlink() {
        anyhow::bail!(
            "refusing to write --json-out through symlink {}",
            path.display()
        );
    }
    let rendered = serde_json::to_string_pretty(value).context("serialising JSON report")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, O_NOFOLLOW);
    let mut file = match options.open(path) {
        Ok(file) => file,
        // The open refused to follow it: a symlink, put there before or after the check
        // at the start of the run.
        Err(_) if symlink() => anyhow::bail!(
            "refusing to write --json-out through symlink {}",
            path.display()
        ),
        Err(err) => {
            return Err(err).with_context(|| format!("writing --json-out {}", path.display()));
        }
    };
    file.write_all(format!("{rendered}\n").as_bytes())
        .and_then(|()| file.flush())
        .with_context(|| format!("writing --json-out {}", path.display()))
}

fn report_json(result: &report::Report) -> serde_json::Value {
    if let Some(mutants) = &result.mutants {
        serde_json::json!({
            "schema_version": report::SCHEMA_VERSION,
            "capabilities": result.capabilities,
            "package": result.package,
            "analysis": result.analysis,
            "mutants": mutants,
            "skipped": result.skipped,
        })
    } else {
        serde_json::to_value(result).expect("report serialises")
    }
}

/// The single-package `--format json` document. A campaign report is written field by
/// field in the order of [`report::Report`]; `--json-out`, JSONL and workspace JSON go
/// through [`report_json`] instead, and `survivor_count_pict_table` holds the two to the
/// same content.
fn report_json_text(result: &report::Report) -> String {
    if result.mutants.is_some() {
        format!("{:#}", report_json(result))
    } else {
        serde_json::to_string_pretty(result).expect("report serialises")
    }
}

fn show_report(
    result: &report::Report,
    format: OutputFormat,
    show_unreached: bool,
) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    match format {
        OutputFormat::Sarif => writeln!(stdout, "{}", report::render_sarif(result))?,
        OutputFormat::Json => writeln!(stdout, "{}", report_json_text(result))?,
        OutputFormat::Text => {
            if result.mutants.is_some() {
                report::write_list_text(result, &mut stdout)?;
            } else {
                write!(stdout, "{}", report::render_text(result, show_unreached))?;
            }
        }
        OutputFormat::Markdown => {
            write!(
                stdout,
                "{}",
                report::render_markdown(result, show_unreached)
            )?;
        }
        OutputFormat::MarkdownSummary => {
            write!(
                stdout,
                "{}",
                report::render_markdown_summary(result, show_unreached)
            )?;
        }
        OutputFormat::Jsonl => unreachable!("jsonl output is streamed by stream_reports"),
    }
    stdout.flush()
}

#[allow(clippy::too_many_arguments)]
fn stream_reports(
    options: &driver::Options,
    packages: &[String],
    workspace: bool,
    emit_todos: Option<&std::path::Path>,
    json_out: Option<&std::path::Path>,
    default_gate: report::GatePolicy,
    member_gates: &std::cell::RefCell<std::collections::BTreeMap<String, report::GatePolicy>>,
    checkpoint_used: &std::cell::Cell<bool>,
    options_for_package: impl FnMut(&str, &driver::Options) -> Result<driver::Options>,
) -> ExitCode {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    let mut status = 0;
    let mut member_failed = false;
    let mut collected = Vec::new();
    let mut collected_errors = Vec::new();
    let mut left_out: Vec<LeftOut> = Vec::new();
    let mut completed = 0_usize;
    let may_leave_out = workspace && packages.is_empty();
    let mut any_interrupted = false;
    let mut emit = |name: String, result: anyhow::Result<report::Report>| -> anyhow::Result<()> {
        let mut interrupted = false;
        let (record, code) = match result {
            Err(err) if may_leave_out && LeftOut::of(&name, &err).is_some() => {
                let member = LeftOut::of(&name, &err).expect("just seen");
                member.note();
                let record = member.record();
                left_out.push(member);
                (record, 0)
            }
            Ok(mut result) => {
                completed += 1;
                interrupted = result.interrupted;
                any_interrupted |= interrupted;
                let gate = member_gates
                    .borrow()
                    .get(&result.package)
                    .copied()
                    .unwrap_or(default_gate);
                let (code, reason) = report_exit_with_reason(&result, gate);
                if result.mutants.is_none() {
                    result.record_gate(gate, code, reason);
                }
                let mut record = serde_json::json!({
                    "schema_version": report::SCHEMA_VERSION,
                    "package": result.package,
                });
                record["report"] = report_json(&result);
                if emit_todos.is_some() || json_out.is_some() {
                    collected.push(result);
                }
                (record, code)
            }
            Err(err) => {
                if targeted_mutation::interrupt::is_interrupted()
                    || targeted_mutation::interrupt::is_interrupted_err(&err)
                {
                    return Err(targeted_mutation::interrupt::Interrupted.into());
                }
                completed += 1;
                member_failed = true;
                // The record on stdout is for the program that reads it; with stdout
                // redirected, a person looking at the job log has only stderr.
                let message = report::sanitize_terminal(&format!("{err:#}"));
                if workspace {
                    eprintln!("tmt: {}: {message}", report::sanitize_inline(&name));
                } else {
                    eprintln!("tmt: error: {message}");
                }
                let record = if let Some(baseline_err) = err.downcast_ref::<driver::BaselineError>()
                {
                    serde_json::to_value(baseline_err.to_report())
                        .expect("baseline error report serialises")
                } else {
                    serde_json::json!({
                        "schema_version": report::SCHEMA_VERSION,
                        "package": name,
                        "error": format!("{err:#}"),
                    })
                };
                if json_out.is_some() {
                    let mut entry = record.clone();
                    if let Some(obj) = entry.as_object_mut() {
                        obj.remove("schema_version");
                    }
                    collected_errors.push(entry);
                }
                (record, 1)
            }
        };
        status = std::cmp::max_by_key(status, code, |code| code_rank(*code));
        serde_json::to_writer(&mut stdout, &record)?;
        writeln!(stdout)?;
        stdout.flush()?;
        if interrupted || targeted_mutation::interrupt::is_interrupted() {
            return Err(targeted_mutation::interrupt::Interrupted.into());
        }
        Ok(())
    };
    let result = if workspace {
        driver::run_packages_each_with(options, packages, options_for_package, &mut emit)
    } else {
        emit(
            options.package.clone().unwrap_or_default(),
            driver::run(options),
        )
    };
    let interrupted = any_interrupted
        || targeted_mutation::interrupt::is_interrupted()
        || result
            .as_ref()
            .err()
            .is_some_and(targeted_mutation::interrupt::is_interrupted_err);
    let nothing_analysed =
        !interrupted && result.is_ok() && LeftOut::is_everything(&left_out, completed);
    // Whether `--json-out` was written (or not asked for).
    let write_json = |is_interrupted: bool| -> bool {
        let Some(json_path) = json_out else {
            return true;
        };
        let value = if workspace {
            workspace_json(&collected, &collected_errors, &left_out, is_interrupted)
        } else if let Some(single) = collected.first() {
            report_json(single)
        } else if let Some(err_entry) = collected_errors.first() {
            let mut val = err_entry.clone();
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "schema_version".to_string(),
                    serde_json::Value::from(report::SCHEMA_VERSION),
                );
            }
            val
        } else {
            workspace_json(&collected, &collected_errors, &left_out, is_interrupted)
        };
        if let Err(err) = write_json_out(json_path, &value) {
            eprintln!(
                "tmt: error: {}",
                report::sanitize_terminal(&format!("{err:#}"))
            );
            return false;
        }
        true
    };
    let json_written = if interrupted {
        write_json(true)
    } else if result.is_err()
        && collected.is_empty()
        && collected_errors.is_empty()
        && left_out.is_empty()
    {
        true
    } else {
        write_json(false)
    };
    // The stop that an interruption makes is not an error; a record that could not be
    // written is, interrupted or not, as on the other paths.
    if let Err(err) = &result
        && !targeted_mutation::interrupt::is_interrupted_err(err)
    {
        eprintln!(
            "tmt: error: {}",
            report::sanitize_terminal(&format!("{err:#}"))
        );
    }
    finish_run(
        Ending {
            interrupted,
            failed: member_failed || nothing_analysed || result.is_err(),
            write_failed: !json_written,
            code: status,
            checkpoint: checkpoint_used.get(),
        },
        emit_todos,
        &collected,
    )
}

/// A member that a run of the whole workspace leaves out: there is nothing in it to
/// change, or no test to run.
struct LeftOut {
    package: String,
    why: driver::NothingToRun,
}

impl LeftOut {
    fn of(package: &str, err: &anyhow::Error) -> Option<Self> {
        Some(Self {
            package: package.to_string(),
            why: err.downcast_ref::<driver::NothingToRun>()?.clone(),
        })
    }

    fn note(&self) {
        eprintln!(
            "tmt: {}: skipped: {}",
            report::sanitize_inline(&self.package),
            report::sanitize_terminal(&self.why.message)
        );
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "package": self.package,
            "reason": self.why.reason,
            "message": self.why.message,
        })
    }

    /// The line of a JSONL stream.
    fn record(&self) -> serde_json::Value {
        serde_json::json!({
            "schema_version": report::SCHEMA_VERSION,
            "package": self.package,
            "skipped_member": {
                "reason": self.why.reason,
                "message": self.why.message,
            },
        })
    }

    /// Whether nothing but left-out members came of a run, which is then no success: says
    /// so if it is.
    fn is_everything(left_out: &[Self], completed: usize) -> bool {
        let everything = completed == 0 && !left_out.is_empty();
        if everything {
            eprintln!(
                "tmt: error: every member of the workspace was skipped; nothing was analysed"
            );
        }
        everything
    }
}

fn workspace_json(
    reports: &[report::Report],
    errors: &[serde_json::Value],
    left_out: &[LeftOut],
    interrupted: bool,
) -> serde_json::Value {
    let mut combined = serde_json::json!({
        "schema_version": report::SCHEMA_VERSION,
    });
    if interrupted {
        combined["interrupted"] = serde_json::Value::Bool(true);
    }
    combined["packages"] = serde_json::Value::Array(reports.iter().map(report_json).collect());
    combined["errors"] = serde_json::Value::Array(errors.to_vec());
    if !left_out.is_empty() {
        combined["skipped_members"] = left_out.iter().map(LeftOut::json).collect();
    }
    combined
}

#[allow(clippy::too_many_arguments)]
fn show_workspace(
    members: Vec<(String, anyhow::Result<report::Report>)>,
    may_leave_out: bool,
    format: OutputFormat,
    show_unreached: bool,
    interrupted: bool,
    json_out: Option<&std::path::Path>,
    default_gate: report::GatePolicy,
    member_gates: &std::collections::BTreeMap<String, report::GatePolicy>,
) -> WorkspaceShown {
    use std::io::Write as _;

    let mut reports = vec![];
    let mut errors = vec![];
    let mut left_out: Vec<LeftOut> = vec![];
    for (package, result) in members {
        match result {
            Err(err) if may_leave_out && LeftOut::of(&package, &err).is_some() => {
                let member = LeftOut::of(&package, &err).expect("just seen");
                member.note();
                left_out.push(member);
            }
            Ok(mut result) => {
                let gate = member_gates
                    .get(&result.package)
                    .copied()
                    .unwrap_or(default_gate);
                let (code, reason) = report_exit_with_reason(&result, gate);
                if result.mutants.is_none() {
                    result.record_gate(gate, code, reason);
                }
                reports.push(result);
            }
            Err(err) => {
                let message = format!("{err:#}");
                eprintln!(
                    "tmt: {}: {}",
                    report::sanitize_inline(&package),
                    report::sanitize_terminal(&message)
                );
                let entry = if let Some(baseline_err) = err.downcast_ref::<driver::BaselineError>()
                {
                    let mut val = serde_json::to_value(baseline_err.to_report())
                        .expect("baseline error report serialises");
                    if let Some(obj) = val.as_object_mut() {
                        obj.remove("schema_version");
                        obj.insert("package".to_string(), serde_json::Value::String(package));
                    }
                    val
                } else {
                    serde_json::json!({"package": package, "error": message})
                };
                errors.push(entry);
            }
        }
    }
    let nothing_analysed =
        !interrupted && LeftOut::is_everything(&left_out, reports.len() + errors.len());
    let has_errors = !errors.is_empty() || nothing_analysed;
    let reasons: Vec<(String, String)> = left_out
        .iter()
        .map(|member| (member.package.clone(), member.why.message.clone()))
        .collect();
    let write_res: std::io::Result<()> = match format {
        OutputFormat::Json => {
            let combined = workspace_json(&reports, &errors, &left_out, interrupted);
            let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
            writeln!(stdout, "{combined:#}").and_then(|()| stdout.flush())
        }
        OutputFormat::Sarif => {
            let failed: Vec<(String, String)> = errors
                .iter()
                .map(|error| {
                    let text = |key: &str| error[key].as_str().unwrap_or_default().to_string();
                    (text("package"), text("error"))
                })
                .collect();
            let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
            writeln!(
                stdout,
                "{:#}",
                report::workspace_sarif_interrupted(&reports, &failed, &reasons, interrupted)
            )
            .and_then(|()| stdout.flush())
        }
        OutputFormat::Text => {
            let mut res = Ok(());
            for result in &reports {
                if let Err(err) = show_report(result, OutputFormat::Text, show_unreached) {
                    res = Err(err);
                    break;
                }
            }
            res
        }
        OutputFormat::Markdown | OutputFormat::MarkdownSummary => {
            let failed: Vec<(String, String)> = errors
                .iter()
                .map(|error| {
                    let text = |key: &str| error[key].as_str().unwrap_or_default().to_string();
                    (text("package"), text("error"))
                })
                .collect();
            let rendered = if format == OutputFormat::MarkdownSummary {
                report::render_workspace_markdown_summary(
                    &reports,
                    &failed,
                    show_unreached,
                    interrupted,
                )
            } else {
                report::render_workspace_markdown(&reports, &failed, show_unreached, interrupted)
            };
            let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
            let skips = report::render_workspace_left_out_markdown(&reasons, rendered.is_empty());
            write!(stdout, "{rendered}{skips}").and_then(|()| stdout.flush())
        }
        OutputFormat::Jsonl => unreachable!("jsonl output is streamed by stream_reports"),
    };
    // After the report on stdout, and whatever became of it: see the single-package run.
    let json_written = json_out.map_or(Ok(()), |path| {
        write_json_out(
            path,
            &workspace_json(&reports, &errors, &left_out, interrupted),
        )
    });
    if let Err(err) = &write_res {
        eprintln!(
            "tmt: error: failed to write report: {}",
            report::sanitize_terminal(&err.to_string())
        );
    }
    if let Err(err) = &json_written {
        eprintln!(
            "tmt: error: {}",
            report::sanitize_terminal(&format!("{err:#}"))
        );
    }
    let exit_for = |report: &report::Report| {
        let gate = member_gates
            .get(&report.package)
            .copied()
            .unwrap_or(default_gate);
        report_exit(report, gate)
    };
    let code = workspace_exit(has_errors, &reports, exit_for);
    WorkspaceShown {
        write_failed: write_res.is_err() || json_written.is_err(),
        failed: has_errors,
        code,
        reports,
    }
}

/// What [`show_workspace`] did, for [`finish_run`].
struct WorkspaceShown {
    reports: Vec<report::Report>,
    /// A member failed, or there was nothing to analyse in any.
    failed: bool,
    write_failed: bool,
    code: u8,
}

/// The exit code of a workspace run from its members' reports: that of the member whose
/// code ranks highest (see [`code_rank`]), where one that failed outright has `1`.
fn workspace_exit(
    has_errors: bool,
    reports: &[report::Report],
    exit_for: impl Fn(&report::Report) -> u8,
) -> u8 {
    (reports.iter().map(exit_for))
        .chain([u8::from(has_errors)])
        .max_by_key(|code| code_rank(*code))
        .unwrap_or(0)
}

/// Which exit code counts where several apply: interrupted > `1` > `3` > `2` > `0`. Every
/// `3` comes before gaps, whatever its reason is: what a member could not find out, or did
/// not look at, can hide more than the gaps that another one has.
fn code_rank(code: u8) -> u8 {
    match code {
        0 => 0,
        2 => 1,
        3 => 2,
        1 => 3,
        _ => 4,
    }
}

/// The arguments as they were meant. Cargo starts `cargo tmt --json` as
/// `cargo-tmt tmt --json`: the name of the subcommand comes first and is not one of
/// the arguments. (A directory called `tmt` is given as `./tmt`.)
fn arguments(given: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut all: Vec<std::ffi::OsString> = given.into_iter().collect();
    if all.get(1).is_some_and(|first| first == "tmt") {
        all.remove(1);
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn given(args: &[&str]) -> Vec<String> {
        arguments(args.iter().map(std::ffi::OsString::from))
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect()
    }

    /// Every exit code of the README's table is in `--help`, with the order in which
    /// they apply.
    #[test]
    fn help_lists_every_exit_code_of_the_readme() {
        let readme = include_str!("../README.md");
        let table = readme
            .split("### Exit codes")
            .nth(1)
            .and_then(|rest| rest.split("\n\n").nth(1))
            .expect("the README's exit code table");
        let codes: Vec<&str> = table
            .lines()
            .filter_map(|line| line.strip_prefix("| **"))
            .flat_map(|cell| cell.split("**").next().unwrap().split(" / "))
            .map(|code| code.trim_matches('`'))
            .collect();
        assert!(codes.contains(&"130"), "{codes:?}");
        let help = Cli::command().render_long_help().to_string();
        let section = help
            .split("Exit codes:")
            .nth(1)
            .and_then(|rest| rest.split("\n\n").next())
            .expect("an exit code section in --help");
        for code in codes {
            assert!(
                section
                    .lines()
                    .any(|line| line.split_whitespace().next() == Some(code)),
                "exit code {code} is not in --help:\n{section}"
            );
        }
        assert!(
            section.contains("Precedence: interrupted > 1 > 3 > 2 > 0"),
            "{section}"
        );
    }

    #[test]
    fn the_name_of_the_subcommand_is_not_an_argument() {
        // As cargo starts it, and as it is started by its own name.
        assert_eq!(
            given(&["cargo-tmt", "tmt", ".", "--json"]),
            ["cargo-tmt", ".", "--json"]
        );
        assert_eq!(
            given(&["cargo-tmt", ".", "--json"]),
            ["cargo-tmt", ".", "--json"]
        );
        assert_eq!(given(&["cargo-tmt", "tmt"]), ["cargo-tmt"]);
        assert_eq!(given(&["cargo-tmt"]), ["cargo-tmt"]);
        // Only the first, and only in the first place.
        assert_eq!(given(&["cargo-tmt", "tmt", "tmt"]), ["cargo-tmt", "tmt"]);
        assert_eq!(given(&["cargo-tmt", "./tmt"]), ["cargo-tmt", "./tmt"]);
        assert_eq!(
            given(&["cargo-tmt", "-p", "tmt"]),
            ["cargo-tmt", "-p", "tmt"]
        );
        // And what is left is what the options are read from.
        let cli = Cli::parse_from(given(&["cargo-tmt", "tmt", "crate", "--jobs", "3"]));
        assert_eq!((cli.dir, cli.jobs), (PathBuf::from("crate"), Some(3)));
        let cli = Cli::parse_from(given(&["cargo-tmt", "tmt"]));
        assert_eq!(cli.dir, PathBuf::from("."));
        assert!(Cli::try_parse_from(given(&["cargo-tmt", "tmt", "--jobs", "0"])).is_err());
    }

    #[test]
    fn output_format_resolves_unified_option_and_legacy_shorthands() {
        let default_cli = Cli::parse_from(given(&["cargo-tmt", "tmt"]));
        assert_eq!(default_cli.output_format(), OutputFormat::Text);
        assert!(default_cli.validate().is_ok());

        for (args, expected) in [
            (&["--format", "text"][..], OutputFormat::Text),
            (&["--format", "json"][..], OutputFormat::Json),
            (&["--format", "jsonl"][..], OutputFormat::Jsonl),
            (&["--format", "sarif"][..], OutputFormat::Sarif),
            (&["--json"][..], OutputFormat::Json),
            (&["--jsonl"][..], OutputFormat::Jsonl),
            (&["--sarif"][..], OutputFormat::Sarif),
            (&["--list", "--format", "json"][..], OutputFormat::Json),
            (&["--list", "--format", "jsonl"][..], OutputFormat::Jsonl),
        ] {
            let mut argv = vec!["cargo-tmt", "tmt"];
            argv.extend_from_slice(args);
            let cli = Cli::parse_from(given(&argv));
            assert_eq!(cli.output_format(), expected, "for {args:?}");
            assert!(cli.validate().is_ok(), "for {args:?}");
        }
    }

    #[test]
    fn parse_cli_exits_one_on_errors_and_zero_on_help_or_version() {
        for ok_exit in [
            &["-h"][..],
            &["--help"][..],
            &["-V"][..],
            &["--version"][..],
        ] {
            let mut argv = vec!["cargo-tmt", "tmt"];
            argv.extend_from_slice(ok_exit);
            assert_eq!(
                parse_cli(argv.iter().map(std::ffi::OsString::from)).err(),
                Some(ExitCode::SUCCESS),
                "expected exit 0 for {ok_exit:?}"
            );
        }

        // Every parse error, value-range error, and cross-option validation error exits 1
        // so CI never mistakes a CLI error for exit code 2 (test gaps found).
        for bad in [
            &["--format", "xml"][..],
            &["--bogus"][..],
            &["--format", "json", "--sarif"][..],
            &["--format", "text", "--json"][..],
            &["--format", "sarif", "--jsonl"][..],
            &["--json", "--jsonl"][..],
            &["--json", "--sarif"][..],
            &["--list", "--sarif"][..],
            &["--list", "--format", "sarif"][..],
            &["--config", "tmt.toml", "--no-config"][..],
            &["--jobs", "0"][..],
            &["--baseline-jobs", "0"][..],
            &["--baseline-timeout", "0"][..],
            &["--timeout", "0"][..],
            &["--opt-level", "4"][..],
        ] {
            let mut argv = vec!["cargo-tmt", "tmt"];
            argv.extend_from_slice(bad);
            assert_eq!(
                parse_cli(argv.iter().map(std::ffi::OsString::from)).err(),
                Some(ExitCode::FAILURE),
                "expected exit 1 for {bad:?}"
            );
        }

        // Cross-option requirements validated once effective settings are resolved
        // (so a config file can provide the companion setting, e.g. `test_tool = "nextest"`).
        for bad_effective in [
            &["--nextest-profile", "ci"][..],
            &["--wrapper-grace", "5"][..],
            &["--literal-operators"][..],
            &["--shard", "0/2"][..],
            &["--copy-fixture-exclude", "a"][..],
        ] {
            let mut argv = vec!["cargo-tmt", "tmt"];
            argv.extend_from_slice(bad_effective);
            let cli = parse_cli(argv.iter().map(std::ffi::OsString::from))
                .expect("syntactically valid CLI");
            let resolved = resolve_settings(None, None, &cli.to_settings())
                .and_then(|eff| build_driver_options(&cli, &eff, true));
            assert!(
                resolved.is_err(),
                "expected effective validation error for {bad_effective:?}"
            );
        }

        let valid_nextest = parse_cli(
            [
                "cargo-tmt",
                "tmt",
                "--source-only",
                "--test-tool",
                "nextest",
                "--nextest-profile",
                "ci",
            ]
            .iter()
            .map(std::ffi::OsString::from),
        );
        assert!(valid_nextest.is_ok());
    }

    #[test]
    fn all_legacy_long_flags_remain_available() {
        let cmd = Cli::command();
        let longs: std::collections::BTreeSet<&str> = cmd
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .collect();
        for flag in [
            "dir",
            "package",
            "workspace",
            "list",
            "test-workspace",
            "json",
            "jsonl",
            "no-verify",
            "work-dir",
            "doc",
            "all-files",
            "git-index",
            "copy-fixture",
            "copy-fixture-exclude",
            "copy-output-fixture",
            "checkpoint",
            "jobs",
            "since",
            "lines",
            "baseline",
            "write-baseline",
            "also-test",
            "dependents",
            "no-effects",
            "effects-budget",
            "rebuild",
            "error",
            "source-only",
            "literal-operators",
            "shard",
            "sharding",
            "test-tool",
            "nextest-profile",
            "isolate-tests",
            "test-target",
            "include-test",
            "exclude-test",
            "include-ignored",
            "test-wrapper",
            "opt-level",
            "timeout",
            "baseline-jobs",
            "timeout-recheck",
            "wrapper-grace",
            "features",
            "all-features",
            "no-default-features",
            "locked",
            "audit",
            "sarif",
            "show-unreached",
            "quiet",
            "format",
            "config",
            "no-config",
            "rule",
            "exclude-rule",
            "list-rules",
            "fail-on-gaps",
            "no-fail-on-gaps",
            "checkpoint",
        ] {
            assert!(longs.contains(flag), "missing flag --{flag}");
        }
    }

    #[test]
    fn cli_definition_and_grouped_help_are_valid() {
        let mut cmd = Cli::command();
        cmd.clone().debug_assert();

        let long_help = cmd.render_long_help().to_string();
        for heading in [
            HEADING_TARGET,
            HEADING_MUTATION,
            HEADING_TESTS,
            HEADING_OUTPUT,
            HEADING_BUILD,
            HEADING_WORK,
        ] {
            assert!(
                long_help.contains(heading),
                "missing heading `{heading}` in --help"
            );
        }
        assert!(long_help.contains("--format <FORMAT>"));
        assert!(long_help.contains("--config <FILE>"));
        assert!(long_help.contains("--no-config"));
        assert!(long_help.contains("Config file:"));
        assert!(long_help.contains("with neither, only the target directory is searched"));
        assert!(long_help.contains("Examples:"));
        assert!(long_help.contains("Exit codes:"));
    }

    #[test]
    fn config_supplies_companion_flags_for_cli_and_list_ignores_baseline_and_checkpoint() {
        let cfg = config::LoadedConfig {
            path: PathBuf::from("tmt.toml"),
            base_dir: PathBuf::from("."),
            file: config::parse_config(
                r#"
                source_only = true
                test_tool = "nextest"
                baseline = ".tmt-baseline.json"
                checkpoint = true
                "#,
                "tmt.toml",
            )
            .unwrap(),
        };

        // Companion flags work when the prerequisite is set in config.
        let cli = parse_cli(
            [
                "cargo-tmt",
                "tmt",
                "--shard",
                "0/2",
                "--literal-operators",
                "--nextest-profile",
                "ci",
            ]
            .iter()
            .map(std::ffi::OsString::from),
        )
        .unwrap();
        let eff = resolve_settings(Some(&cfg), None, &cli.to_settings()).unwrap();
        let opts = build_driver_options(&cli, &eff, true).unwrap();
        assert!(opts.source_only);
        assert!(opts.literal_operators);
        assert_eq!(opts.shard.map(|s| (s.index, s.count)), Some((0, 2)));
        assert_eq!(
            opts.nextest.as_ref().and_then(|n| n.profile.as_deref()),
            Some("ci")
        );

        // `--list` gracefully ignores config-supplied `baseline` and `checkpoint`.
        let list_cli = parse_cli(
            ["cargo-tmt", "tmt", "--list"]
                .iter()
                .map(std::ffi::OsString::from),
        )
        .unwrap();
        let list_eff = resolve_settings(Some(&cfg), None, &list_cli.to_settings()).unwrap();
        let list_opts = build_driver_options(&list_cli, &list_eff, true).unwrap();
        assert!(list_opts.list);
        assert_eq!(list_opts.baseline, None);
        assert!(!list_opts.checkpoint);
    }

    #[test]
    fn report_exit_returns_three_on_audit_discrepancies() {
        let mut rep = report::Report {
            package: "demo".to_string(),
            ..Default::default()
        };
        assert_eq!(report_exit(&rep, report::GatePolicy::default()), 0);
        rep.audit = Some(report::Audit {
            sampled: 1,
            survivors: 1,
            not_audited: 0,
            disagreements: vec![],
            rebuilt: 0,
            compared: 0,
            not_compared: 0,
            source_disagreements: vec![],
            trace_differences: vec![report::TraceDifference {
                binary: "demo".to_string(),
                records: 0,
                rerun_failed: true,
            }],
            trace_rerun_incomplete: false,
        });
        // Two ways of judging a mutant gave two answers: no gate makes that a pass.
        let ungated = report::GatePolicy {
            fail_on_gaps: false,
            ignore_likely_equivalent: true,
        };
        assert_eq!(
            report_exit_with_reason(&rep, ungated),
            (3, "unstable_results")
        );
        rep.timeout_rechecks.unconfirmed = 1;
        assert_eq!(report_exit(&rep, report::GatePolicy::default()), 3);
    }

    #[test]
    fn effect_budgets_leave_the_gap_gate_unchanged() {
        for seconds in [None, Some("0"), Some("5")] {
            let mut args = vec!["tmt"];
            if let Some(value) = seconds {
                args.extend(["--effects-budget", value]);
            }
            let cli = Cli::try_parse_from(args).unwrap();
            let opts = build_driver_options(&cli, &cli.to_settings(), true).unwrap();
            assert_eq!(opts.effects_budget, seconds.map(|s| s.parse().unwrap()));
            let mut result = report::Report::default();
            result.findings.push(report::Finding::AssertionGap {
                at: Default::default(),
                survivors: vec!["negate".into()],
                tests: vec!["t".into()],
                effects: vec![],
                effects_of: None,
                effects_missing: opts.effects_budget.map(|_| report::EffectsMissing::Budget),
                witness: None,
                likely_equivalent: None,
            });
            for fail_on_gaps in [true, false] {
                let gate = report::GatePolicy {
                    fail_on_gaps,
                    ..Default::default()
                };
                assert_eq!(report_exit(&result, gate), if fail_on_gaps { 2 } else { 0 });
            }
        }
    }

    #[test]
    fn report_exit_pict_table() {
        use report::{WeakenedChecks, WeakenedSkipReason};

        let table = include_str!("../tests/data/report_evaluation.pict.tsv");
        let mut lines = table.lines();
        let header = lines.next().expect("header");
        assert_eq!(header.split('\t').nth(13), Some("weakened_scope"));
        let dummy = || report::Location {
            file: "src/lib.rs".into(),
            line: 1,
            column: 1,
            code: "x".into(),
            ..report::Location::default()
        };
        for line in lines.filter(|line| !line.trim().is_empty()) {
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), 15, "row: {line}");
            let weakened_checks = match cols[13] {
                "none" => None,
                "narrowed_out" => Some(WeakenedChecks {
                    narrowed_to_changed_fns: true,
                    narrowed_out_sites: 1,
                    narrowed_out_mutants: 3,
                    ..WeakenedChecks::default()
                }),
                "capped" => Some(WeakenedChecks {
                    sites: 1,
                    not_evaluated: 1,
                    skipped_reason: Some(WeakenedSkipReason::Capped),
                    ..WeakenedChecks::default()
                }),
                "baseline_failed" => Some(WeakenedChecks {
                    skipped_reason: Some(WeakenedSkipReason::PreviousTestsFailed),
                    ..WeakenedChecks::default()
                }),
                other => panic!("unexpected weakened_scope: {other}"),
            };
            let change_not_evaluated = cols[11] == "true";
            let failed_builds = usize::from(cols[12] == "nonzero");
            let mut skipped = if cols[4] == "true" {
                vec![report::SkippedSite {
                    at: dummy(),
                    end_line: 1,
                    end_column: 2,
                    reason: report::SkipReason::UnparseableSource,
                    diagnostic: Some("parse error".into()),
                }]
            } else if cols[2] == "nonempty" && !change_not_evaluated {
                vec![report::SkippedSite {
                    at: dummy(),
                    end_line: 1,
                    end_column: 2,
                    reason: report::SkipReason::RequiresSourceRebuild,
                    diagnostic: None,
                }]
            } else {
                vec![]
            };
            if change_not_evaluated {
                skipped.push(report::SkippedSite {
                    at: dummy(),
                    end_line: 1,
                    end_column: 1,
                    reason: report::SkipReason::ChangeNotEvaluated,
                    diagnostic: Some("no module declaration leads to it".into()),
                });
            }
            let source_only_timeout = cols[8] == "true";
            let mut rep = report::Report {
                sites: usize::from(cols[0] == "nonzero"),
                mutants_run: usize::from(cols[1] == "nonzero"),
                mutants_killed: usize::from(cols[1] == "nonzero"),
                mutants_timed_out: usize::from(source_only_timeout),
                skipped,
                skipped_sites: usize::from(cols[3] == "nonzero"),
                mutants_not_built: usize::from(cols[5] == "nonzero"),
                // The driver counts a change it did not evaluate among the mutants not
                // evaluated; `cols[6]` is about mutants.
                mutants_not_evaluated: usize::from(cols[6] == "nonzero")
                    + usize::from(cols[14] == "some")
                    + usize::from(change_not_evaluated),
                mutants_not_compiled: usize::from(cols[14] != "none"),
                failed_builds,
                weakened_checks,
                timeout_rechecks: report::TimeoutRechecks {
                    first_pass: usize::from(cols[7] == "nonzero"),
                    unconfirmed: usize::from(cols[7] == "nonzero"),
                    ..report::TimeoutRechecks::default()
                },
                unstable: if cols[9] == "true" {
                    vec![dummy()]
                } else {
                    vec![]
                },
                analysis: report::Analysis {
                    source_only: cols[10] == "true",
                    ..report::Analysis::default()
                },
                ..report::Report::default()
            };
            rep.record_evaluation();
            let no_mutants_executed = cols[1] == "zero"
                && (cols[0] == "nonzero"
                    || cols[2] == "nonempty"
                    || cols[5] == "nonzero"
                    || cols[6] == "nonzero");
            // A build that failed without a verdict keeps any run from passing, with
            // probes or without.
            let expected = if cols[7] == "nonzero"
                || cols[13] == "baseline_failed"
                || failed_builds > 0
                || (cols[10] == "true"
                    && (source_only_timeout || (cols[6] == "nonzero" && cols[14] != "all")))
            {
                (3, "incomplete_evaluation")
            } else if change_not_evaluated {
                // Whatever else the run found: a change it did not evaluate keeps it
                // from passing.
                (3, "unevaluated_changes")
            } else if cols[9] == "true" {
                (3, "unstable_results")
            } else if no_mutants_executed {
                (3, "no_mutants_executed")
            } else {
                (0, "ok")
            };
            assert_eq!(
                report_exit_with_reason(&rep, report::GatePolicy::default()),
                expected,
                "row: {line}"
            );
            // A workspace or JSONL run that has this report among its members ends the
            // same way, whatever the other members did.
            let clean = report::Report {
                mutants_run: 1,
                mutants_killed: 1,
                ..report::Report::default()
            };
            let with_gaps = report::Report {
                mutants_run: 1,
                mutants_survived: 1,
                findings: report_with_survivor_count(1, 1).findings,
                ..report::Report::default()
            };
            for (others, alone) in [(&clean, expected.0), (&with_gaps, expected.0.max(2))] {
                let members = [others.clone(), rep.clone()];
                assert_eq!(
                    workspace_exit(false, &members, |r| report_exit(
                        r,
                        report::GatePolicy::default()
                    )),
                    alone,
                    "row: {line}"
                );
            }
        }
    }

    /// What depends on several settings together is asked of each member's final ones: a
    /// workspace run takes and refuses what a run of the one package does.
    #[test]
    fn rules_are_checked_against_the_mode_of_each_member() {
        for (args, shared, own, valid) in [
            (
                &["tmt"][..],
                "source_only = true\nrule = [\"logical-operand\"]",
                "source_only = false",
                true,
            ),
            (
                &["tmt", "--since", "main"],
                "rule = [\"pr-revert\"]",
                "rebuild = true",
                true,
            ),
            (&["tmt"], "rule = [\"pr-revert\"]", "rebuild = true", false),
            (
                &["tmt"],
                "rule = [\"match-arm\"]\nexclude_rule = [\"match-arm\"]",
                "exclude_rule = []",
                true,
            ),
            (
                &["tmt"],
                "rule = [\"float-literal\"]",
                "source_only = true",
                false,
            ),
            (
                &["tmt", "--source-only"],
                "rule = [\"float-literal\"]",
                "source_only = false",
                false,
            ),
        ] {
            let ctx = format!("{args:?} [{shared}] [{own}]");
            let cli = Cli::try_parse_from(args).unwrap();
            let text = format!("[rust]\n{shared}\n[rust.package.a]\n{own}\n");
            let loaded = config::LoadedConfig {
                path: "tmt.toml".into(),
                base_dir: ".".into(),
                file: config::parse_config(&text, "tmt.toml").unwrap(),
            };
            let given = cli.to_settings();
            let base = resolve_workspace_base_settings(Some(&loaded), &given).unwrap();
            assert!(build_driver_options(&cli, &base, false).is_ok(), "{ctx}");
            let member = resolve_settings(Some(&loaded), Some("a"), &given).unwrap();
            let options = build_driver_options(&cli, &member, true);
            assert_eq!(options.is_ok(), valid, "{ctx}: {:?}", options.err());
            if let Ok(options) = options {
                assert!(options.rules.is_active(), "{ctx}");
            }
        }
    }

    /// Rows generated by `pict formal/pict/exit_gates.pict /o:3
    /// /e:formal/pict/exit_gates.seed.tsv`: the model has the expected code in it.
    #[test]
    fn exit_gates_pict_table() {
        let table = include_str!("../tests/data/exit_gates.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(
            lines.next(),
            Some(
                "Signal\tError\tMutants\tUnfinished\tUnreached\tGaps\tGapGate\tIgnoreEquivalent\tExitCode\tSecondMember\tWorkspaceCode"
            )
        );
        let at = || report::Location {
            file: "src/lib.rs".into(),
            line: 1,
            column: 1,
            code: "x".into(),
            ..report::Location::default()
        };
        let mut rows = 0;
        for line in lines {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [
                signal,
                error,
                mutants,
                unfinished,
                unreached,
                gaps,
                gate,
                ignore,
                code,
                second,
                workspace_code,
            ] = cols[..]
            else {
                panic!("row: {line}");
            };
            let mut result = report::Report {
                interrupted: signal != "none",
                sites: usize::from(mutants != "none"),
                mutants_run: usize::from(mutants == "executed"),
                mutants_killed: usize::from(mutants == "executed"),
                suppressed: usize::from(gaps == "suppressed"),
                ..report::Report::default()
            };
            if unreached == "yes" {
                result.unreached.push(at());
            }
            if matches!(gaps, "open" | "likely_equivalent") {
                result.findings = report_with_survivor_count(1, 1).findings;
                if gaps == "likely_equivalent" {
                    match &mut result.findings[0] {
                        report::Finding::InputGap {
                            likely_equivalent, ..
                        } => {
                            *likely_equivalent = Some(report::LikelyEquivalent {
                                reason: "the same for every value".into(),
                                ignore_comment: "// tmt:ignore".into(),
                            })
                        }
                        other => panic!("{other:?}"),
                    }
                }
            }
            match unfinished {
                "no" => {}
                "timeout_unconfirmed" => {
                    result.timeout_rechecks.first_pass = 1;
                    result.timeout_rechecks.unconfirmed = 1;
                }
                "failed_build" => {
                    result.failed_builds = 1;
                    result.mutants_not_evaluated = 1;
                }
                "change" => result.skipped.push(report::SkippedSite {
                    at: at(),
                    end_line: 1,
                    end_column: 1,
                    reason: report::SkipReason::ChangeNotEvaluated,
                    diagnostic: None,
                }),
                "unstable" => result.unstable.push(at()),
                "audit" => {
                    result.audit = Some(report::Audit {
                        disagreements: vec![at()],
                        ..report::Audit::default()
                    })
                }
                other => panic!("unfinished {other}"),
            }
            result.record_evaluation();
            let policy = gate_policy(&config::Settings {
                fail_on_gaps: match gate {
                    "default" => None,
                    "fail_on_gaps" => Some(true),
                    "no_fail_on_gaps" => Some(false),
                    other => panic!("gate {other}"),
                },
                ignore_likely_equivalent: (ignore == "yes").then_some(true),
                ..config::Settings::default()
            });
            let code: u8 = code.parse().unwrap();
            if error == "none" {
                let (found, reason) = report_exit_with_reason(&result, policy);
                assert_eq!(found, code, "{reason}: {line}");
                result.record_gate(policy, found, reason);
                let gate = result.gate.as_ref().unwrap();
                assert_eq!(gate.exit_code, code);
                assert_eq!(gate.fail_on_gaps, policy.fail_on_gaps);
                assert_eq!(code == 2, reason == "gaps_found", "{reason}: {line}");
            }
            // The second member has the default gate, whatever the first one's is.
            let ran = report::Report {
                package: "second".into(),
                sites: 1,
                mutants_run: 1,
                mutants_killed: 1,
                ..report::Report::default()
            };
            let mut second = match second {
                "absent" => None,
                "clean" => Some(ran),
                "gaps" => Some(report::Report {
                    findings: report_with_survivor_count(1, 1).findings,
                    ..ran
                }),
                "none_executed" => Some(report::Report {
                    mutants_run: 0,
                    mutants_killed: 0,
                    unreached: vec![at()],
                    ..ran
                }),
                "unstable" => Some(report::Report {
                    unstable: vec![at()],
                    ..ran
                }),
                other => panic!("second member {other}"),
            };
            if let Some(second) = &mut second {
                second.record_evaluation();
            }
            let exit_for = |r: &report::Report| {
                let own = r.package != "second";
                report_exit(
                    r,
                    if own {
                        policy
                    } else {
                        report::GatePolicy::default()
                    },
                )
            };
            // A signal ends the run before its code is made up from the members.
            if signal == "none" {
                let workspace_code: u8 = workspace_code.parse().unwrap();
                let mut members = vec![result];
                let alone = workspace_exit(error != "none", &members, exit_for);
                assert_eq!(alone, code, "{line}");
                members.extend(second);
                for _ in 0..2 {
                    let found = workspace_exit(error != "none", &members, exit_for);
                    assert_eq!(found, workspace_code, "{line}");
                    members.reverse();
                }
            }
        }
        assert!(rows > 60, "the PICT table looks truncated: {rows} rows");
    }

    fn report_with_survivor_count(count: u128, listed: usize) -> report::Report {
        report::Report {
            package: "demo".into(),
            sites: 1,
            findings: vec![report::Finding::InputGap {
                at: report::Location {
                    file: "src/lib.rs".into(),
                    line: 1,
                    column: 5,
                    code: "len < cap".into(),
                    item: "fits".into(),
                    id: "input_gap|src/lib.rs|fits|len < cap|0".into(),
                    ..Default::default()
                },
                survivors: (1..=listed).map(|n| format!("`len < cap + {n}`")).collect(),
                survivor_count: count,
                add_tests: vec!["`len` equal to `cap`".into()],
                observed: None,
                tests: vec![],
                verified: true,
                likely_equivalent: None,
            }],
            ..report::Report::default()
        }
    }

    /// Every output of a report, for every size of `survivor_count`: none may fail, the
    /// JSON ones agree on the representation, and the ones for people give the exact total.
    #[test]
    fn survivor_count_pict_table() {
        // formal/pict/survivor_count_formats.pict, with its seed rows.
        let table = include_str!("../tests/data/survivor_count_formats.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(lines.next(), Some("format\tmagnitude\tscope\tlisted"));
        let mut rows = 0;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [format, magnitude, scope, listed] = cols[..] else {
                panic!("row: {line}");
            };
            let count: u128 = match magnitude {
                "one" => 1,
                "small" => 24,
                "u64_max" => u128::from(u64::MAX),
                "two_pow_64" => u128::from(u64::MAX) + 1,
                "u128_max" => u128::MAX,
                other => panic!("magnitude {other}"),
            };
            let listed = match listed {
                "none" => 0,
                "some" => 2,
                other => panic!("listed {other}"),
            };
            let workspace = match scope {
                "single" => false,
                "workspace" => true,
                other => panic!("scope {other}"),
            };
            let rep = report_with_survivor_count(count, listed);
            let reports = std::slice::from_ref(&rep);
            let expected = report::SurvivorCountFields::of(count);
            let more = count - listed as u128;
            let more_note = format!("(+{more} more)");

            // The finding as a consumer of each machine-readable output finds it.
            let check_json = |finding: &serde_json::Value| {
                assert_eq!(
                    finding["survivor_count"],
                    serde_json::json!(expected.number),
                    "row: {line}"
                );
                assert_eq!(
                    finding
                        .get("survivor_count_exact")
                        .and_then(serde_json::Value::as_str),
                    expected.exact.as_deref(),
                    "row: {line}"
                );
                assert_eq!(
                    report::SurvivorCountFields::read(finding),
                    Some(count),
                    "row: {line}"
                );
            };
            let parse = |text: &str| -> serde_json::Value {
                serde_json::from_str(text).unwrap_or_else(|err| panic!("row: {line}: {err}"))
            };
            match format {
                "text" => {
                    let text = report::render_text(&rep, false);
                    assert_eq!(text.contains(&more_note), more > 0, "row: {line}\n{text}");
                }
                "markdown" | "markdown_summary" => {
                    let compact = format == "markdown_summary";
                    let md = match (workspace, compact) {
                        (false, false) => report::render_markdown(&rep, false),
                        (false, true) => report::render_markdown_summary(&rep, false),
                        (true, false) => {
                            report::render_workspace_markdown(reports, &[], false, false)
                        }
                        (true, true) => {
                            report::render_workspace_markdown_summary(reports, &[], false, false)
                        }
                    };
                    assert_eq!(md.contains(&more_note), more > 0, "row: {line}\n{md}");
                }
                "json" => {
                    if workspace {
                        let doc = parse(&format!("{:#}", workspace_json(reports, &[], &[], false)));
                        check_json(&doc["packages"][0]["findings"][0]);
                    } else {
                        let doc = parse(&report_json_text(&rep));
                        check_json(&doc["findings"][0]);
                        // The two ways a single report becomes JSON hold the same.
                        assert_eq!(doc, report_json(&rep), "row: {line}");
                    }
                }
                "json_out" => {
                    let value = if workspace {
                        workspace_json(reports, &[], &[], false)
                    } else {
                        report_json(&rep)
                    };
                    let doc = parse(&serde_json::to_string_pretty(&value).unwrap());
                    let finding = if workspace {
                        &doc["packages"][0]["findings"][0]
                    } else {
                        &doc["findings"][0]
                    };
                    check_json(finding);
                }
                "jsonl" => {
                    let mut record = serde_json::json!({
                        "schema_version": report::SCHEMA_VERSION,
                        "package": rep.package,
                    });
                    record["report"] = report_json(&rep);
                    let doc = parse(&serde_json::to_string(&record).unwrap());
                    check_json(&doc["report"]["findings"][0]);
                }
                "workspace_json" => {
                    let doc = parse(&format!("{:#}", workspace_json(reports, &[], &[], false)));
                    check_json(&doc["packages"][0]["findings"][0]);
                }
                "sarif" => {
                    let doc = if workspace {
                        parse(&format!(
                            "{:#}",
                            report::workspace_sarif_interrupted(reports, &[], &[], false)
                        ))
                    } else {
                        parse(&report::render_sarif(&rep))
                    };
                    let props = &doc["runs"][0]["results"][0]["properties"];
                    assert_eq!(
                        props["survivorCount"],
                        serde_json::json!(expected.number),
                        "row: {line}"
                    );
                    assert_eq!(
                        props
                            .get("survivorCountExact")
                            .and_then(serde_json::Value::as_str),
                        expected.exact.as_deref(),
                        "row: {line}"
                    );
                }
                "explain_text" | "explain_json" => {
                    let findings = explain::parse_findings(&report_json_text(&rep)).unwrap();
                    let found = explain::resolve_finding(&findings, "src/lib.rs:1:5").unwrap();
                    if format == "explain_json" {
                        check_json(&parse(&explain::render_explanation_json(found)));
                    } else {
                        let text = explain::render_explanation_text(found);
                        if listed == 0 {
                            // Without a list there is no survivors block to total.
                            assert!(!text.contains("survivors ("), "row: {line}\n{text}");
                        } else if more > 0 {
                            assert!(
                                text.contains(&format!("survivors ({count} total, showing 2)"))
                                    && text.contains(&format!("(+{more} more)")),
                                "row: {line}\n{text}"
                            );
                        } else {
                            assert!(text.contains("survivors (2)"), "row: {line}\n{text}");
                        }
                    }
                }
                other => panic!("format {other}"),
            }
        }
        assert_eq!(rows, 51);
    }

    /// formal/pict/cli-finish.pict, with its seed rows: the decision every output path
    /// hands its `Ending` to. The exit code follows the README's order (interrupted > 1 >
    /// the reports' code), the resume hint follows the checkpoint that was in use, and
    /// `--emit-todos` is written only by a run that completed. The `path` column does not
    /// reach `decide`, which takes no path: how each path fills its `Ending` is checked
    /// through the binary instead (`report_outputs` and `interrupt_and_baseline_timeout`,
    /// for the failed run, the failed member, EPIPE under a signal and the member
    /// checkpoint).
    #[test]
    fn cli_finish_pict_table() {
        let table = include_str!("../tests/data/cli-finish.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(
            lines.next(),
            Some("path\tinterrupted\twrite_failure\trun_failure\temit_todos\tcheckpoint\tgate")
        );
        let mut rows = 0;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [
                path,
                interrupted,
                write_failure,
                run_failure,
                emit_todos,
                checkpoint,
                gate,
            ] = cols[..]
            else {
                panic!("row: {line}");
            };
            assert!(["single", "workspace", "jsonl"].contains(&path), "{line}");
            let interrupted = interrupted == "yes";
            let ending = Ending {
                interrupted,
                failed: run_failure != "none",
                write_failed: write_failure != "none",
                code: gate.parse().unwrap(),
                checkpoint: checkpoint != "off",
            };
            let emit_todos = emit_todos == "set";
            let (exit, todos) = decide(ending, emit_todos);
            let broken = run_failure != "none" || write_failure != "none";
            let expected_exit = if interrupted {
                Exit::Interrupted {
                    resume_hint: checkpoint != "off",
                }
            } else if broken {
                Exit::Code(1)
            } else {
                Exit::Code(ending.code)
            };
            let expected_todos = match (emit_todos, interrupted, broken) {
                (false, _, _) => Todos::NotRequested,
                (true, true, _) => Todos::SkipInterrupted,
                (true, false, true) => Todos::SkipFailed,
                (true, false, false) => Todos::Write,
            };
            assert_eq!((exit, todos), (expected_exit, expected_todos), "{line}");
        }
        assert!(rows >= 27, "only {rows} rows");
    }

    /// Two hard links to one file are one file, whatever their names.
    #[cfg(unix)]
    #[test]
    fn a_hard_link_to_the_baseline_is_the_baseline() {
        let dir = std::env::temp_dir().join(format!("tmt-overlap-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.json"), "{}").unwrap();
        std::fs::hard_link(dir.join("base.json"), dir.join("report.json")).unwrap();
        let named = |role, label: &str, path: &'static str| NamedFile {
            role,
            label: label.to_owned(),
            path: std::path::Path::new(path),
        };
        let refused = check_overlapping_files(
            &[
                named(FileRole::JsonOut, "--json-out", "report.json"),
                named(FileRole::Baseline, "--baseline", "base.json"),
            ],
            &dir,
        );
        assert!(refused.is_err(), "{refused:?}");
        std::fs::write(dir.join("other.json"), "{}").unwrap();
        assert!(
            check_overlapping_files(
                &[
                    named(FileRole::JsonOut, "--json-out", "other.json"),
                    named(FileRole::Baseline, "--baseline", "base.json"),
                ],
                &dir,
            )
            .is_ok()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two files that do not exist yet and whose names differ in letter case only are one
    /// file where the directory ignores case, and two where it does not: the report would
    /// otherwise be written over the baseline the run has just made.
    #[test]
    fn names_that_differ_in_case_only_are_one_file_where_the_directory_ignores_case() {
        use std::fs;
        let cwd = std::env::temp_dir().join(format!("tmt-overlap-case-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cwd);
        fs::create_dir_all(cwd.join("Shared")).unwrap();
        // What the volume does, found out with a file.
        fs::write(cwd.join("Shared/Probe"), "").unwrap();
        let ignores = cwd.join("Shared/probe").exists();
        fs::remove_file(cwd.join("Shared/Probe")).unwrap();
        let shared = fs::canonicalize(cwd.join("Shared")).unwrap();
        // Asked of the empty directory's own name, then of an entry in it.
        assert_eq!(directory_ignores_case(&shared), Some(ignores));
        // A name with other letters says nothing: the next entry is asked.
        fs::write(shared.join("0-s\u{131}n\u{131}f"), "").unwrap();
        fs::write(shared.join("Entry"), "").unwrap();
        // A link to the directory under its name in the other case is another entry.
        #[cfg(unix)]
        if !ignores {
            std::os::unix::fs::symlink(&shared, cwd.join("sHARED")).unwrap();
        }
        assert_eq!(directory_ignores_case(&shared), Some(ignores));
        fs::remove_file(shared.join("Entry")).unwrap();
        fs::remove_file(shared.join("0-s\u{131}n\u{131}f")).unwrap();
        let pair = |first: &str, second: &str| {
            check_overlapping_files(
                &[
                    NamedFile {
                        role: FileRole::WriteBaseline,
                        label: "--write-baseline".into(),
                        path: std::path::Path::new(first),
                    },
                    NamedFile {
                        role: FileRole::JsonOut,
                        label: "--json-out".into(),
                        path: std::path::Path::new(second),
                    },
                ],
                &cwd,
            )
        };
        assert_eq!(
            pair("Shared/Baseline.json", "Shared/baseline.json").is_err(),
            ignores
        );
        assert!(pair("Shared/baseline.json", "Shared/report.json").is_ok());
        assert!(pair("Shared/baseline.json", "Shared/baseline.json").is_err());
        let _ = fs::remove_dir_all(&cwd);
    }

    /// A report, stubs or a new baseline named as a checkpoint of the run or its key is
    /// refused, whatever way leads there; other files are not.
    #[test]
    fn an_output_over_the_checkpoint_of_the_work_directory_is_refused() {
        use std::fs;
        let cwd = std::env::temp_dir().join(format!("tmt-overlap-work-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cwd);
        fs::create_dir_all(cwd.join("work/member")).unwrap();
        fs::create_dir_all(cwd.join("elsewhere")).unwrap();
        let check = |role: FileRole, path: &str, kept: &str| {
            check_not_checkpoint_files(
                &[NamedFile {
                    role,
                    label: "--json-out".into(),
                    path: std::path::Path::new(path),
                }],
                &[PathBuf::from("other/checkpoint.jsonl"), PathBuf::from(kept)],
                &cwd,
            )
        };
        let member = "work/member/checkpoint.jsonl";
        let new = "new/work/checkpoint.jsonl";
        for (refused, kept) in [
            ("work/member/checkpoint.jsonl", member),
            ("work/member/checkpoint.key", member),
            ("elsewhere/../work/member/checkpoint.jsonl", member),
            // No directory yet.
            ("new/work/checkpoint.jsonl", new),
            ("./new/work/checkpoint.key", new),
            ("new/../new/work/checkpoint.jsonl", new),
            ("elsewhere/../new/work/checkpoint.jsonl", new),
            (
                "new/work/checkpoint.jsonl",
                "new/x/../work/checkpoint.jsonl",
            ),
        ] {
            let message = format!("{:#}", check(FileRole::JsonOut, refused, kept).unwrap_err());
            assert!(message.contains("keeps its checkpoint"), "{message}");
            for role in [FileRole::WriteBaseline, FileRole::EmitTodos] {
                assert!(check(role, refused, kept).is_err(), "{refused}");
            }
            // A baseline that is only read is no destination.
            assert!(
                check(FileRole::Baseline, refused, kept).is_ok(),
                "{refused}"
            );
        }
        for allowed in [
            "work/checkpoint.jsonl",
            "work/member/report.json",
            "work/member/reports/checkpoint.jsonl",
            "elsewhere/checkpoint.jsonl",
            "checkpoint.jsonl",
            "new/checkpoint.jsonl",
        ] {
            for kept in [member, new] {
                assert!(check(FileRole::JsonOut, allowed, kept).is_ok(), "{allowed}");
            }
        }
        #[cfg(unix)]
        {
            let link = |to: &str, at: &str| {
                std::os::unix::fs::symlink(cwd.join(to), cwd.join(at)).unwrap();
            };
            link("elsewhere", "work/linked");
            let kept = "work/linked/checkpoint.jsonl";
            assert!(check(FileRole::JsonOut, "elsewhere/checkpoint.jsonl", kept).is_err());
            assert!(check(FileRole::JsonOut, "elsewhere/checkpoint.key", kept).is_err());
            // `..` after a link is above what it leads to.
            let above = "work/linked/../new/checkpoint.jsonl";
            assert!(check(FileRole::JsonOut, "new/checkpoint.jsonl", above).is_err());
            assert!(check(FileRole::JsonOut, "work/new/checkpoint.jsonl", above).is_ok());
            // The same file under another name.
            fs::write(cwd.join(member), "").unwrap();
            fs::hard_link(cwd.join(member), cwd.join("alias")).unwrap();
            assert!(check(FileRole::WriteBaseline, "alias", member).is_err());
        }
        let _ = fs::remove_dir_all(&cwd);
    }

    /// Two names are compared only when they are in one directory and differ; where
    /// nothing tells whether the directory ignores case, they are taken for one file.
    #[test]
    fn only_names_in_one_directory_that_differ_in_case_are_compared() {
        assert_eq!(
            differ_in_case_only(std::path::Path::new("/A"), std::path::Path::new("/a")),
            directory_ignores_case(std::path::Path::new("/")).unwrap_or(true)
        );
        assert!(!differ_in_case_only(
            std::path::Path::new("/a"),
            std::path::Path::new("/a")
        ));
        assert!(!differ_in_case_only(
            std::path::Path::new("/a"),
            std::path::Path::new("/b")
        ));
    }

    /// formal/pict/output-overlap.pict, with its seed rows: two files a run uses at its
    /// end, by role, how their paths relate and where a baseline comes from.
    #[test]
    fn output_overlap_pict_table() {
        use std::fs;
        let table = include_str!("../tests/data/output-overlap.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(
            lines.next(),
            Some("first\tsecond\trelation\tbaseline_source")
        );
        let base = std::env::temp_dir().join(format!("tmt-overlap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let role = |name: &str| match name {
            "json_out" => FileRole::JsonOut,
            "emit_todos" => FileRole::EmitTodos,
            "write_baseline" => FileRole::WriteBaseline,
            "baseline" => FileRole::Baseline,
            other => panic!("role {other}"),
        };
        let mut rows = 0;
        for (idx, line) in lines.filter(|line| !line.trim().is_empty()).enumerate() {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [first, second, relation, source] = cols[..] else {
                panic!("row: {line}");
            };
            let cwd = base.join(format!("row-{idx}"));
            fs::create_dir_all(cwd.join("shared")).unwrap();
            let first_path = PathBuf::from("shared/out.file");
            let second_path = match relation {
                "same_spelling" => first_path.clone(),
                "through_dot_dot" => PathBuf::from("shared/../shared/out.file"),
                "through_symlinked_dir" => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink("shared", cwd.join("link")).unwrap();
                    #[cfg(not(unix))]
                    continue;
                    #[allow(unreachable_code)]
                    PathBuf::from("link/out.file")
                }
                "different_file" => PathBuf::from("shared/other.file"),
                other => panic!("relation {other}"),
            };
            // A baseline from tmt.toml arrives absolute (resolved against the file's
            // directory); one from the command line as given. Of two baselines, the
            // first is the top-level one and the second a member's.
            let both_baselines = first == "baseline" && second == "baseline";
            let spell = |role_name: &str, path: PathBuf, is_second: bool| -> (String, PathBuf) {
                if role_name != "baseline" {
                    return (format!("--{}", role_name.replace('_', "-")), path);
                }
                let source = if both_baselines {
                    if is_second {
                        "config_package"
                    } else {
                        "config_top"
                    }
                } else {
                    source
                };
                match source {
                    "cli" => ("--baseline".to_owned(), path),
                    "config_top" => ("`baseline` in tmt.toml".to_owned(), cwd.join(path)),
                    "config_package" => (
                        "`baseline` of `[package.member]` in tmt.toml".to_owned(),
                        cwd.join(path),
                    ),
                    other => panic!("source {other}"),
                }
            };
            let (first_label, first_full) = spell(first, first_path, false);
            let (second_label, second_full) = spell(second, second_path, true);
            let files = [
                NamedFile {
                    role: role(first),
                    label: first_label.clone(),
                    path: &first_full,
                },
                NamedFile {
                    role: role(second),
                    label: second_label.clone(),
                    path: &second_full,
                },
            ];
            let one_file = relation != "different_file";
            let pair = [role(first), role(second)];
            let allowed = pair.contains(&FileRole::Baseline)
                && pair
                    .iter()
                    .all(|r| matches!(r, FileRole::Baseline | FileRole::WriteBaseline));
            let verdict = check_overlapping_files(&files, &cwd);
            if one_file && !allowed {
                let message = format!("{:#}", verdict.expect_err(line));
                assert!(
                    message.contains(&first_label) && message.contains(&second_label),
                    "row {idx} ({line}): {message}"
                );
            } else {
                assert!(verdict.is_ok(), "row {idx} ({line}): {verdict:?}");
            }
        }
        assert!(rows >= 8, "only {rows} rows");
        let _ = fs::remove_dir_all(&base);
    }

    /// The order does not matter, and a file that is in the list three times is
    /// refused for the pair that cannot share it.
    #[test]
    fn overlapping_files_are_found_among_more_than_two() {
        let cwd = std::env::temp_dir();
        let base = std::path::Path::new("tmt-overlap-many.json");
        let other = std::path::Path::new("tmt-overlap-other.json");
        let named = |role, label: &str, path| NamedFile {
            role,
            label: label.to_owned(),
            path,
        };
        assert!(
            check_overlapping_files(
                &[
                    named(FileRole::Baseline, "--baseline", base),
                    named(FileRole::WriteBaseline, "--write-baseline", base),
                    named(FileRole::JsonOut, "--json-out", other),
                ],
                &cwd
            )
            .is_ok()
        );
        let refused = check_overlapping_files(
            &[
                named(FileRole::Baseline, "--baseline", base),
                named(FileRole::WriteBaseline, "--write-baseline", base),
                named(FileRole::JsonOut, "--json-out", base),
            ],
            &cwd,
        )
        .unwrap_err();
        assert!(format!("{refused:#}").contains("--json-out"), "{refused:#}");
    }

    #[test]
    fn report_destinations_pict_table() {
        use std::fs;
        // formal/pict/report_destinations.pict, with its seed rows.
        let table = include_str!("../tests/data/report_destinations.pict.tsv");
        let mut lines = table.lines();
        assert_eq!(lines.next(), Some("flag\tstate\tspelling\tother_flag"));
        let base = std::env::temp_dir().join(format!("tmt-destinations-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        // Whoever may write anywhere (root in a container) cannot be refused by a mode.
        let modes_hold = {
            let dir = base.join("modes");
            fs::create_dir_all(&dir).unwrap();
            set_read_only(&dir, true);
            let refused = fs::write(dir.join("x"), "").is_err();
            set_read_only(&dir, false);
            refused
        };
        let mut rows = 0;
        for (idx, line) in lines.filter(|line| !line.trim().is_empty()).enumerate() {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let [flag, state, spelling, other_flag] = cols[..] else {
                panic!("row: {line}");
            };
            let root = base.join(format!("row-{idx}"));
            // `dir` is the directory the file would be created in.
            let (cwd, given, dir) = match spelling {
                "bare_relative" => (
                    root.join("here"),
                    PathBuf::from("out.file"),
                    root.join("here"),
                ),
                "nested_relative" => (
                    root.clone(),
                    PathBuf::from("sub/out.file"),
                    root.join("sub"),
                ),
                "absolute" => (
                    root.join("unrelated"),
                    root.join("sub/out.file"),
                    root.join("sub"),
                ),
                other => panic!("spelling {other}"),
            };
            fs::create_dir_all(&root).unwrap();
            if spelling == "absolute" {
                fs::create_dir_all(&cwd).unwrap();
            }
            let target = dir.join("out.file");
            let elsewhere = root.join("kept.txt");
            fs::write(&elsewhere, "kept").unwrap();
            match state {
                "parent_missing" => {}
                "parent_is_file" => fs::write(&dir, "a file").unwrap(),
                _ => fs::create_dir_all(&dir).unwrap(),
            }
            match state {
                "absent" | "parent_missing" | "parent_is_file" | "parent_read_only" => {}
                "regular_file" => fs::write(&target, "before").unwrap(),
                "directory" => fs::create_dir_all(&target).unwrap(),
                #[cfg(unix)]
                "symlink_to_file" => std::os::unix::fs::symlink(&elsewhere, &target).unwrap(),
                #[cfg(unix)]
                "dangling_symlink" => {
                    std::os::unix::fs::symlink(root.join("nowhere"), &target).unwrap()
                }
                #[cfg(not(unix))]
                "symlink_to_file" | "dangling_symlink" => continue,
                other => panic!("state {other}"),
            }
            if state == "parent_read_only" {
                if !modes_hold {
                    continue;
                }
                set_read_only(&dir, true);
            }
            let listing = |dir: &std::path::Path| -> Vec<std::ffi::OsString> {
                let mut names: Vec<_> = fs::read_dir(dir)
                    .map(|entries| entries.map(|e| e.unwrap().file_name()).collect())
                    .unwrap_or_default();
                names.sort();
                names
            };
            let before = listing(&dir);

            // The other flag, where given, points at a file that can be written.
            let other_dir = root.join("other");
            fs::create_dir_all(&other_dir).unwrap();
            let other = (other_flag == "valid").then(|| other_dir.join("other.file"));
            let (emit_todos, json_out) = match flag {
                "emit_todos" => (Some(given.as_path()), other.as_deref()),
                "json_out" => (other.as_deref(), Some(given.as_path())),
                other => panic!("flag {other}"),
            };
            let outcome =
                check_destinations(emit_todos, json_out, &cwd).map_err(|err| format!("{err:#}"));

            let name = if flag == "emit_todos" {
                "--emit-todos"
            } else {
                "--json-out"
            };
            let expected: Result<(), &str> = match (state, flag) {
                ("absent", _) | ("regular_file", "json_out") => Ok(()),
                (
                    "regular_file" | "symlink_to_file" | "dangling_symlink" | "directory",
                    "emit_todos",
                ) => Err("refusing to overwrite existing path"),
                ("symlink_to_file" | "dangling_symlink", _) => Err("through symlink"),
                ("directory", _) => Err("is a directory"),
                ("parent_missing", _) => Err("does not exist"),
                ("parent_is_file", _) => Err("is not a directory"),
                ("parent_read_only", _) => Err("is not writable"),
                other => panic!("no expectation for {other:?}"),
            };
            match (&outcome, expected) {
                (Ok(()), Ok(())) => {}
                (Err(message), Err(part)) => assert!(
                    message.contains(part) && message.contains(name),
                    "row: {line}: {message}"
                ),
                _ => panic!("row: {line}: expected {expected:?}, got {outcome:?}"),
            }
            // Checking leaves everything as it was.
            if state == "parent_read_only" {
                set_read_only(&dir, false);
            }
            assert_eq!(listing(&dir), before, "row: {line}");
            assert_eq!(
                listing(&other_dir),
                Vec::<std::ffi::OsString>::new(),
                "row: {line}"
            );
            assert_eq!(
                fs::read_to_string(&elsewhere).unwrap(),
                "kept",
                "row: {line}"
            );
            if state == "regular_file" {
                assert_eq!(
                    fs::read_to_string(&target).unwrap(),
                    "before",
                    "row: {line}"
                );
            }
        }
        assert_eq!(rows, 26);
        let _ = fs::remove_dir_all(&base);
    }

    fn set_read_only(dir: &std::path::Path, read_only: bool) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if read_only { 0o555 } else { 0o755 };
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        {
            let _ = (dir, read_only);
        }
    }

    #[test]
    fn one_file_cannot_be_both_destinations() {
        let dir = std::env::temp_dir().join(format!("tmt-same-destination-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new("out.file");
        let message = format!(
            "{:#}",
            check_destinations(Some(path), Some(path), &dir).unwrap_err()
        );
        assert!(message.contains("name the same file"), "{message}");
        assert!(check_destinations(None, None, &dir).is_ok());
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two spellings of one file are one file: through `..`, `.`, a symlinked directory,
    /// or an absolute path, whichever flag is given which.
    #[test]
    fn one_file_spelt_two_ways_cannot_be_both_destinations() {
        use std::path::Path;
        let dir =
            std::env::temp_dir().join(format!("tmt-aliased-destination-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("real")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let absolute = dir.join("out");
        let mut pairs: Vec<(&Path, &Path)> = vec![
            (Path::new("sub/../out"), Path::new("out")),
            (Path::new("./out"), Path::new("out")),
            (Path::new("sub/./../out"), Path::new("./out")),
            (absolute.as_path(), Path::new("out")),
        ];
        if cfg!(unix) {
            pairs.push((Path::new("link/out"), Path::new("real/out")));
            pairs.push((Path::new("link/../real/out"), Path::new("real/out")));
        }
        for (one, other) in pairs {
            for (todos, json) in [(one, other), (other, one)] {
                let outcome = check_destinations(Some(todos), Some(json), &dir);
                let message = format!("{:#}", outcome.expect_err(&format!("{todos:?} {json:?}")));
                assert!(
                    message.contains("name the same file"),
                    "{todos:?} {json:?}: {message}"
                );
            }
        }
        // Different files in one directory, reached through a symlink or not, are fine.
        assert!(
            check_destinations(Some(Path::new("sub/../a")), Some(Path::new("b")), &dir).is_ok()
        );
        #[cfg(unix)]
        assert!(
            check_destinations(Some(Path::new("link/a")), Some(Path::new("real/b")), &dir).is_ok()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file that tries a directory is removed again, or the run is refused, naming
    /// the file that is left.
    #[test]
    fn a_probe_that_cannot_be_removed_is_an_error_naming_it() {
        let dir = std::env::temp_dir().join(format!("tmt-probe-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new("out.json");
        let refused = |_: &std::path::Path| Err(std::io::Error::other("not permitted"));
        let message = format!(
            "{:#}",
            try_directory("--json-out", path, &dir, refused).unwrap_err()
        );
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].starts_with(".tmt-write-check-"), "{left:?}");
        assert!(
            message.contains("--json-out out.json")
                && message.contains(&left[0])
                && message.contains("not permitted"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // A directory where files can be created but not removed (append-only).
        #[cfg(target_os = "macos")]
        {
            let dir = std::env::temp_dir().join(format!("tmt-probe-append-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let chflags = |flag: &str| {
                std::process::Command::new("chflags")
                    .arg(flag)
                    .arg(&dir)
                    .status()
                    .is_ok_and(|status| status.success())
            };
            if chflags("uappnd") {
                let outcome = check_destinations(None, Some(path), &dir);
                chflags("nouappnd");
                let message = format!("{:#}", outcome.unwrap_err());
                assert!(message.contains(".tmt-write-check-"), "{message}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// The JSON file is opened without following a symlink, in the same call that
    /// creates or truncates it: nothing is checked first and then opened.
    #[cfg(unix)]
    #[test]
    fn json_out_is_never_written_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("tmt-json-out-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("elsewhere.txt");
        std::fs::write(&target, "kept").unwrap();
        let link = dir.join("out.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let value = serde_json::json!({"a": 1});
        let message = format!("{:#}", write_json_out(&link, &value).unwrap_err());
        assert!(message.contains("through symlink"), "{message}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
        // A plain file is created, then replaced.
        let plain = dir.join("plain.json");
        write_json_out(&plain, &value).unwrap();
        write_json_out(&plain, &serde_json::json!({"b": 2})).unwrap();
        assert_eq!(
            std::fs::read_to_string(&plain).unwrap(),
            "{\n  \"b\": 2\n}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
