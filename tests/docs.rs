//! The documents a release ships agree with the code: the changelog has the current
//! version, the README names every option the command line accepts, and the list of
//! formal models names every model in the tree.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use common::OutputWithinLimit;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The long options a help text lists, as `--name`.
fn long_options(help: &str) -> BTreeSet<String> {
    let mut options = BTreeSet::new();
    for line in help.lines() {
        // An option is introduced at the start of a line, after an optional short form:
        // `  -j, --jobs <N>` or `      --rebuild`. Options named in running text are not
        // definitions.
        let line = line.trim_start();
        let line = match line.strip_prefix('-') {
            Some(rest) if !rest.starts_with('-') => match rest.split_once(", ") {
                Some((_, long)) => long,
                None => continue,
            },
            Some(_) => line,
            None => continue,
        };
        let Some(name) = line.strip_prefix("--") else {
            continue;
        };
        let name: String = name
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if !name.is_empty() {
            options.insert(format!("--{name}"));
        }
    }
    options
}

fn help(arguments: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-tmt"))
        .args(arguments)
        .output_within_limit()
        .expect("cargo-tmt runs");
    assert!(output.status.success(), "{arguments:?} failed");
    String::from_utf8(output.stdout).expect("help is UTF-8")
}

/// Whether `text` names `option` as a whole word: `--test` is not named by `--test-filter`.
fn names_option(text: &str, option: &str) -> bool {
    text.match_indices(option).any(|(at, _)| {
        text[at + option.len()..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-'))
    })
}

#[test]
fn the_option_parser_reads_definitions_and_not_running_text() {
    let help = "Options:\n  -j, --jobs <N>  Workers (see --baseline-jobs)\n      --rebuild   Build\n  -h, --help\n";
    assert_eq!(
        long_options(help).into_iter().collect::<Vec<_>>(),
        ["--help", "--jobs", "--rebuild"]
    );
    assert!(names_option("use `--test <NAME>`", "--test"));
    assert!(!names_option("use `--test-filter`", "--test"));
}

#[test]
fn the_changelog_has_a_section_for_this_version() {
    let heading = format!("## [{}] - ", env!("CARGO_PKG_VERSION"));
    let changelog = read("CHANGELOG.md");
    let section = changelog
        .lines()
        .find(|line| line.starts_with(&heading))
        .unwrap_or_else(|| panic!("CHANGELOG.md has no `{heading}YYYY-MM-DD` section"));
    let date = &section[heading.len()..];
    assert!(
        date.len() == 10 && date.chars().all(|c| c.is_ascii_digit() || c == '-'),
        "the section of this version is dated: {section}"
    );
}

#[test]
fn the_readme_names_every_command_line_option() {
    let readme = read("README.md");
    let mut options = long_options(&help(&["tmt", "--help"]));
    options.extend(long_options(&help(&["tmt", "explain", "--help"])));
    assert!(
        options.contains("--rebuild"),
        "the help was read: {options:?}"
    );
    let missing: Vec<&String> = options
        .iter()
        .filter(|option| !names_option(&readme, option))
        .collect();
    assert!(
        missing.is_empty(),
        "README.md does not mention these options: {missing:?}"
    );
}

#[test]
fn the_list_of_formal_models_names_every_model() {
    let list = read("formal/README.md");
    let mut missing = Vec::new();
    for (directory, extension) in [
        ("formal/tla", "tla"),
        ("formal/pict", "pict"),
        ("formal/lean", "lean"),
    ] {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join(directory);
        for entry in std::fs::read_dir(&directory).expect("the directory of models is readable") {
            let path = entry.expect("a directory entry").path();
            if path.extension().is_some_and(|e| e == extension) {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if !list.contains(&format!("`{name}`")) {
                    missing.push(name);
                }
            }
        }
    }
    missing.sort();
    assert!(
        missing.is_empty(),
        "formal/README.md does not list these models: {missing:?}"
    );
}
