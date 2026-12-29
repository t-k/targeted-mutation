use crate::instrument::LiteralSide;

use super::*;

#[test]
fn recheck_workers_reserve_two_cores_per_parallel_retry() {
    for (n, expected) in [
        (1, 1),
        (2, 1),
        (3, 1),
        (4, 2),
        (5, 2),
        (6, 3),
        (7, 3),
        (8, 4),
        (16, 4),
    ] {
        assert_eq!(recheck_workers_for(n, 16), expected);
        assert_eq!(recheck_workers_for(16, n), expected);
        assert_eq!(recheck_workers_for(n, n), expected);
    }
}

#[test]
fn profile_debug_defaults_respect_each_explicit_setting() {
    let dev = "CARGO_PROFILE_DEV_DEBUG";
    let test = "CARGO_PROFILE_TEST_DEBUG";
    for configured in [vec![], vec![dev], vec![test], vec![dev, test]] {
        let env = profile_env_with(None, |key| configured.contains(&key));
        for key in [dev, test] {
            let value = env
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, v)| v.as_str());
            assert_eq!(
                value,
                (!configured.contains(&key)).then_some("line-tables-only")
            );
        }
    }
}

#[test]
fn profile_debug_respects_workspace_files() {
    let root = scratch("profile-debug");
    fs::create_dir_all(root.join(".cargo")).unwrap();
    for file in ["Cargo.toml", ".cargo/config.toml"] {
        for (profile, value) in [("dev", "0"), ("dev", "2"), ("test", "false")] {
            fs::write(
                root.join(file),
                format!("[profile.{profile}]\ndebug = {value}"),
            )
            .unwrap();
            let env = profile_env_for(Some(1), &root);
            for (name, key) in [
                ("dev", "CARGO_PROFILE_DEV_DEBUG"),
                ("test", "CARGO_PROFILE_TEST_DEBUG"),
            ] {
                assert_eq!(
                    env.iter().any(|(k, _)| *k == key),
                    name != profile && std::env::var_os(key).is_none(),
                    "{file} {profile} {value} {key}"
                );
            }
            fs::remove_file(root.join(file)).unwrap();
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_target_is_selected_by_the_first_of_its_kinds() {
    let target = |kinds: &[&str]| Target {
        name: "tool".to_string(),
        kind: kinds.iter().map(|kind| kind.to_string()).collect(),
        src_path: PathBuf::from("src/lib.rs"),
        edition: "2021".to_string(),
        test: true,
        doctest: false,
        required_features: vec![],
    };
    assert_eq!(
        target(&["lib", "example"]).test_build_arg(),
        Some(("--lib", None))
    );
    assert_eq!(
        target(&["example", "lib"]).test_build_arg(),
        Some(("--example", Some("tool")))
    );
    assert_eq!(target(&[]).test_build_arg(), None);
}

#[test]
fn code_is_left_out_only_where_every_build_leaves_it_out() {
    // One build with the feature and one without: what asks for it and what asks
    // for its absence are each built by one of them.
    let with = vec![(10, 20)];
    let without = vec![(30, 40)];
    assert_eq!(left_out_of_all(&[with.clone(), without.clone()]), []);
    assert_eq!(left_out_of_all(&[with.clone(), with.clone()]), [(10, 20)]);
    assert_eq!(left_out_of_all(std::slice::from_ref(&with)), [(10, 20)]);
    // An item one build leaves out inside a module the other leaves out.
    assert_eq!(
        left_out_of_all(&[vec![(0, 50)], vec![(10, 20)]]),
        [(10, 20)]
    );
    assert_eq!(
        left_out_of_all(&[vec![(0, 50), (60, 70)], vec![(10, 20), (60, 70)]]),
        [(10, 20), (60, 70)]
    );
    assert_eq!(left_out_of_all(&[]), []);
    assert_eq!(left_out_of_all(&[vec![], with]), []);
}

/// Only what every target of a file is known not to have read is said to be left out: a
/// target that was not built, or whose dependency list is missing, may have it.
#[test]
fn a_file_is_left_out_only_if_each_of_its_targets_says_so() {
    let copy = std::env::temp_dir().join(format!("tmt-left-out-{}", std::process::id()));
    let deps = copy.join("target/debug/deps");
    fs::create_dir_all(&deps).unwrap();
    let (lib, bin) = (copy.join("src/lib.rs"), copy.join("src/main.rs"));
    let (read, unread) = (copy.join("src/read.rs"), copy.join("src/off.rs"));
    fs::create_dir_all(copy.join("src")).unwrap();
    for file in [&lib, &bin, &read, &unread] {
        fs::write(file, "").unwrap();
    }
    let artifact = |name: &str| deps.join(format!("{name}-0123456789abcdef"));
    for (name, root) in [("lib", &lib), ("bin", &bin)] {
        fs::write(artifact(name), name).unwrap();
        fs::write(
            artifact(name).with_extension("d"),
            // As rustc writes it: an empty rule for each file that it read.
            format!("{}:\n{}:\n", root.display(), read.display()),
        )
        .unwrap();
    }
    let source = |path: &Path, owners: &[&PathBuf]| {
        let owners: BTreeSet<PathBuf> = owners.iter().map(|root| root.to_path_buf()).collect();
        SourceFile {
            display: path.display().to_string(),
            path: path.to_path_buf(),
            compiled_by: owners.clone(),
            owners,
            lines: scope::LineIndex::new(""),
            original: String::new(),
            places: vec![],
            sites: vec![],
            rebuild_sites: vec![],
            rendered: None,
        }
    };
    let certain = |artifacts: &[(PathBuf, Vec<PathBuf>)], file: &Path, owners: &[&PathBuf]| {
        let reported = Reported {
            features: true,
            debug_assertions: true,
            target: None,
        };
        let built = BuiltSources::from_artifacts(artifacts, &[], &reported, &copy);
        LeftOut::of(&built).is_certain(&source(file, owners), (0, 0))
    };
    let of_lib = (lib.clone(), vec![artifact("lib")]);
    let of_bin = (bin.clone(), vec![artifact("bin")]);
    // Of the same root, a second compilation that did not leave its list.
    let without_list = (lib.clone(), vec![deps.join("lib-fedcba9876543210")]);
    for (artifacts, file, owners, expected) in [
        (vec![of_lib.clone()], &unread, vec![&lib], true),
        (vec![of_lib.clone()], &read, vec![&lib], false),
        (vec![of_lib.clone()], &unread, vec![&lib, &bin], false),
        (
            vec![of_lib.clone(), of_bin],
            &unread,
            vec![&lib, &bin],
            true,
        ),
        (
            vec![of_lib, without_list.clone()],
            &unread,
            vec![&lib],
            false,
        ),
        (vec![without_list], &unread, vec![&lib], false),
        (vec![], &unread, vec![&lib], false),
        (vec![], &unread, vec![], false),
    ] {
        assert_eq!(
            certain(&artifacts, file, &owners),
            expected,
            "{artifacts:?} {file:?} {owners:?}"
        );
    }
    // Code under a `cfg` that is off in the one target known to compile the file: another
    // may compile it with the feature, and a test may take the file in by its path.
    let text = "#[cfg(feature = \"extra\")]\nfn off() {}\n";
    let reported = Reported {
        features: true,
        debug_assertions: true,
        target: None,
    };
    let features = [(lib.clone(), vec![], Some(true))];
    let of_lib = (lib.clone(), vec![artifact("lib")]);
    let bin_without_list = (bin.clone(), vec![deps.join("bin-fedcba9876543210")]);
    for (artifacts, owners, consumers, expected) in [
        (vec![of_lib.clone()], vec![&lib], vec![], true),
        (
            vec![of_lib.clone(), bin_without_list.clone()],
            vec![&lib, &bin],
            vec![],
            false,
        ),
        (
            vec![of_lib.clone(), bin_without_list],
            vec![&lib],
            vec![&bin],
            false,
        ),
        (vec![of_lib], vec![&lib], vec![&bin], false),
    ] {
        let built = BuiltSources::from_artifacts(&artifacts, &features, &reported, &copy);
        let mut file = source(&read, &owners);
        file.original = text.to_string();
        file.compiled_by.extend(consumers.into_iter().cloned());
        let range = (text.find("fn").unwrap(), text.len() - 1);
        let left_out = LeftOut::of(&built);
        let told = format!("{artifacts:?} {owners:?}");
        assert_eq!(left_out.is_certain(&file, range), expected, "{told}");
        // A mutant of it is only passed over if no build can have it: a target that was
        // not built has none.
        let may_be_read = artifacts.len() > 1;
        assert_eq!(left_out.has_no_mutant(&file, range), !may_be_read, "{told}");
    }
    // Read by a target that nothing in the source leads from: a macro may do that.
    fs::write(
        artifact("macro").with_extension("d"),
        format!("{}:\n{}:\n", bin.display(), unread.display()),
    )
    .unwrap();
    let of_lib = (lib.clone(), vec![artifact("lib")]);
    let of_macro = (bin.clone(), vec![artifact("macro")]);
    assert!(!certain(&[of_lib.clone(), of_macro], &unread, &[&lib]));
    // One that has no part in the file, and whose list is not found (an example), does not
    // keep the others from being believed.
    let silent = (bin.clone(), vec![deps.join("bin-fedcba9876543210")]);
    assert!(certain(&[of_lib, silent], &unread, &[&lib]));
    fs::remove_dir_all(&copy).unwrap();
}

#[test]
fn a_configuration_that_passes_a_feature_to_the_compiler_is_seen() {
    let dir = scratch("config-feature");
    let inner = dir.join("a/b");
    fs::create_dir_all(&inner).unwrap();
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    let asks = |home: &Path| configuration_names_a_feature(&inner, Some(home.to_path_buf()));
    assert!(!asks(&home));
    // In a directory above the build, in either file name, and in cargo's home.
    for (place, name) in [
        (dir.join("a/.cargo"), "config.toml"),
        (dir.join(".cargo"), "config"),
    ] {
        fs::create_dir_all(&place).unwrap();
        fs::write(
            place.join(name),
            "[build]\nrustflags = [\"--cfg\", 'feature=\"extra\"']\n",
        )
        .unwrap();
        assert!(asks(&home), "{name}");
        fs::remove_dir_all(&place).unwrap();
    }
    fs::write(
        home.join("config.toml"),
        "[build]\nrustflags = \"--cfg feature=\\\"x\\\"\"\n",
    )
    .unwrap();
    assert!(asks(&home));
    // A target table and a flag that names no feature are not that.
    fs::write(
        home.join("config.toml"),
        "[target.'cfg(unix)']\nrustflags = [\"-C\", \"target-feature=+crt-static\"]\n",
    )
    .unwrap();
    assert!(!asks(&home));
}

/// Cargo reads the files that `include` names, and those that they name.
#[test]
fn what_a_configuration_includes_is_part_of_it() {
    let dir = scratch("config-include");
    let (inner, home) = (dir.join("a/b"), dir.join("home"));
    fs::create_dir_all(&inner).unwrap();
    fs::create_dir_all(home.join("more")).unwrap();
    fs::create_dir_all(dir.join("a/.cargo")).unwrap();
    let feature = "[build]\nrustflags = [\"--cfg\", 'feature=\"extra\"']\n";
    let target = "[build]\nrustflags = [\"--cfg\", 'target_os=\"other\"']\n";
    let neither = "[build]\nrustflags = [\"-Dwarnings\"]\n";
    for place in [dir.join("a/.cargo"), home.clone()] {
        fs::create_dir_all(place.join("more")).unwrap();
        for include in [
            "include = \"more/flags.toml\"\n",
            "include = [\"more/flags.toml\"]\n",
            "include = [{ path = \"more/flags.toml\", optional = true }]\n",
            "[[include]]\npath = \"more/flags.toml\"\n",
            // By way of another file, whose directory the path starts from.
            "include = [\"more/next.toml\"]\n",
        ] {
            fs::write(place.join("config.toml"), include).unwrap();
            fs::write(place.join("more/next.toml"), "include = [\"flags.toml\"]\n").unwrap();
            for (flags, names_feature, names_target) in [
                (feature, true, false),
                (target, false, true),
                (neither, false, false),
            ] {
                fs::write(place.join("more/flags.toml"), flags).unwrap();
                assert_eq!(
                    configuration_names_a_feature(&inner, Some(home.clone())),
                    names_feature,
                    "{include}{flags}"
                );
                assert_eq!(
                    configured_flags_name(&inner, Some(home.clone()), adds_target_cfg),
                    names_target,
                    "{include}{flags}"
                );
            }
        }
        // A file that is not there, and one that includes itself, are cargo's to report.
        fs::write(
            place.join("config.toml"),
            "include = [\"missing.toml\", \"config.toml\"]\n",
        )
        .unwrap();
        assert!(!configuration_names_a_feature(&inner, Some(home.clone())));
        fs::remove_file(place.join("config.toml")).unwrap();
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn flags_that_may_name_a_feature_make_the_features_unknown() {
    let flag = |text: &str| Some(std::ffi::OsString::from(text));
    assert!(features_from_flags([flag("--cfg feature=\"extra\"")]));
    assert!(features_from_flags([
        None,
        flag("-C opt-level=1\u{1f}--cfg\u{1f}feature=\"x\"")
    ]));
    assert!(!features_from_flags([flag("-C debuginfo=0"), None]));
    assert!(!features_from_flags([flag(
        "-C target-feature=+crt-static"
    )]));
    assert!(!features_from_flags([flag(
        "--cfg tokio_unstable -C target-feature=+avx2"
    )]));
    assert!(features_from_flags([flag(
        "-C target-feature=+avx2 --cfg feature=\"x\""
    )]));
    assert!(!features_from_flags([None, None, None]));
}
use crate::trace::UNKNOWN_TEST;

#[test]
fn explicit_timeout_conflict_matches_the_coverage_table() {
    for row in include_str!("../../tests/data/timeout-baseline.pict.tsv")
        .lines()
        .skip(1)
    {
        let columns: Vec<_> = row.split('\t').collect();
        let &[limit, baseline, selection] = columns.as_slice() else {
            panic!("invalid PICT row: {row}");
        };
        let timeout = (limit == "explicit").then_some(Duration::from_secs(1));
        let measured = Duration::from_millis(match baseline {
            "below" => 999,
            "equal" => 1_000,
            "above" => 1_001,
            _ => panic!("invalid baseline: {baseline}"),
        });
        let selected_count = match selection {
            "full" => None,
            "all-names" => Some(2),
            "filtered" => Some(1),
            _ => panic!("invalid selection: {selection}"),
        };
        let expected = limit == "explicit" && baseline != "below" && selection != "filtered";
        assert_eq!(
            explicit_timeout_conflict(timeout, measured, selected_count, 2).is_some(),
            expected,
            "{row}"
        );
    }
}

#[test]
fn campaign_phase_combinations() {
    let rows = include_str!("../../tests/data/campaign-phases.pict.tsv");
    for line in rows.lines().skip(1) {
        let columns: Vec<_> = line.split('\t').collect();
        let &[baselines, workers, policy, verdict, other] = columns.as_slice() else {
            panic!("invalid PICT row: {line}");
        };
        let count = |value| match value {
            "one" => 1,
            "two" => 2,
            "four" => 4,
            _ => panic!("invalid count: {value}"),
        };
        let ready = std::sync::Barrier::new(count(baselines));
        let baselines = run_pool(2, count(baselines), |index| {
            ready.wait();
            Ok(index)
        })
        .unwrap();
        assert_eq!(baselines, [0, 1]);

        let serial = policy == "serial";
        let workers = count(workers);
        let confirming = std::sync::Mutex::new(vec![]);
        let results = evaluate_jobs(
            2,
            workers,
            serial,
            false,
            "test",
            None,
            &|index, attempt: Attempt| {
                if attempt.confirming {
                    confirming.lock().unwrap().push((index, attempt.sharing));
                }
                let first = attempt.sharing > 1 && !attempt.confirming;
                let time_out = match if index == 0 { verdict } else { other } {
                    "pass" => false,
                    // Computes for ever, or waits for ever.
                    "endless" | "asleep" => true,
                    // Waits for what another mutant holds.
                    "blocked" => attempt.sharing > 1,
                    // Computes for longer than the short limit of a first run.
                    "slow" | "unable" => first,
                    other => panic!("invalid result: {other}"),
                };
                let unable = index == 0 && verdict == "unable" && !first;
                Ok(JobResult {
                    external_kill: false,
                    first_pass_timeout: false,
                    unconfirmed_timeout: false,
                    survived: (!time_out && !unable).then(|| vec![index.to_string()]),
                    timed_out: time_out,
                    unable,
                    spent: time_out
                        && (index == 1 || matches!(verdict, "endless" | "slow" | "unable")),
                })
            },
        )
        .unwrap();
        assert_eq!(
            results[1].survived.is_some(),
            other == "pass",
            "{line}: {:?}",
            results[1]
        );
        let mut stats = report::TimeoutRechecks::default();
        stats.include(&results[0]);
        let first_pass = usize::from(workers > 1 && verdict != "pass");
        assert_eq!(stats.first_pass, first_pass, "{line}");
        let again = first_pass == 1 && serial;
        assert_eq!(
            stats.confirmed,
            usize::from(again && matches!(verdict, "endless" | "asleep")),
            "{line}"
        );
        assert_eq!(
            stats.recovered,
            usize::from(again && matches!(verdict, "blocked" | "slow")),
            "{line}"
        );
        assert_eq!(
            stats.unconfirmed,
            usize::from(first_pass == 1 && (!serial || verdict == "unable")),
            "{line}"
        );
        assert!(results.iter().all(|result| !result.spent), "{line}");

        // Every timeout is run again once: two together only where four run at a time and
        // both computed all the time, and otherwise each by itself.
        let mut confirming = confirming.into_inner().unwrap();
        confirming.sort_unstable();
        let others = workers > 1 && serial && other == "endless";
        let computed = matches!(verdict, "endless" | "slow" | "unable");
        let sharing = if workers == 4 && again && others && computed {
            recheck_workers(4).min(2)
        } else {
            1
        };
        let mut expected = vec![];
        expected.extend(again.then_some((0, sharing)));
        expected.extend(others.then_some((1, sharing)));
        assert_eq!(confirming, expected, "{line}");
    }
}

#[cfg(unix)]
#[test]
fn mutant_timeout_uses_the_measured_filter_and_an_explicit_override_wins() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("filtered-timeout");
    let exe = dir.join("runner");
    fs::write(
        &exe,
        "#!/bin/sh\n[ \"$2\" = --exact ] && [ \"$3\" = fast ]\n",
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let mut bin = TestBinary {
        name: "tests".into(),
        cwd: dir.clone(),
        marks: marks_dir(&dir).unwrap(),
        git_ceiling: dir.clone(),
        work_lock: None,
        tests: ["fast".to_string(), "slow".to_string()]
            .into_iter()
            .collect(),
        runner: Runner::Exe(exe),
        baseline: Duration::from_secs(70),
        untraced_baseline: None,
        timeout_diagnostic: std::sync::Once::new(),
        traced: Duration::from_secs(70),
        timeout: None,
        wrapper_grace: Duration::ZERO,
        wrapper_grace_counter: None,
        report_slow: false,
        disable_proptest_persistence: false,
        baseline_threads: None,
        filtered_timings: Default::default(),
        test_times: Default::default(),
        trace: Trace::default(),
        effects_baseline: std::sync::OnceLock::new(),
    };
    // Whatever the run of `fast` took on this machine, it is less than the 70 seconds
    // of the whole binary: a bound in seconds would fail on a loaded machine.
    assert!(
        bin.filtered_limit(Some(&["fast".to_string()]), 1)
            .unwrap()
            .unwrap()
            < Duration::from_secs(355)
    );
    assert_eq!(
        bin.filtered_limit(Some(&["slow".to_string()]), 1).unwrap(),
        None
    );
    assert_eq!(
        bin.filtered_limit(None, 1).unwrap().unwrap(),
        Duration::from_secs(355)
    );
    assert_eq!(bin.filtered_timings.lock().unwrap().len(), 2);
    bin.timeout = Some(Duration::from_secs(8));
    assert_eq!(
        bin.filtered_limit(Some(&["fast".to_string()]), 1)
            .unwrap()
            .unwrap(),
        Duration::from_secs(8)
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_build_retains_spanless_and_source_diagnostics() {
    let stdout = r#"
{"reason":"compiler-message","message":{"level":"error","message":"linking with cc failed","rendered":"ld: library not found for -liconv","spans":[]}}
{"reason":"compiler-message","message":{"level":"error","message":"source error","rendered":null,"spans":[{"file_name":"src/lib.rs","byte_start":1,"line_start":2,"is_primary":true}]}}
"#;
    let failed = parse_build_output(stdout, &["p"]);
    assert_eq!(failed.errors.len(), 1);
    assert_eq!(
        failed
            .refusal_summary(Path::new("/workspace"), None)
            .as_deref(),
        Some("src/lib.rs:2: source error")
    );
    let reordered = stdout.replace("source error", "other error") + stdout;
    let key = ("src/lib.rs".to_owned(), "source error".to_owned());
    assert_eq!(
        parse_build_output(&reordered, &[])
            .refusal_summary(Path::new("/workspace"), Some(&key))
            .as_deref(),
        Some("src/lib.rs:2: source error")
    );
    let outside = stdout.replace("src/lib.rs", "/external/src/lib.rs");
    assert!(
        parse_build_output(&outside, &[])
            .refusal_summary(Path::new("/workspace"), None)
            .is_none()
    );
    let text = failed.diagnostics.join("\n");
    assert!(text.contains("ld: library not found for -liconv"), "{text}");
    assert!(text.contains("source error"), "{text}");
}

#[test]
fn test_build_scope_uses_only_known_local_features() {
    let package = Package {
        name: "pkg".to_owned(),
        version: "0.1.0".to_owned(),
        dependencies: vec![],
        features: BTreeMap::from([
            ("default".to_owned(), vec!["alias".to_owned()]),
            (
                "alias".to_owned(),
                vec!["extra".to_owned(), "dep/extra".to_owned()],
            ),
            ("extra".to_owned(), vec![]),
            ("separate".to_owned(), vec![]),
        ]),
        manifest_path: PathBuf::from("workspace/pkg/Cargo.toml"),
        targets: vec![],
    };
    let enabled = |workspace: &str, features: &str, no_default_features, all_features| {
        package.enabled_local_features(
            Path::new(workspace),
            &CargoConfig {
                features: vec![features.to_owned()],
                no_default_features,
                all_features,
                locked: false,
            },
        )
    };
    let root = "workspace/pkg";
    assert_eq!(
        enabled(root, "", false, false),
        BTreeSet::from(["default", "alias", "extra"])
    );
    assert_eq!(
        enabled(root, "", true, true),
        BTreeSet::from(["default", "alias", "extra", "separate"])
    );
    assert_eq!(
        enabled(root, "alias, separate", true, false),
        BTreeSet::from(["alias", "extra", "separate"])
    );
    assert_eq!(
        enabled("workspace", "extra other/separate", true, false),
        BTreeSet::new()
    );
    assert_eq!(
        enabled("workspace", "pkg/extra other/separate", true, false),
        BTreeSet::from(["extra"])
    );
}

#[test]
fn test_build_scope_preserves_cargo_target_eligibility() {
    let target = |name, kind, test, required_features: &[&str]| {
        serde_json::from_value(serde_json::json!({
            "name": name, "kind": [kind], "test": test, "src_path": "ignored.rs",
            "required-features": required_features,
        }))
        .unwrap()
    };
    let package = |name: &str, targets| Package {
        name: name.to_owned(),
        version: "0.1.0".to_owned(),
        dependencies: vec![],
        targets,
        manifest_path: PathBuf::new(),
        features: BTreeMap::from([("extra".to_owned(), vec![])]),
    };
    let first = package(
        "first",
        vec![
            target("first", "proc-macro", true, &[]),
            target("name", "bin", true, &[]),
            target("name", "example", true, &[]),
            target("name", "bench", true, &[]),
            target("name", "test", true, &[]),
            target("conditional", "test", true, &["extra"]),
            target("dependency_feature", "test", true, &["dep/extra"]),
            target("disabled", "test", false, &[]),
            target("glob[a]", "test", true, &[]),
            target("--leading-dash", "test", true, &[]),
            target("build-script-build", "custom-build", false, &[]),
        ],
    );
    let second = package(
        "second",
        vec![
            target("second", "staticlib", true, &[]),
            target("name", "test", false, &[]),
        ],
    );
    let flags = |packages: &[&Package], names: &[&str], all| {
        let selection = TestSelection {
            targets: names.iter().map(|s| s.to_string()).collect(),
            ..TestSelection::default()
        };
        test_build_flags(
            packages,
            &selection,
            Path::new("workspace"),
            &CargoConfig {
                all_features: all,
                ..CargoConfig::default()
            },
            false,
        )
    };
    assert_eq!(
        flags(&[&first], &["name", "first", "unknown"], false).unwrap(),
        [
            "--bench=name",
            "--bin=name",
            "--example=name",
            "--lib",
            "--test=name"
        ]
    );
    assert_eq!(flags(&[&first], &[], false), None);
    assert_eq!(flags(&[&first], &["unknown", "disabled"], false), None);
    assert_eq!(flags(&[&first], &["glob[a]"], false), None);
    assert_eq!(
        flags(&[&first], &["--leading-dash"], false).unwrap(),
        ["--test=--leading-dash"]
    );
    assert_eq!(flags(&[&first], &["name", "conditional"], false), None);
    assert_eq!(flags(&[&first], &["dependency_feature"], true), None);
    assert_eq!(
        flags(&[&first], &["conditional"], true).unwrap(),
        ["--test=conditional"]
    );
    assert_eq!(flags(&[&first, &second], &["name"], false), None);
    assert_eq!(flags(&[&first, &second], &["first"], false), None);
    assert_eq!(
        flags(&[&first, &second], &["first", "second"], false).unwrap(),
        ["--lib"]
    );
}

#[test]
fn parses_cargo_json_messages() {
    let stdout = concat!(
        r#"{"reason":"compiler-artifact","package_id":"p 0.1.0","target":{"name":"p","kind":["lib"]},"profile":{"test":false},"executable":null}"#,
        "\n",
        r#"{"reason":"compiler-artifact","package_id":"p 0.1.0","target":{"name":"p","kind":["lib"]},"profile":{"test":true},"executable":"/t/p-abc"}"#,
        "\n",
        r#"{"reason":"compiler-artifact","package_id":"dep 1.0.0","target":{"name":"dep","kind":["lib"]},"profile":{"test":true},"executable":"/t/dep-abc"}"#,
        "\n",
        r#"{"reason":"compiler-message","message":{"level":"warning","rendered":"w","spans":[{"file_name":"src/lib.rs","byte_start":1,"line_start":1,"is_primary":true}]}}"#,
        "\n",
        r#"{"reason":"compiler-message","message":{"level":"error","rendered":"E0308","spans":[{"file_name":"src/lib.rs","byte_start":40,"line_start":3,"is_primary":true},{"file_name":"src/lib.rs","byte_start":2,"line_start":1,"is_primary":false}]}}"#,
        "\n",
        r#"{"reason":"compiler-message","message":{"level":"error","rendered":"E0308","spans":[{"file_name":"src/lib.rs","byte_start":40,"line_start":3,"is_primary":true},{"file_name":"src/lib.rs","byte_start":2,"line_start":1,"is_primary":false}]}}"#,
        "\n",
        r#"{"reason":"compiler-message","message":{"level":"error","rendered":"aborting","spans":[]}}"#,
        "\n",
        "not json\n",
        r#"{"reason":"build-finished","success":false}"#,
        "\n",
    );
    let out = parse_build_output(stdout, &["p", "other"]);
    assert_eq!(
        out.test_binaries,
        [(
            "p".to_string(),
            PathBuf::from("/t/p-abc"),
            "p".to_string(),
            vec!["lib".to_string()]
        )]
    );
    // With several packages each binary is attributed to its own.
    let both = parse_build_output(stdout, &["dep", "p"]);
    let owners: Vec<&str> = both.test_binaries.iter().map(|b| b.2.as_str()).collect();
    assert_eq!(owners, ["dep", "p"]);
    assert_eq!(
        out.errors,
        [CompileError {
            code: None,
            message: String::new(),
            primary: vec![ErrorSpan {
                file: "src/lib.rs".into(),
                byte_start: 40,
                line: 3
            }],
            secondary: vec![ErrorSpan {
                file: "src/lib.rs".into(),
                byte_start: 2,
                line: 1
            }],
            notes: vec![],
            rendered: "E0308".into(),
        }]
    );
}

#[test]
fn package_ids_are_matched_by_name() {
    assert!(is_package(
        "path+file:///w/target/tmt/src#eligibility@0.0.0",
        "eligibility"
    ));
    assert!(is_package(
        "path+file:///w/eligibility#0.1.0",
        "eligibility"
    ));
    assert!(is_package(
        "eligibility 0.1.0 (path+file:///w)",
        "eligibility"
    ));
    assert!(!is_package(
        "path+file:///w/eligibility#other@0.1.0",
        "eligibility-core"
    ));
    assert!(!is_package(
        "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0",
        "eligibility"
    ));
}

#[test]
fn test_filter_falls_back_to_the_whole_binary() {
    let set = |names: &[&str]| {
        names
            .iter()
            .map(|n| n.to_string())
            .collect::<BTreeSet<String>>()
    };
    let known = set(&["tests::a", "tests::b", "tests::c"]);
    assert_eq!(
        test_filter(&set(&["tests::a", "tests::b"]), &known),
        Some(vec!["tests::a".to_string(), "tests::b".to_string()])
    );
    // Observed outside any test thread.
    assert_eq!(test_filter(&set(&["tests::a", UNKNOWN_TEST]), &known), None);
    // Observed on a thread the test named itself: not a test of this binary.
    assert_eq!(test_filter(&set(&["tests::a", "worker"]), &known), None);
    assert_eq!(test_filter(&set(&["worker"]), &known), None);

    let many: BTreeSet<String> = (0..=MAX_TEST_FILTERS).map(|i| format!("t{i}")).collect();
    assert_eq!(test_filter(&many, &many), None);
    let limit: BTreeSet<String> = (0..MAX_TEST_FILTERS).map(|i| format!("t{i}")).collect();
    assert!(test_filter(&limit, &limit).is_some());
}

#[test]
fn libtest_listing() {
    let listing =
        "tests::a: test\ntests::nested::b: test\nbench_it: benchmark\n\n2 tests, 1 benchmark\n";
    assert_eq!(
        parse_test_list(listing).into_iter().collect::<Vec<_>>(),
        ["tests::a", "tests::nested::b"]
    );
}

#[test]
fn domains_from_type_bounds() {
    let u8s = crate::trace::TypeBounds {
        lhs: (0, 255),
        rhs: (0, 255),
    };
    assert_eq!(
        domain_of(LiteralSide::Rhs(18), Some(&u8s)),
        Some((-18, 237))
    );
    assert_eq!(
        domain_of(LiteralSide::Lhs(18), Some(&u8s)),
        Some((-237, 18))
    );
    assert_eq!(domain_of(LiteralSide::None, Some(&u8s)), None);
    assert_eq!(domain_of(LiteralSide::Rhs(18), None), None);
    let wide = crate::trace::TypeBounds {
        lhs: (i128::MIN, 0),
        rhs: (0, 0),
    };
    assert_eq!(
        domain_of(LiteralSide::Rhs(1), Some(&wide)),
        None,
        "overflow is not a domain"
    );
}

#[test]
fn a_primary_blame_does_not_inspect_later_fallbacks() {
    let copy = Path::new("/work");
    let source = "pub fn f(n: u32) -> bool { n >= 4 }";
    let make = |name: &str, rendered: bool| {
        let sites = instrument::discover(source, 0).unwrap().sites;
        let output = rendered.then(|| instrument::render(source, &sites, &|_| true));
        SourceFile {
            display: name.to_string(),
            path: copy.join(name),
            owners: BTreeSet::new(),
            compiled_by: BTreeSet::new(),
            lines: scope::LineIndex::new(source),
            original: source.to_string(),
            places: vec![],
            sites,
            rebuild_sites: vec![],
            rendered: output,
        }
    };
    let files = [make("primary.rs", true), make("secondary.rs", false)];
    let rendered = files[0].rendered.as_ref().unwrap();
    let probe = rendered.text.find("__tmt_rt::").unwrap();
    let span = |file: &str, byte_start| ErrorSpan {
        file: file.to_string(),
        byte_start,
        line: 1,
    };
    let error = CompileError {
        code: None,
        message: String::new(),
        primary: vec![span("primary.rs", probe)],
        secondary: vec![span("secondary.rs", 0)],
        notes: vec![],
        rendered: String::new(),
    };
    assert_eq!(
        blame_error(&error, &files, copy, &HashSet::new()),
        [rendered.inserted_by(probe).unwrap()]
    );
}

#[test]
fn repair_reuses_a_render_but_still_corrects_the_working_copy() {
    let dir = scratch("render-repair");
    let root = dir.join("work/src");
    let path = root.join("f.rs");
    let state = WorkCopy::open(&dir.join("work"), &root);
    let source = "pub fn f(n: u32) -> bool { n >= 4 }";
    let suffix = "\n// root suffix\n";
    for row in include_str!("../../tests/data/repair-reuse.pict.tsv")
        .lines()
        .skip(1)
    {
        let columns: Vec<_> = row.split('\t').collect();
        let [cache, which, disk] = columns.as_slice() else {
            panic!("{row}")
        };
        let sites = instrument::discover(source, 1).unwrap().sites;
        let id = sites
            .iter()
            .find(|site| matches!(site.kind, SiteKind::Cmp { .. }))
            .unwrap()
            .id;
        let disabled = match *which {
            "here" => HashSet::from([id]),
            "elsewhere" => HashSet::from([u32::MAX]),
            _ => HashSet::new(),
        };
        let before = instrument::render(source, &sites, &|_| true);
        let expected = instrument::render(source, &sites, &|id| !disabled.contains(&id));
        let original_text = format!("{}{suffix}", before.text);
        fs::write(
            &path,
            if *disk == "rendered" {
                &original_text
            } else {
                source
            },
        )
        .unwrap();
        let mut file = SourceFile {
            display: "f.rs".to_string(),
            path: path.clone(),
            owners: BTreeSet::new(),
            compiled_by: BTreeSet::new(),
            lines: scope::LineIndex::new(source),
            original: source.to_string(),
            places: vec![],
            sites,
            rebuild_sites: vec![],
            rendered: (*cache == "present").then_some(before),
        };
        write_rendered(&mut file, &state, suffix, &disabled, &disabled).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{}{suffix}", expected.text),
            "{row}"
        );
        let rendered = file.rendered.unwrap();
        assert_eq!(rendered.text, expected.text, "{row}");
        for offset in 0..rendered.text.len() {
            assert_eq!(
                rendered.to_original(offset),
                expected.to_original(offset),
                "{row}"
            );
            assert_eq!(
                rendered.inserted_by(offset),
                expected.inserted_by(offset),
                "{row}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn source_graph_shares_edges_without_sharing_resolution_or_ownership() {
    let scratch = scratch("shared-source-graph");
    let copy = scratch.join("work/src");
    let before = copy.join("before.rs");
    let library = copy.join("lib.rs");
    let after = copy.join("after.rs");
    let shared = copy.join("shared.rs");
    let leaf = copy.join("leaf.rs");
    let test_helper = copy.join("test_helper.rs");
    let nested_leaf = copy.join("shared/leaf.rs");
    let sources = BTreeMap::from([
        (before.clone(), r#"#[path = "shared.rs"] mod dep;"#),
        (
            library.clone(),
            r#"mod shared; #[path = "shared.rs"] mod dep;"#,
        ),
        (after.clone(), r#"include!("shared.rs");"#),
        (shared.clone(), "mod leaf; #[cfg(test)] mod test_helper;"),
        (leaf.clone(), "fn top() {}"),
        (test_helper.clone(), "fn testing() {}"),
        (nested_leaf.clone(), "fn nested() {}"),
    ]);
    for path in sources.keys() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::File::create(path).unwrap();
    }
    let mut reads = BTreeMap::new();
    let graph = source_graph(
        [
            (before.clone(), false),
            (library.clone(), true),
            (after.clone(), false),
        ],
        &copy,
        |path| {
            *reads.entry(path.to_path_buf()).or_insert(0) += 1;
            Ok(sources.get(path).map(|source| (*source).to_string()))
        },
    )
    .unwrap();
    fs::remove_dir_all(scratch).unwrap();

    assert_eq!(
        reads[&shared], 2,
        "one load in each of two resolution contexts"
    );
    assert_eq!(reads[&leaf], 1);
    assert_eq!(reads[&test_helper], 1);
    assert!(!graph.contains_key(&test_helper));
    assert_eq!(reads[&nested_leaf], 1);
    for path in [&leaf, &shared] {
        assert_eq!(
            graph[path].consumers,
            BTreeSet::from([before.clone(), library.clone(), after.clone()])
        );
        assert_eq!(graph[path].production, BTreeSet::from([library.clone()]));
    }
    assert_eq!(
        graph[&nested_leaf].consumers,
        BTreeSet::from([library.clone()])
    );
    assert_eq!(graph[&nested_leaf].production, BTreeSet::from([library]));
    assert!(!graph.contains_key(&before) && !graph.contains_key(&after));
}

#[test]
fn out_of_line_module_locations() {
    let file = Path::new("src/cli.rs");
    let statements = "mod child; #[path = \"spec/support.rs\"] mod helper;";
    let roots = crate::modules::external(statements, file, Path::new("src"));
    assert_eq!(
        roots[0].paths,
        [
            PathBuf::from("src/child.rs"),
            PathBuf::from("src/child/mod.rs")
        ]
    );
    assert_eq!(roots[1].paths, [PathBuf::from("src/spec/support.rs")]);
    let module = crate::modules::external(statements, file, Path::new("src/cli"));
    assert_eq!(module[0].paths[0], PathBuf::from("src/cli/child.rs"));
    assert_eq!(module[1].paths[0], PathBuf::from("src/spec/support.rs"));
}

#[test]
fn path_dependencies_outside_the_workspace_become_absolute() {
    let manifest = r#"[package]
name = "app"

[dependencies]
serde = "1"
core = { path = "../core" }          # inside the workspace: kept
outside = { path = "../../outside", version = "1" }

[dev-dependencies.helper]
path = "../../../far/helper"

[target.'cfg(unix)'.dependencies]
unix-only = { path = "../../unix" }

[patch.crates-io]
serde = { path = "../../serde-fork" }
"#;
    let out = absolutize_path_dependencies(
        manifest,
        Path::new("/w/ws/app"),
        Path::new("/w/ws"),
        Path::new("/copy"),
    )
    .unwrap()
    .expect("something to rewrite");
    assert!(
        out.contains(r#"core = { path = "../core" }          # inside the workspace: kept"#),
        "{out}"
    );
    assert!(
        out.contains(r#"outside = { path = "/w/outside", version = "1" }"#),
        "{out}"
    );
    assert!(out.contains("path = \"/far/helper\""), "{out}");
    assert!(out.contains(r#"unix-only = { path = "/w/unix" }"#), "{out}");
    assert!(
        out.contains(r#"serde = { path = "/w/serde-fork" }"#),
        "{out}"
    );
    assert!(out.contains("serde = \"1\""), "{out}");

    let inside = "[dependencies]\ncore = { path = \"../core\" }\n[workspace.dependencies]\nx = { path = \"x\" }\n";
    assert_eq!(
        absolutize_path_dependencies(
            inside,
            Path::new("/w/ws/app"),
            Path::new("/w/ws"),
            Path::new("/copy")
        )
        .unwrap(),
        None
    );
    let ws = "[workspace.dependencies]\nshared = { path = \"../shared\" }\n";
    let out = absolutize_path_dependencies(
        ws,
        Path::new("/w/ws"),
        Path::new("/w/ws"),
        Path::new("/copy"),
    )
    .unwrap()
    .unwrap();
    assert!(out.contains(r#"shared = { path = "/w/shared" }"#), "{out}");
    assert!(
        absolutize_path_dependencies(
            "not [ toml",
            Path::new("/w"),
            Path::new("/w"),
            Path::new("/copy")
        )
        .is_err()
    );
    assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
    // An absolute path into the workspace has to follow the code into the copy.
    let absolute = "[dependencies]\nhelper = { path = \"/w/ws/helper\" }\n";
    let out = absolutize_path_dependencies(
        absolute,
        Path::new("/w/ws/app"),
        Path::new("/w/ws"),
        Path::new("/copy"),
    )
    .unwrap()
    .unwrap();
    assert!(
        out.contains(r#"helper = { path = "/copy/helper" }"#),
        "{out}"
    );
}

#[test]
fn pool_runs_every_job_once_and_keeps_the_order() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for workers in [0, 1, 2, 3, 8, 100] {
        for count in [0, 1, 2, 7, 50] {
            let calls: Vec<AtomicUsize> = (0..count).map(|_| AtomicUsize::new(0)).collect();
            let results = run_pool(count, workers, |i| {
                calls[i].fetch_add(1, Ordering::SeqCst);
                std::thread::yield_now();
                Ok(i * 10)
            })
            .unwrap();
            assert_eq!(
                results,
                (0..count).map(|i| i * 10).collect::<Vec<_>>(),
                "workers={workers}"
            );
            assert!(
                calls.iter().all(|c| c.load(Ordering::SeqCst) == 1),
                "workers={workers} count={count}"
            );
        }
    }
    let failed = run_pool(5, 3, |i| {
        if i == 3 {
            Err(anyhow!("job {i} broke"))
        } else {
            Ok(i)
        }
    });
    assert_eq!(failed.unwrap_err().to_string(), "job 3 broke");
}

#[test]
fn a_panicking_job_stops_the_pool_and_fails_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for workers in [1, 2, 4] {
        let started = AtomicUsize::new(0);
        let count = 200;
        let result = run_pool(count, workers, |i| {
            started.fetch_add(1, Ordering::SeqCst);
            if i == 0 {
                panic!("job {i} broke");
            }
            std::thread::sleep(Duration::from_millis(5));
            Ok(i)
        });
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("job 0 broke"), "{message}");
        // The others finish the jobs they had begun and at most the one each of them
        // was about to claim when the panic happened; they begin no others.
        let started = started.load(Ordering::SeqCst);
        assert!(
            started <= 2 * workers,
            "workers={workers}: {started} jobs began"
        );
    }
}

#[test]
fn a_job_that_stops_the_pool_lets_no_new_job_begin() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let stop = AtomicBool::new(false);
    let started = AtomicUsize::new(0);
    let done = runner::pool_until(100, 3, &stop, |i| {
        started.fetch_add(1, Ordering::SeqCst);
        if i == 1 {
            stop.store(true, Ordering::Release);
        }
        std::thread::sleep(Duration::from_millis(5));
        Ok(i)
    });
    assert!(
        done.iter()
            .all(|(index, result)| result.as_ref().is_ok_and(|v| v == index))
    );
    assert!(
        started.load(Ordering::SeqCst) <= 2 * 3,
        "{}",
        started.load(Ordering::SeqCst)
    );
}

#[test]
fn operand_ranges_ignore_wrapping_parentheses() {
    assert_eq!(core_range(10, "a > 0"), (10, 15));
    assert_eq!(core_range(10, "(a > 0)"), (11, 16));
    assert_eq!(core_range(10, " ( (a > 0) ) "), (14, 19));
    // Two groups, not one wrapper.
    assert_eq!(core_range(0, "(a) && (b)"), (0, 10));
    assert_eq!(core_range(0, "f(a)"), (0, 4));
    assert_eq!(core_range(3, "()"), (4, 4));
    // Text that is not balanced is left as it is.
    assert_eq!(core_range(0, "(a"), (0, 2));
    assert_eq!(core_range(0, "a)"), (0, 2));
    assert_eq!(core_range(0, ")"), (0, 1));
}

#[test]
fn pool_never_uses_more_threads_than_asked() {
    for workers in [1, 2] {
        let seen = std::sync::Mutex::new(HashSet::new());
        run_pool(6, workers, |_| {
            seen.lock().unwrap().insert(std::thread::current().id());
            // Long enough for an idle extra thread to take the next job.
            std::thread::sleep(Duration::from_millis(30));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.lock().unwrap().len(), workers);
    }
}

#[test]
fn workspace_dependents() {
    let package = |name: &str, deps: &[&str]| Package {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        features: BTreeMap::new(),
        dependencies: deps
            .iter()
            .map(|d| Dependency {
                name: d.to_string(),
                path: None,
            })
            .collect(),
        manifest_path: PathBuf::new(),
        targets: vec![],
    };
    let packages = [
        package("core", &["serde"]),
        package("mid", &["core"]),
        package("app", &["mid", "other"]),
        package("other", &[]),
        package("cycle", &["app", "core"]),
    ];
    assert_eq!(dependents_of("core", &packages), ["app", "cycle", "mid"]);
    assert_eq!(dependents_of("mid", &packages), ["app", "cycle"]);
    assert_eq!(dependents_of("other", &packages), ["app", "cycle"]);
    assert!(dependents_of("app", &packages) == ["cycle"]);
    assert!(dependents_of("nobody", &packages).is_empty());
    // A package is not its own dependent, whatever depends on what.
    let mutual = [package("x", &["y"]), package("y", &["x"])];
    assert_eq!(dependents_of("x", &mutual), ["y"]);
}

#[test]
fn failure_lines_of_libtest() {
    assert!(is_failure_line("test tests::a ... FAILED"));
    assert!(is_failure_line(
        "test src/lib.rs - double (line 3) ... FAILED"
    ));
    assert!(!is_failure_line("test tests::a ... ok"));
    assert!(!is_failure_line("test result: FAILED. 1 passed; 1 failed"));
    assert!(!is_failure_line("my output says ... FAILED"));
    assert!(!is_failure_line(
        "test tests::a ... FAILED (but printed by the test)"
    ));
}

#[test]
fn effects_in_words() {
    let source = "fn f(s: &mut S) -> bool { s.reset(); s.count > 1 }";
    let mut found = instrument::discover(source, 0).unwrap().sites;
    found.retain(|s| !matches!(s.kind, SiteKind::Body { .. }));
    for (id, site) in found.iter_mut().enumerate() {
        site.id = id as u32;
    }
    let sites: BTreeMap<u32, (&str, &Site)> =
        found.iter().map(|s| (s.id, ("src/lib.rs", s))).collect();
    let texts: Vec<&str> = found.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(
        texts,
        ["fn f(s: &mut S) -> bool", "s.reset();", "s.count > 1"]
    );

    let set = |list: &[Change]| list.iter().cloned().collect::<BTreeSet<Change>>();
    let mut changes = BTreeMap::new();
    changes.insert(
        "tests::a".to_string(),
        set(&[
            Change::Returns {
                site: 0,
                value: true,
            },
            Change::NowRuns { site: 1 },
        ]),
    );
    changes.insert(
        "tests::b".to_string(),
        set(&[Change::NowRuns { site: 1 }, Change::NewOutcome { site: 2 }]),
    );
    changes.insert("?".to_string(), set(&[Change::NoLongerRuns { site: 2 }]));
    assert_eq!(
        describe_effects(&changes, &sites),
        [
            "with the mutant, `tests::a` gets `true` from `fn f(s: &mut S) -> bool` (src/lib.rs:1)",
            "with the mutant, `tests::a` (and 1 more) now runs `s.reset();` (src/lib.rs:1)",
            "with the mutant, a test no longer runs `s.count > 1` (src/lib.rs:1)",
            "(and 1 more such changes)",
        ]
    );
    // What is not listed is counted.
    let mut many = BTreeMap::new();
    many.insert(
        "tests::a".to_string(),
        set(&[
            Change::NowRuns { site: 0 },
            Change::NowRuns { site: 1 },
            Change::NowRuns { site: 2 },
            Change::NoLongerRuns { site: 0 },
            Change::NoLongerRuns { site: 1 },
            Change::NoLongerRuns { site: 2 },
        ]),
    );
    assert_eq!(
        describe_effects(&many, &sites).last().map(String::as_str),
        Some("(and 3 more such changes)")
    );
    // Up to three changes are all listed, with nothing after them.
    let mut few = BTreeMap::new();
    few.insert(
        "tests::a".to_string(),
        set(&[
            Change::NowRuns { site: 1 },
            Change::NewOutcome { site: 2 },
            Change::Returns {
                site: 0,
                value: false,
            },
        ]),
    );
    assert_eq!(
        describe_effects(&few, &sites),
        [
            "with the mutant, `tests::a` gets `false` from `fn f(s: &mut S) -> bool` (src/lib.rs:1)",
            "with the mutant, `tests::a` now runs `s.reset();` (src/lib.rs:1)",
            "with the mutant, `tests::a` takes `s.count > 1` (src/lib.rs:1) a way it did not before",
        ]
    );
    assert_eq!(
        describe_effects(&BTreeMap::new(), &sites),
        [
            "with the mutant, these tests still reach the same code with the same outcomes, as far as that is recorded: they do not use its result, it is the same for their inputs, or what they assert holds for both"
        ]
    );
}

#[test]
fn mutant_timeout_scales_with_the_baseline() {
    assert_eq!(mutant_timeout(Duration::ZERO), Duration::from_secs(5));
    assert_eq!(
        mutant_timeout(Duration::from_secs(2)),
        Duration::from_secs(15)
    );
}

#[test]
fn only_a_timeout_that_is_confirmed_later_may_come_early() {
    let quick = Duration::from_millis(100);
    let exe = || PathBuf::from("/nonexistent/tests");
    let wrapper = || Some(PathBuf::from("/nonexistent/wrapper"));
    let isolated = |wrapper| Runner::Isolated {
        exe: exe(),
        test: "t".into(),
        ignored: false,
        wrapper,
    };
    let custom = |wrapper| Runner::Custom {
        exe: exe(),
        wrapper,
    };
    let doc = || Runner::Doc {
        copy: PathBuf::new(),
        target_dir: PathBuf::new(),
        package: CargoPackageSpec {
            relative: PathBuf::new(),
            fragment: "p".into(),
        },
        opt_level: None,
        flags: vec![],
        lint_cap: LintCap::default(),
    };
    let full = mutant_timeout(quick);
    let early = provisional_timeout(quick);
    assert_eq!(early, Duration::from_millis(1500));
    for (name, runner, short) in [
        ("libtest", Runner::Exe(exe()), true),
        ("isolated", isolated(None), true),
        ("custom", custom(None), true),
        ("isolated, wrapped", isolated(wrapper()), false),
        ("custom, wrapped", custom(wrapper()), false),
        ("doc", doc(), false),
    ] {
        let mut bin = quick_binary(runner);
        bin.baseline = quick;
        let limits = |bin: &TestBinary| {
            [
                bin.limit_under_mutant(None, 2, true).unwrap().unwrap(),
                // Nothing confirms these: a run by itself, the confirming one included,
                // and any run without rechecks.
                bin.limit_under_mutant(None, 1, true).unwrap().unwrap(),
                bin.limit_under_mutant(None, 2, false).unwrap().unwrap(),
                bin.limit_under_mutant(None, 1, false).unwrap().unwrap(),
            ]
        };
        let first = if short { early } else { full };
        assert_eq!(limits(&bin), [first, full, full, full], "{name}");

        bin.timeout = Some(Duration::from_secs(9));
        assert_eq!(limits(&bin), [Duration::from_secs(9); 4], "{name}");
        bin.timeout = None;
        for millis in [199, 200, 201, 3000] {
            bin.baseline = Duration::from_millis(millis);
            let mut expected = [mutant_timeout(bin.baseline); 4];
            if short {
                expected[0] = provisional_timeout(bin.baseline);
            }
            assert_eq!(limits(&bin), expected, "{name}");
        }
    }
}

/// The short limit ends the first run of a program that takes two seconds. That is no
/// verdict yet, and the run that confirms lets it end.
#[cfg(unix)]
#[test]
fn a_timeout_under_the_short_limit_is_no_verdict_yet() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch("short-limit");
    let exe = dir.join("tests.sh");
    fs::write(&exe, "#!/bin/sh\nexec sleep 2\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let mut bin = quick_binary(Runner::Custom { exe, wrapper: None });
    bin.cwd = dir.clone();
    bin.marks = dir.clone();
    bin.git_ceiling = dir.clone();
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir,
        binaries: vec![bin],
    };
    let job = |site| Job {
        site,
        mutation: Mutation::Const(true),
        tests: vec![(0, None)],
    };
    // Two such mutants at a time: each is stopped once, and lets its program end when it is
    // run by itself.
    let jobs = [job(0), job(1)];
    let results = session.run_jobs(&jobs, 2, "test", None).unwrap();
    for result in &results {
        assert!(result.first_pass_timeout, "{result:?}");
        assert!(
            !result.timed_out && !result.unconfirmed_timeout,
            "{result:?}"
        );
        assert!(result.survived.is_some(), "{result:?}");
    }
}

/// A mutant that computed all the time once, and beside another waits for what that one
/// holds, does not count as timed out: it is run alone.
#[test]
fn a_timeout_beside_another_counts_only_where_it_computed_all_the_time() {
    let runs = std::sync::Mutex::new(vec![]);
    let results = evaluate_jobs(
        3,
        4,
        true,
        false,
        "test",
        None,
        &|index, attempt: Attempt| {
            runs.lock().unwrap().push((index, attempt));
            let ends = index == 0 && attempt == Attempt::confirming(1);
            Ok(JobResult {
                external_kill: false,
                first_pass_timeout: false,
                unconfirmed_timeout: false,
                survived: ends.then(Vec::new),
                timed_out: !ends,
                unable: false,
                spent: !ends && !(index == 0 && attempt.confirming),
            })
        },
    )
    .unwrap();
    let timed_out: Vec<bool> = results.iter().map(|result| result.timed_out).collect();
    assert_eq!(timed_out, [false, true, true]);
    assert!(
        results
            .iter()
            .all(|r| r.first_pass_timeout && !r.unconfirmed_timeout)
    );
    let mut runs = runs.into_inner().unwrap();
    if recheck_workers(4) == 1 {
        runs.sort_by_key(|(index, attempt)| (attempt.confirming, *index));
        let first = (0..3).map(|index| (index, Attempt::first(3)));
        let alone = (0..3).map(|index| (index, Attempt::confirming(1)));
        assert_eq!(runs, first.chain(alone).collect::<Vec<_>>());
        return;
    }
    // Alone, and after all the others.
    assert_eq!(runs.pop(), Some((0, Attempt::confirming(1))));
    runs.sort_by_key(|(index, attempt)| (attempt.confirming, *index));
    let first = (0..3).map(|index| (index, Attempt::first(3)));
    let beside = (0..3).map(|index| (index, Attempt::confirming(2)));
    assert_eq!(runs, first.chain(beside).collect::<Vec<_>>());
}

#[test]
fn a_run_spent_its_limit_only_if_the_limit_was_long_enough_for_a_run_beside_another() {
    let limit = Duration::from_secs(10);
    let used = |seconds: f64| Some(Duration::from_secs_f64(seconds));
    let exe = PathBuf::from("/nonexistent/tests");
    let mut bin = quick_binary(Runner::Exe(exe.clone()));
    assert!(!bin.spent_its_limit(limit, used(9.0)));
    assert!(bin.spent_its_limit(limit, Some(limit)));
    assert!(bin.spent_its_limit(limit, used(31.0)));
    assert!(!bin.spent_its_limit(limit, used(8.9)));
    assert!(!bin.spent_its_limit(limit, None));
    // The user's limit can be just above what the tests take.
    bin.timeout = Some(limit);
    assert!(!bin.spent_its_limit(limit, used(10.0)));
    // The time is the wrapper's too.
    let wrapper = Some(PathBuf::from("/nonexistent/wrapper"));
    let bin = quick_binary(Runner::Custom { exe, wrapper });
    assert!(!bin.spent_its_limit(limit, used(10.0)));
}

#[test]
fn finite_cpu_work_finishes_alone_after_a_near_limit_pair() {
    let bin = quick_binary(Runner::Exe(PathBuf::from("unused")));
    let limit = Duration::from_secs(10);
    let results = evaluate_jobs(2, 4, true, false, "finite", None, &|_, attempt| {
        let alone = attempt.sharing == 1;
        let usage = cpu_time::Usage {
            computed: Some(limit - Duration::from_millis(2)),
            wanted: Some(limit),
            resident: None,
        };
        Ok(JobResult {
            timed_out: !alone,
            survived: alone.then(Vec::new),
            spent: bin.computed_all_along(attempt, limit, &usage, 4),
            ..JobResult::not_evaluated()
        })
    })
    .unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.first_pass_timeout && r.survived.is_some() && !r.timed_out)
    );
}

#[cfg(unix)]
#[test]
fn dependent_subset_is_checked_once_and_retried_with_initialization() {
    let dir = scratch("dependent-subset");
    let mut bin = script_binary(
        &dir,
        r#"
        [ -n "$TMT_MUTANT" ] || echo check >> checks
        test_a() { initialized=yes; }
        test_b() { [ "$initialized" = yes ]; }
        initialized=no
        if [ "$3" != B ]; then test_a; fi
        test_b
    "#,
    );
    bin.tests = ["A".into(), "B".into()].into_iter().collect();
    bin.baseline = Duration::from_secs(3);
    bin.test_times
        .set(BTreeMap::from([("B".into(), Duration::from_millis(20))]))
        .unwrap();
    let subset = vec!["B".to_string()];
    assert_eq!(
        bin.limit_under_mutant(Some(&subset), 2, true)
            .unwrap()
            .unwrap(),
        Duration::from_millis(1100)
    );
    assert!(bin.filtered_timings.lock().unwrap().is_empty());
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let jobs = [1, 2].map(|site| Job {
        site,
        mutation: Mutation::Const(true),
        tests: vec![(0, Some(subset.clone()))],
    });
    let results = session.run_jobs(&jobs, 2, "subset", None).unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.survived == Some(vec![all_tests_of("runner")]))
    );
    assert_eq!(
        fs::read_to_string(dir.join("work/src/checks")).unwrap(),
        "check\n"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn passing_subsets_and_effect_traces_skip_unmutated_timing() {
    let dir = scratch("deferred-subset");
    let mut bin = script_binary(
        &dir,
        r#"[ -n "$TMT_MUTANT" ] || echo timing >> timings
        exit 0"#,
    );
    bin.tests = ["A".into(), "B".into()].into_iter().collect();
    bin.traced = Duration::from_secs(4);
    bin.baseline = Duration::from_secs(3);
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let jobs = [1, 2].map(|site| Job {
        site,
        mutation: Mutation::Const(true),
        tests: vec![(0, Some(vec!["A".into()]))],
    });
    let results = session.run_jobs(&jobs, 2, "passing", None).unwrap();
    assert!(results.iter().all(|r| r.survived.is_some()));
    let _ = session.trace_job(&jobs[0], &dir, 2, &|_| true).unwrap();
    assert!(!dir.join("work/src/timings").exists());
    assert!(
        session.binaries[0]
            .filtered_timings
            .lock()
            .unwrap()
            .is_empty()
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn rechecks_keep_the_passed_prefix_and_resume_at_the_timeout() {
    let dir = scratch("resume-timeout");
    let mut slow = script_binary(
        &dir,
        "if [ ! -f retry ]; then touch retry; exec sleep 4; fi",
    );
    let Runner::Exe(exe) = &mut slow.runner else {
        unreachable!()
    };
    let renamed = exe.with_file_name("slow");
    fs::rename(&*exe, &renamed).unwrap();
    *exe = renamed;
    slow.name = "slow".into();
    slow.baseline = Duration::from_millis(1);
    let fast = script_binary(&dir, "echo passed >> runs");
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![slow, fast],
    };
    let jobs = [Job {
        site: 1,
        mutation: Mutation::Const(true),
        tests: vec![(0, None), (1, None)],
    }];
    let run = session.job_runner(&jobs);
    assert!(run(0, Attempt::first(2)).unwrap().timed_out);
    assert_eq!(
        run(0, Attempt::confirming(1)).unwrap().survived,
        Some(vec![all_tests_of("runner"), all_tests_of("slow")])
    );
    assert_eq!(
        fs::read_to_string(dir.join("work/src/runs")).unwrap(),
        "passed\n"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn baseline_watcher_drains_the_last_test_at_exit() {
    let dir = scratch("watch-exit");
    let bin = script_binary(&dir, "echo 'test final ... ok'");
    run_baseline(
        &bin,
        &[("TMT_TRACE", "trace")],
        Duration::from_secs(5),
        &dir.join("log"),
        false,
    )
    .unwrap();
    assert!(bin.test_times.get().unwrap().contains_key("final"));
    fs::remove_dir_all(dir).unwrap();
}

/// Which mutants are run again beside another, and which timeouts count there.
#[test]
fn timeout_recheck_entry_matches_the_coverage_table() {
    let limit = Duration::from_secs(10);
    let part = |name: &str| match name {
        "unknown" => None,
        "none" => Some(limit.mul_f64(0.02)),
        "third" => Some(limit.mul_f64(0.33)),
        "most" => Some(limit.mul_f64(0.6)),
        "near" => Some(limit.mul_f64(0.95)),
        "all" => Some(limit),
        _ => panic!("invalid part: {name}"),
    };
    let rows = include_str!("../../tests/data/timeout-recheck-entry.pict.tsv");
    for line in rows.lines().skip(1) {
        let columns: Vec<_> = line.split('\t').collect();
        let &[run, room, computed, wanted, memory, whose] = columns.as_slice() else {
            panic!("invalid PICT row: {line}");
        };
        // Every run has two test threads at least.
        let (cores, sharing) = match room {
            "plenty" => (8, 4),
            "shared" => (4, 4),
            "crowded" => (4, 32),
            "too-few" => (2, 4),
            _ => panic!("invalid cores: {room}"),
        };
        let usage = cpu_time::Usage {
            computed: part(computed),
            wanted: part(if wanted == "same" { computed } else { wanted }),
            resident: match memory {
                "unknown" => None,
                "little" => Some(MUCH_MEMORY - 1),
                "much" => Some(MUCH_MEMORY),
                _ => panic!("invalid memory: {memory}"),
            },
        };
        let mut bin = quick_binary(Runner::Exe(PathBuf::from("/nonexistent/tests")));
        bin.timeout = (whose == "user").then_some(limit);
        let first = run == "first";
        let attempt = if first {
            Attempt::first(sharing)
        } else {
            Attempt::confirming(2)
        };
        let enough = match (first, room, wanted) {
            // What confirms goes by the time computed alone, and so does a first run where
            // two mutants do not have the cores.
            (false, ..) => computed == "all",
            (_, _, _) if computed == "near" => true,
            (_, "too-few", _) => computed == "all",
            (_, _, "same" | "all") => wanted == "all",
            (_, "plenty", _) => computed == "all",
            (_, "shared", _) => matches!(computed, "most" | "all"),
            _ => matches!(computed, "third" | "most" | "all"),
        };
        assert_eq!(
            bin.computed_all_along(attempt, limit, &usage, cores),
            enough && whose == "ours" && !(first && memory == "much"),
            "{line}"
        );
    }
}

#[test]
fn a_test_thread_has_its_share_of_the_cores() {
    let exe = || PathBuf::from("/nonexistent/tests");
    let limit = Duration::from_secs(10);
    let runs_beside = |bin: &TestBinary, cores, sharing, part: f64| {
        let usage = cpu_time::Usage {
            computed: Some(limit.mul_f64(part)),
            ..Default::default()
        };
        bin.computed_all_along(Attempt::first(sharing), limit, &usage, cores)
    };
    let mut bin = quick_binary(Runner::Exe(exe()));
    // Eight threads on four cores: nine tenths of the half.
    assert!(runs_beside(&bin, 4, 4, 0.46));
    assert!(!runs_beside(&bin, 4, 4, 0.44));
    // Six cores for eight threads.
    assert!(runs_beside(&bin, 6, 4, 0.68));
    assert!(!runs_beside(&bin, 6, 4, 0.67));
    // Never less than a quarter.
    assert!(runs_beside(&bin, 4, 64, 0.26));
    assert!(!runs_beside(&bin, 4, 64, 0.24));
    // A core for each: as when it runs alone.
    assert!(runs_beside(&bin, 8, 4, 0.91));
    assert!(!runs_beside(&bin, 8, 4, 0.89));
    // The number of threads that concurrent baselines set: sixteen on eight cores.
    bin.baseline_threads = Some(4);
    assert!(runs_beside(&bin, 8, 4, 0.46));
    // A run of one test has one thread.
    let test = "one".to_owned();
    let bin = quick_binary(Runner::Isolated {
        exe: exe(),
        test,
        ignored: false,
        wrapper: None,
    });
    assert!(!runs_beside(&bin, 4, 4, 0.89));
    assert!(runs_beside(&bin, 4, 8, 0.46));
}

/// As many jobs as cores: endless loops had half of the processor in the first run. They are
/// confirmed two at a time all the same, by the time they compute there; what waits, or
/// holds much memory, is only run alone.
#[test]
fn loops_that_shared_the_cores_are_confirmed_two_at_a_time() {
    let bin = quick_binary(Runner::Exe(PathBuf::from("/nonexistent/tests")));
    let limit = Duration::from_secs(10);
    let part = |part: f64| Some(limit.mul_f64(part));
    // The time computed in the first run, with that of waiting for a processor, the time
    // computed beside one other, and the memory.
    let mutants = [
        (0.5, 0.98, 1.0, 10 << 20),
        (0.7, 1.0, 1.0, 10 << 20),
        // Beside the other it waits, for a lock or for a processor.
        (0.6, 0.97, 0.6, 10 << 20),
        // It sleeps.
        (0.02, 0.03, 0.02, 10 << 20),
        (0.6, 0.98, 0.97, 4 << 30),
    ];
    // Linux says how long a thread waited for a processor. macOS does not.
    for says_wanted in [true, false] {
        let runs = std::sync::Mutex::new(vec![]);
        let run = |index: usize, attempt: Attempt| {
            if attempt.confirming {
                runs.lock().unwrap().push((index, attempt.sharing));
            }
            let (first, wanted, beside, resident) = mutants[index];
            let usage = cpu_time::Usage {
                computed: part(if attempt.confirming { beside } else { first }),
                wanted: part(wanted).filter(|_| says_wanted),
                resident: Some(resident),
            };
            Ok(JobResult {
                timed_out: true,
                unable: false,
                spent: bin.computed_all_along(attempt, limit, &usage, 4),
                ..JobResult::not_evaluated()
            })
        };
        let results = evaluate_jobs(5, 4, true, false, "test", None, &run).unwrap();
        for result in &results {
            assert!(
                result.timed_out && !result.unconfirmed_timeout,
                "{result:?}"
            );
        }
        let mut runs = runs.into_inner().unwrap();
        if recheck_workers(4) == 1 {
            assert_eq!(runs, [(0, 1), (1, 1), (2, 1), (3, 1), (4, 1)]);
            continue;
        }
        // The pairs come first, in either order.
        runs[..3].sort_unstable();
        assert_eq!(
            runs,
            [(0, 2), (1, 2), (2, 2), (2, 1), (3, 1), (4, 1)],
            "{says_wanted}"
        );
    }
}

/// The program of `only_a_thread_that_computed_all_the_time_spent_the_limit`: this test in a
/// process of its own, with as many threads as it is told, each of which computes for as
/// long as it is told and then waits.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn threads_that_compute_and_then_wait() {
    let Ok(told) = std::env::var("TMT_TEST_THREADS_THAT_COMPUTE") else {
        return;
    };
    #[repr(C)]
    struct Timespec {
        seconds: std::ffi::c_long,
        nanos: std::ffi::c_long,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: std::ffi::c_int, time: *mut Timespec) -> std::ffi::c_int;
    }
    const CLOCK_THREAD_CPUTIME_ID: std::ffi::c_int = if cfg!(target_os = "macos") { 16 } else { 3 };
    let computed = || {
        let mut time = Timespec {
            seconds: 0,
            nanos: 0,
        };
        // SAFETY: given a structure of the layout it writes, alive for the call.
        assert_eq!(
            unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut time) },
            0
        );
        Duration::new(time.seconds as u64, time.nanos as u32)
    };
    let (threads, millis) = told.split_once('x').unwrap();
    let (threads, each): (usize, _) = (
        threads.parse().unwrap(),
        Duration::from_millis(millis.parse().unwrap()),
    );
    let done = std::sync::Barrier::new(threads + 1);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while computed() < each {
                    std::hint::spin_loop();
                }
                done.wait();
                // The test stops this program long before.
                std::thread::sleep(Duration::from_secs(60));
            });
        }
        done.wait();
        println!("all computed");
    });
}

/// Two threads that compute for half of the limit and then wait for a lock have used all of
/// it together. Beside another mutant that is no sign of an endless loop.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn only_a_thread_that_computed_all_the_time_spent_the_limit() {
    use std::io::BufRead as _;
    struct Stopped(std::process::Child);
    impl Drop for Stopped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let bin = quick_binary(Runner::Exe(PathBuf::from("/nonexistent/tests")));
    let limit = Duration::from_secs(3);
    std::thread::scope(|scope| {
        for (threads, millis, spent) in [(2, 1500, false), (1, 3200, true), (3, 3200, true)] {
            let bin = &bin;
            scope.spawn(move || {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", "--nocapture"])
                    .arg("driver::tests::threads_that_compute_and_then_wait")
                    .env(
                        "TMT_TEST_THREADS_THAT_COMPUTE",
                        format!("{threads}x{millis}"),
                    )
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped());
                let mut child = Stopped(command.spawn().unwrap());
                let said = std::io::BufReader::new(child.0.stdout.take().unwrap());
                let mut lines = said.lines().map(Result::unwrap);
                assert!(lines.any(|line| line.ends_with("all computed")));
                let used = cpu_time::max_thread_cpu_time(child.0.id());
                let each = Duration::from_millis(millis);
                let near = each.mul_f64(0.95)..each.mul_f64(1.1);
                assert!(used.is_some_and(|used| near.contains(&used)), "{used:?}");
                assert_eq!(
                    bin.spent_its_limit(limit, used),
                    spent,
                    "{threads}: {used:?}"
                );
            });
        }
    });
}

/// Two threads that share one processor compute for half of the time each, and wait for it
/// the other half. One that sleeps waits for none.
#[cfg(target_os = "linux")]
#[test]
fn the_wait_for_a_shared_processor_is_known() {
    use std::io::BufRead as _;
    use std::os::unix::process::CommandExt as _;
    struct Stopped(std::process::Child);
    impl Drop for Stopped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    unsafe extern "C" {
        fn sched_getcpu() -> std::ffi::c_int;
        fn sched_setaffinity(
            pid: std::ffi::c_int,
            size: usize,
            set: *const std::ffi::c_ulong,
        ) -> std::ffi::c_int;
    }
    let start = |told: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "--nocapture"])
            .arg("driver::tests::threads_that_compute_and_then_wait")
            .env("TMT_TEST_THREADS_THAT_COMPUTE", told)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        // SAFETY: two system calls, and nothing that allocates or locks.
        unsafe {
            command.pre_exec(|| {
                const BITS: usize = std::ffi::c_ulong::BITS as usize;
                let mut set = [0; 1024 / BITS];
                let cpu = usize::try_from(sched_getcpu()).unwrap_or(0);
                set[cpu / BITS % set.len()] = 1 << (cpu % BITS);
                match sched_setaffinity(0, size_of_val(&set), set.as_ptr()) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        Stopped(command.spawn().unwrap())
    };
    let mut busy = start("2x1000");
    let said = std::io::BufReader::new(busy.0.stdout.take().unwrap());
    let mut lines = said.lines().map(Result::unwrap);
    assert!(lines.any(|line| line.ends_with("all computed")));
    let usage = cpu_time::Usage::of(busy.0.id());
    let computed = usage.computed.unwrap();
    // A kernel may not count it. Then there is nothing to be right about.
    let Some(wanted) = usage.wanted else { return };
    assert!(computed < Duration::from_millis(1100), "{usage:?}");
    // The one that ended last waited while the other computed.
    assert!(wanted >= Duration::from_millis(1800), "{usage:?}");

    let idle = start("1x0");
    std::thread::sleep(Duration::from_secs(2));
    let usage = cpu_time::Usage::of(idle.0.id());
    assert!(
        usage.wanted.unwrap() < Duration::from_millis(1000),
        "{usage:?}"
    );
}

/// The program of `a_loop_that_holds_much_memory_is_confirmed_alone`: this test in a process
/// of its own, which takes as many bytes as it is told and then computes for ever.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_loop_that_holds_memory() {
    let Ok(told) = std::env::var("TMT_TEST_LOOP_HOLDS_MIB") else {
        return;
    };
    let held = vec![1u8; told.parse::<usize>().unwrap() << 20];
    loop {
        std::hint::black_box(&held);
    }
}

/// Endless loops, the first of which holds more memory than two at a time may: it is never
/// run beside another when it is confirmed, and times out all the same.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_loop_that_holds_much_memory_is_confirmed_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch("memory-recheck");
    let exe = dir.join("tests.sh");
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\ncase \"$TMT_MUTANT\" in\n0:*) TMT_TEST_LOOP_HOLDS_MIB=320 exec '{}' \
             --exact driver::tests::a_loop_that_holds_memory ;;\nesac\nwhile :; do :; done\n",
            std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let mut bin = quick_binary(Runner::Custom { exe, wrapper: None });
    bin.cwd = dir.clone();
    bin.marks = dir.clone();
    bin.git_ceiling = dir.clone();
    // Two seconds to take the memory in, on a busy machine.
    bin.baseline = Duration::from_millis(199);
    let limit = bin.limit_under_mutant(None, 4, true).unwrap().unwrap();
    let jobs: Vec<Job> = (0..3)
        .map(|site| Job {
            site,
            mutation: Mutation::Const(true),
            tests: vec![(0, None)],
        })
        .collect();
    let mut usage = RunStats::default();
    let spec = format!("0:{}", jobs[0].mutation.encode());
    let outcome = run_binary_timed(
        &bin,
        None,
        &[("TMT_MUTANT", &spec)],
        limit,
        RunOutput::FirstFailure,
        4,
        &mut usage,
    )
    .unwrap();
    let usage = usage.usage;
    assert_eq!(outcome, Outcome::Timeout);
    assert!(
        usage.resident.is_some_and(|bytes| bytes >= 320 << 20),
        "{usage:?}"
    );
    // The memory alone makes the difference, however long it could compute here.
    for (resident, beside) in [(usage.resident, false), (Some(0), true)] {
        let usage = cpu_time::Usage {
            computed: Some(limit),
            wanted: Some(limit),
            resident,
        };
        assert_eq!(
            bin.computed_all_along(Attempt::first(4), limit, &usage, 4),
            beside,
            "{resident:?}"
        );
    }

    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let alone = std::sync::Mutex::new(vec![]);
    let run_job = session.job_runner(&jobs);
    let run = |index: usize, attempt: Attempt| {
        if attempt.confirming && index == 0 {
            alone.lock().unwrap().push(attempt.sharing);
        }
        run_job(index, attempt)
    };
    let results = evaluate_jobs(3, 4, true, false, "test", None, &run).unwrap();
    for result in &results {
        assert!(
            result.timed_out && !result.unconfirmed_timeout,
            "{result:?}"
        );
    }
    assert_eq!(alone.into_inner().unwrap(), [1]);
    fs::remove_dir_all(dir).unwrap();
}

/// Four endless loops: with four workers they are confirmed two at a time, to the same
/// verdicts as one after the other, in about half the time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn endless_loops_are_confirmed_two_at_a_time() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = scratch("paired-rechecks");
    let exe = dir.join("tests.sh");
    fs::write(&exe, "#!/bin/sh\nwhile :; do :; done\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let mut bin = quick_binary(Runner::Custom { exe, wrapper: None });
    bin.cwd = dir.clone();
    bin.marks = dir.clone();
    bin.git_ceiling = dir.clone();
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let jobs: Vec<Job> = (0..4)
        .map(|site| Job {
            site,
            mutation: Mutation::Const(true),
            tests: vec![(0, None)],
        })
        .collect();
    // How many are run alone depends on the processors that the rest of the machine
    // leaves: counted, so that the time is only compared where it says something.
    let (confirmed, alone) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let started = std::sync::Mutex::new(None);
    let run_job = session.job_runner(&jobs);
    let run = |index: usize, attempt: Attempt| {
        if attempt.confirming {
            started.lock().unwrap().get_or_insert_with(Instant::now);
            confirmed.fetch_add(1, Ordering::SeqCst);
            alone.fetch_add(usize::from(attempt.sharing == 1), Ordering::SeqCst);
        }
        run_job(index, attempt)
    };
    let results = evaluate_jobs(4, 4, true, false, "test", None, &run).unwrap();
    let took = started.lock().unwrap().unwrap().elapsed();
    for result in &results {
        assert!(result.timed_out && result.first_pass_timeout, "{result:?}");
        assert!(!result.unconfirmed_timeout, "{result:?}");
    }
    let limit = mutant_timeout(Duration::ZERO);
    // Never less than the whole limit for each.
    assert!(took >= limit * 2, "{took:?}");
    if alone.load(Ordering::SeqCst) == 0 {
        assert_eq!(confirmed.load(Ordering::SeqCst), 4);
        assert!(took < limit * 3, "{took:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// What a mutant makes cargo compile again is the package and what depends on it, not what
/// it depends on.
#[test]
fn a_dependency_and_a_build_script_are_compiled_once() {
    let repeated: BTreeSet<PathBuf> = ["/copy/Cargo.toml", "/copy/user/Cargo.toml"]
        .iter()
        .map(|manifest| comparable_path(Path::new(manifest)))
        .collect();
    let line = |kind: &str, package: &str, fresh: bool| {
        serde_json::json!({
            "reason": "compiler-artifact",
            "manifest_path": format!("{package}/Cargo.toml"),
            "target": {"name": "t", "kind": [kind], "src_path": format!("{package}/src/lib.rs")},
            "fresh": fresh,
        })
        .to_string()
    };
    for (kind, package, fresh, once) in [
        ("lib", "/registry/syn", false, true),
        // Below the mutated package, but one of its own.
        ("lib", "/copy/other", false, true),
        ("custom-build", "/copy", false, true),
        ("custom-build", "/copy/user", false, true),
        ("lib", "/registry/syn", true, false),
        ("lib", "/copy", false, false),
        ("test", "/copy", false, false),
        // The tests of `--also-test` and `--dependents`.
        ("lib", "/copy/user", false, false),
        ("test", "/copy/user", false, false),
    ] {
        assert_eq!(
            compiled_only_once(&line(kind, package, fresh), &repeated),
            once,
            "{kind} {package}"
        );
    }
    assert!(!compiled_only_once("warning: not JSON", &repeated));
    assert!(!compiled_only_once(
        r#"{"reason":"build-finished","success":true}"#,
        &repeated
    ));
}

/// The estimate of the mutants still to be built goes by the builds there were.
#[cfg(unix)]
#[test]
fn the_time_of_a_rebuild_is_the_mean_of_those_that_ended() {
    let disk = OnDisk {
        copy: Path::new("/nonexistent"),
    };
    let changed = ChangedSources::new(&disk);
    assert_eq!(changed.mean_rebuild(), None);
    let build = |settles: bool, millis: u64| {
        changed
            .build(settles, |_| {
                std::thread::sleep(Duration::from_millis(millis));
                Ok(build_output(0, String::new()))
            })
            .unwrap();
    };
    // Not of everything the tests run.
    build(false, 1);
    assert_eq!(changed.mean_rebuild(), None);
    build(true, 200);
    let first = changed.mean_rebuild().unwrap();
    assert!(first >= Duration::from_millis(200), "{first:?}");
    build(true, 1);
    let mean = changed.mean_rebuild().unwrap();
    assert!(
        mean >= Duration::from_millis(100) && mean < first,
        "{mean:?}"
    );
}

fn quick_binary(runner: Runner) -> TestBinary {
    TestBinary {
        name: "tests".into(),
        cwd: PathBuf::new(),
        marks: PathBuf::new(),
        git_ceiling: PathBuf::new(),
        work_lock: None,
        tests: BTreeSet::new(),
        runner,
        baseline: Duration::ZERO,
        untraced_baseline: None,
        timeout_diagnostic: std::sync::Once::new(),
        traced: Duration::ZERO,
        timeout: None,
        wrapper_grace: Duration::ZERO,
        wrapper_grace_counter: None,
        report_slow: false,
        disable_proptest_persistence: false,
        baseline_threads: None,
        filtered_timings: Default::default(),
        test_times: Default::default(),
        trace: Trace::default(),
        effects_baseline: std::sync::OnceLock::new(),
    }
}

#[cfg(unix)]
#[test]
fn stopping_nextest_reaps_a_runner_that_ignores_termination() {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;

    let mut child = Command::new("sh")
        // Ends by itself after a minute, should a test run that is cut short leave it.
        .args([
            "-c",
            "trap '' TERM; printf X; n=0; while [ $n -lt 60 ]; do sleep 1; n=$((n+1)); done",
        ])
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();

    stop_nextest(&mut child, Duration::from_millis(10));
    let status = child.try_wait().unwrap().expect("runner was reaped");
    assert!(!status.success());
}

fn nextest_log_outcome(code: Option<i32>, log: Option<&[u8]>) -> Result<Outcome> {
    nextest_outcome(code, log)
}

#[test]
fn nextest_counts_only_a_test_failure_as_a_kill() {
    assert_eq!(nextest_log_outcome(Some(0), None).unwrap(), Outcome::Pass);
    assert_eq!(
        nextest_log_outcome(Some(100), None).unwrap(),
        Outcome::Unable
    );
    assert_eq!(
        nextest_log_outcome(
            Some(100),
            Some(b"     Summary [ 0.204s] 1 test run: 0 passed, 1 timed out, 0 skipped\n     TIMEOUT [ 0.204s] (1/1) looping tests::counts\n"),
        )
        .unwrap(),
        Outcome::Timeout
    );
    assert_eq!(
        nextest_log_outcome(
            Some(100),
            Some(
                b"     Summary [ 0.204s] 2 tests run: 0 passed, 1 failed, 1 timed out, 0 skipped\nFAIL [ 0.01s] pkg real\n"
            ),
        )
        .unwrap(),
        Outcome::Fail
    );
    assert_eq!(
        nextest_log_outcome(
            Some(100),
            Some(b"     Summary [ 0.050s] 1 test run: 0 passed, 1 failed, 0 skipped\n        FAIL [ 0.050s] (1/1) pkg tests::a\n"),
        )
        .unwrap(),
        Outcome::Fail
    );
    for output in [
        "TRY 2 KILL [   0.003s] (1/1) signals stopped\n  stdout ───\n    running 1 test\n  stderr ───\n    body [user text]\n\n    (test aborted with signal 9: SIGKILL)\nSummary [ 0.020s] 1 test run: 0 passed, 1 failed\nTRY 2 KILL [ 0.003s] signals stopped",
        "TRY 2 FAIL [ 0.01s] (1/1) pkg a\nSummary [ 0.01s] 1 test run: 1 failed\nFAIL [ 0.01s] pkg a\n  (test aborted with signal 9: SIGKILL)",
        "SIGKILL [ 0.01s] (1/1) pkg tests::a\nSummary [ 0.01s] 1 test run: 1 failed",
        "FAIL [ 0.01s] (1/1) pkg tests::a\n  (test aborted with signal 9: SIGKILL)",
        "FAIL [ 0.01s] (1/1) pkg tests::a\n  process didn't exit successfully (signal: 9, SIGKILL: kill)",
    ] {
        assert_eq!(
            nextest_log_outcome(Some(100), Some(output.as_bytes())).unwrap(),
            Outcome::ExternalKill,
            "{output}"
        );
    }
    for output in [
        "SIGKILL [ 0.01s] (1/2) pkg a\nFAIL [ 0.01s] (2/2) pkg b",
        "FAIL [ 0.01s] (1/1) pkg tests::mentions_SIGKILL",
        "FAIL [ 0.01s] (1/1) pkg a\nchild process didn't exit successfully (signal: 9, SIGKILL: kill)",
        "FAIL [ 0.01s] (1/1) pkg a\n  stderr ───\n    process didn't exit successfully (signal: 9, SIGKILL: kill)",
        "FAIL [ 0.01s] (1/2) pkg a\n  (test aborted with signal 9: SIGKILL)\nFAIL [ 0.01s] (2/2) pkg b",
    ] {
        assert_eq!(
            nextest_log_outcome(Some(100), Some(output.as_bytes())).unwrap(),
            Outcome::Fail,
            "{output}"
        );
    }
    for log in [b"".as_slice(), b"Summary [ 0.01s] 1 test run: 1 failed"] {
        assert_eq!(
            nextest_log_outcome(Some(100), Some(log)).unwrap(),
            Outcome::Unable
        );
    }
    assert_eq!(
        nextest_log_outcome(
            Some(100),
            Some(b"FAIL [ 0.01s] pkg a\n\xff\n(test aborted with signal 9: SIGKILL)")
        )
        .unwrap(),
        Outcome::ExternalKill
    );
    for code in [Some(4), Some(101), Some(102), Some(105), None] {
        assert!(nextest_log_outcome(code, None).is_err(), "{code:?}");
    }
}

#[test]
fn nextest_capture_is_not_a_status_stream() {
    for (status, expected) in [
        ("KILL", Outcome::ExternalKill),
        ("FAIL", Outcome::Fail),
        ("XFAIL", Outcome::Unable),
    ] {
        let log = format!(
            "  TRY 2 {status} [ 0.01s] (1/1) pkg a\n  stdout ───\n\n    FAIL [ 0.01s] pkg fake\n\n        FAIL [ 0.01s] (2/2) pkg fake2\n  stderr ───\n    PASS [ 0.01s] pkg a\n    Summary [ 0.01s] 1 timed out\n    TIMEOUT [ 0.01s] pkg timeout\n    (test aborted with signal 9: SIGKILL)\n"
        );
        assert_eq!(
            nextest_log_outcome(Some(100), Some(log.as_bytes())).unwrap(),
            expected,
            "{log}"
        );
    }
    let mut log = b"SIGKILL [ 0.01s] pkg a\nFAIL [ 0.01s] pkg oversized".to_vec();
    log.resize(2 * 1024 * 1024, 0xff);
    log.extend_from_slice(b"FAIL [ 0.02s] pkg suffix");
    assert_eq!(
        nextest_log_outcome(Some(100), Some(&log)).unwrap(),
        Outcome::ExternalKill
    );
    log.extend_from_slice(b"\n  stdout ");
    log.extend_from_slice("───\n    PASS [ 1s] pkg a\n────────────\n     Summary [ 0.01s] 2 failed\n        FAIL [ 0.01s] pkg real".as_bytes());
    assert_eq!(
        nextest_log_outcome(Some(100), Some(&log)).unwrap(),
        Outcome::Fail
    );
    for status in ["TRY 2 ABRT", "TRY 2 SEGV", "SIGBUS", "SIGILL", "SIGFPE"] {
        let log = format!("{status} [ 0.01s] pkg crash");
        assert_eq!(
            nextest_log_outcome(Some(100), Some(log.as_bytes())).unwrap(),
            Outcome::Fail,
            "{log}"
        );
    }
}

#[test]
fn nextest_exit_uses_the_last_attempt_per_test() {
    for row in include_str!("../../tests/data/nextest_exit.pict.tsv")
        .lines()
        .skip(1)
    {
        let fields: Vec<_> = row.split('\t').collect();
        let [first, last, replay, other] = fields.as_slice() else {
            panic!("{row}")
        };
        let reason = "  (test aborted with signal 9: SIGKILL)\n";
        let mut log = String::new();
        if *first != "none" {
            log.push_str("TRY 1 FAIL [ 0.01s] (1/2) pkg a\n");
            if *first == "kill" {
                log.push_str(reason);
            }
        }
        let prefix = if *first == "none" { "" } else { "TRY 2 " };
        let status = match *last {
            "signal" | "capture" => "SIGKILL",
            "fail" | "reason" | "body" => "FAIL",
            label => label,
        };
        log.push_str(&format!("{prefix}{status} [ 0.01s] (1/2) pkg a\n"));
        match *last {
            "reason" => log.push_str(reason),
            "body" => log.push_str("  stderr ───\n    (test aborted with signal 9: SIGKILL)\n"),
            "capture" => log.push_str("  stdout ───\n    FAIL [ 0.01s] pkg fake\n\n    Summary [ 0.01s] 1 timed out\n  stderr ───\n    PASS [ 0.01s] pkg a\n    TIMEOUT [ 0.01s] pkg fake2\n"),
            _ => {}
        }
        match *other {
            "yes" => log.push_str("FAIL [ 0.02s] (2/2) pkg b\n"),
            "kill" => log.push_str("SIGKILL [ 0.02s] (2/2) pkg b\n"),
            _ => {}
        }
        if *replay == "yes" {
            let count = if *other == "no" { 1 } else { 2 };
            log.push_str(&format!(
                "Summary [ 0.03s] 2 tests run: {count} failed\n{status} [ 0.01s] pkg a\n"
            ));
        }
        let expected = match (*last, *other) {
            (_, "yes") => Outcome::Fail,
            ("signal" | "reason" | "capture", _) | ("TMT" | "XFAIL", "kill") => {
                Outcome::ExternalKill
            }
            ("TMT", _) => Outcome::Timeout,
            ("XFAIL", _) => Outcome::Unable,
            _ => Outcome::Fail,
        };
        assert_eq!(
            nextest_log_outcome(Some(100), Some(log.as_bytes())).unwrap(),
            expected,
            "{row}: {log}"
        );
    }
}

#[cfg(unix)]
#[test]
fn external_sigkill_drains_libtest_failures() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch("last-failure");
    let exe = dir.join("failed.sh");
    fs::write(
        &exe,
        "#!/bin/sh\nprintf '%20000s\\ntest earlier ... FAILED\\n' ''\nkill -9 $$\n",
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let mut bin = quick_binary(Runner::Exe(exe));
    bin.cwd = dir.clone();
    bin.marks = dir.clone();
    bin.git_ceiling = dir.clone();
    assert_eq!(run_source_tests(&[&bin], 1).unwrap(), Outcome::Fail);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn external_sigkill_recovery_is_not_a_timeout() {
    let results = evaluate_jobs(2, 2, true, false, "retry", None, &|_, attempt| {
        Ok(JobResult {
            external_kill: !attempt.confirming,
            unable: !attempt.confirming,
            survived: attempt.confirming.then(Vec::new),
            ..JobResult::not_evaluated()
        })
    })
    .unwrap();
    for result in results {
        assert!(
            result.survived.is_some() && !result.first_pass_timeout,
            "{result:?}"
        );
    }
}

#[test]
fn test_polling_backs_off_and_respects_the_remaining_time() {
    let mut delay = TEST_POLL_INITIAL;
    for micros in [250, 500, 1_000, 2_000, 4_000, 5_000, 5_000] {
        assert_eq!(
            next_test_poll(&mut delay, Duration::from_secs(1)),
            Duration::from_micros(micros)
        );
    }
    let remaining = Duration::from_micros(120);
    assert_eq!(next_test_poll(&mut delay, remaining), remaining);
    assert_eq!(next_test_poll(&mut delay, Duration::ZERO), Duration::ZERO);
    assert_eq!(delay, Duration::from_millis(5));
}
/// A scratch directory of its own for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tmt-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("ws/src")).unwrap();
    fs::create_dir_all(dir.join("work/src")).unwrap();
    dir.canonicalize().unwrap()
}

#[cfg(unix)]
#[test]
fn a_descendant_cannot_keep_the_completed_runner_output_open() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = scratch("descendant-output");
    let work = dir.join("work");
    let exe = work.join("runner");
    fs::write(&exe, "#!/bin/sh\nsleep 8 &\nexit 0\n").unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let bin = TestBinary {
        name: "runner".into(),
        cwd: work.join("src"),
        marks: marks_dir(&work).unwrap(),
        git_ceiling: work,
        work_lock: None,
        tests: BTreeSet::new(),
        runner: Runner::Exe(exe),
        baseline: Duration::ZERO,
        untraced_baseline: None,
        timeout_diagnostic: std::sync::Once::new(),
        traced: Duration::ZERO,
        timeout: None,
        wrapper_grace: Duration::ZERO,
        wrapper_grace_counter: None,
        report_slow: false,
        disable_proptest_persistence: false,
        baseline_threads: None,
        filtered_timings: Default::default(),
        test_times: Default::default(),
        trace: Trace::default(),
        effects_baseline: std::sync::OnceLock::new(),
    };
    let started = Instant::now();
    assert_eq!(
        run_binary(
            &bin,
            None,
            &[],
            Duration::from_secs(2),
            RunOutput::FirstFailure,
            1
        )
        .unwrap(),
        Outcome::Pass
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "a descendant held the output pipe open"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_detached_descendant_does_not_hold_the_runner_open() {
    let dir = scratch("detached-output");
    let work = dir.join("work");
    let source = work.join("runner.rs");
    let exe = work.join("runner");
    fs::write(
        &source,
        r#"
use std::os::unix::process::CommandExt;
fn main() {
    let child = std::process::Command::new("sleep").arg("8").process_group(0).spawn().unwrap();
    std::fs::write("child.pid", child.id().to_string()).unwrap();
}
"#,
    )
    .unwrap();
    let output = Command::new("rustc")
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bin = TestBinary {
        name: "runner".into(),
        cwd: work.join("src"),
        marks: marks_dir(&work).unwrap(),
        git_ceiling: work,
        work_lock: None,
        tests: BTreeSet::new(),
        runner: Runner::Exe(exe),
        baseline: Duration::ZERO,
        untraced_baseline: None,
        timeout_diagnostic: std::sync::Once::new(),
        traced: Duration::ZERO,
        timeout: None,
        wrapper_grace: Duration::ZERO,
        wrapper_grace_counter: None,
        report_slow: false,
        disable_proptest_persistence: false,
        baseline_threads: None,
        filtered_timings: Default::default(),
        test_times: Default::default(),
        trace: Trace::default(),
        effects_baseline: std::sync::OnceLock::new(),
    };
    let started = Instant::now();
    let outcome = run_binary(
        &bin,
        None,
        &[],
        Duration::from_secs(2),
        RunOutput::FirstFailure,
        1,
    );
    let elapsed = started.elapsed();
    // This test alone owns the separate child group.
    let pid = fs::read_to_string(bin.cwd.join("child.pid"))
        .unwrap()
        .parse()
        .unwrap();
    kill_test_group(pid);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(outcome.unwrap(), Outcome::Pass);
    assert!(
        elapsed < Duration::from_secs(6),
        "a detached descendant held the output pipe open"
    );
}

fn set_modified(path: &Path, time: std::time::SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn modified(path: &Path) -> std::time::SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

/// What a run does to the working copy up to the build. `write` stands for the
/// instrumentation of the files in `selected`.
fn copy_run(dir: &Path, selected: &[&str], write: bool) -> WorkCopy {
    let (workspace, work) = (dir.join("ws"), dir.join("work"));
    let copy = work.join("src");
    let state = WorkCopy::open(&work, &copy);
    copy_tree(&workspace, &copy, &workspace, &|_| false, &state).unwrap();
    prune(&copy, &state).unwrap();
    for name in selected {
        let path = copy.join(name);
        let original = state.original(&path, &workspace).unwrap().unwrap();
        assert_eq!(original, fs::read_to_string(workspace.join(name)).unwrap());
        if write {
            state
                .write(&path, &format!("instrumented {original}"))
                .unwrap();
        } else {
            state.record(&path).unwrap(); // interrupted before the write
        }
    }
    if write {
        state.settle(&workspace).unwrap();
    }
    state
}

/// Rows generated by `pict formal/pict/workcopy.pict /o:3 /e:formal/pict/workcopy.seed.tsv`.
#[test]
fn work_copy_table() {
    let table = include_str!("../../tests/data/workcopy.pict.tsv");
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    let mut rows = 0;
    for (index, line) in table.lines().skip(1).enumerate() {
        let [earlier, source, selected] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("bad row: {line}");
        };
        let dir = scratch(&format!("copy-table-{index}"));
        let (file, copied) = (dir.join("ws/src/a.rs"), dir.join("work/src/src/a.rs"));
        let log = dir.join("work").join(WRITTEN_LOG);
        fs::write(&file, "v1").unwrap();
        set_modified(&file, hour_ago);
        match earlier {
            "none" => {}
            "plain" => drop(copy_run(&dir, &[], true)),
            "written" => drop(copy_run(&dir, &["src/a.rs"], true)),
            "logged_only" => drop(copy_run(&dir, &["src/a.rs"], false)),
            _ => panic!("{line}"),
        }
        if copied.exists() {
            set_modified(&copied, hour_ago);
        }
        let before = fs::read_to_string(&copied).ok();
        match source {
            "same" => {}
            "edited" => fs::write(&file, "version 2").unwrap(),
            "deleted" => fs::remove_file(&file).unwrap(),
            _ => panic!("{line}"),
        }
        let selected = selected == "yes";
        copy_run(&dir, if selected { &["src/a.rs"] } else { &[] }, true);

        let wanted = match (source, selected) {
            ("deleted", _) => None,
            ("same", true) => Some("instrumented v1".to_string()),
            ("same", false) => Some("v1".to_string()),
            (_, true) => Some("instrumented version 2".to_string()),
            (_, false) => Some("version 2".to_string()),
        };
        assert_eq!(fs::read_to_string(&copied).ok(), wanted, "{line}");
        assert_eq!(
            fs::read_to_string(&log).unwrap_or_default(),
            if selected { "src/a.rs\n" } else { "" },
            "{line}"
        );
        // What did not change was not written again, apart from the copy an
        // interrupted run left under a log entry.
        if before == wanted && wanted.is_some() && earlier != "logged_only" {
            assert_eq!(modified(&copied), hour_ago, "{line}");
        }
        // What did change looks new to cargo, although its source is an hour old:
        // a copy that kept the time of its source would not be rebuilt.
        if before != wanted && wanted.is_some() {
            assert!(
                modified(&copied) > hour_ago + Duration::from_secs(1800),
                "{line}"
            );
        }
        // A further run that instruments nothing leaves a plain copy.
        copy_run(&dir, &[], true);
        assert_eq!(
            fs::read_to_string(&copied).ok(),
            fs::read_to_string(&file).ok(),
            "{line}"
        );
        assert_eq!(fs::read_to_string(&log).unwrap(), "", "{line}");
        fs::remove_dir_all(&dir).unwrap();
        rows += 1;
    }
    assert_eq!(rows, 20);
}

#[test]
fn streaming_copy_comparison_matches_bytes() {
    use std::io::{self, Read};

    struct Chunks<'a> {
        rest: &'a [u8],
        chunk: usize,
        interrupt: bool,
        fail: bool,
    }

    impl Read for Chunks<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.interrupt {
                self.interrupt = false;
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.fail {
                self.fail = false;
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let limit = out.len().min(self.chunk);
            self.rest.read(&mut out[..limit])
        }
    }

    for row in include_str!("../../tests/data/workcopy-compare.pict.tsv")
        .lines()
        .skip(1)
    {
        let fields: Vec<_> = row.split('\t').collect();
        let [size, relation, reads] = fields.as_slice() else {
            panic!("{row}")
        };
        let size = match *size {
            "empty" => 0,
            "before" => 65535,
            "boundary" => 65536,
            "after" => 65537,
            "multi" => 131079,
            _ => panic!("{row}"),
        };
        let left: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
        let mut right = left.clone();
        match *relation {
            "equal" => (),
            "early" => right[0] ^= 1,
            "late" => right[size - 1] ^= 1,
            "suffix" => right.push(1),
            "shorter" => {
                right.pop();
            }
            _ => panic!("{row}"),
        }
        let make_reader = |first, rest, fail_first| Chunks {
            rest,
            chunk: if *reads == "regular" {
                usize::MAX
            } else if first {
                1031
            } else {
                2063
            },
            interrupt: *reads == "interrupted",
            fail: first == fail_first && *reads == "failed",
        };
        for (a, b, fail_first) in [
            (&left[..], &right[..], true),
            (&right[..], &left[..], false),
        ] {
            let compared = compare_streams(
                make_reader(true, a, fail_first),
                make_reader(false, b, fail_first),
            );
            if *reads == "failed" {
                assert_eq!(
                    compared.unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied,
                    "{row}"
                );
            } else {
                assert_eq!(compared.unwrap(), a == b, "{row}");
            }
        }
    }
}

#[test]
fn work_copy_keeps_modification_times() {
    let dir = scratch("copy-times");
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    let names = ["src/lib.rs", "src/plain.rs", "src/edited.rs"];
    for name in names {
        fs::write(dir.join("ws").join(name), format!("// {name}")).unwrap();
        set_modified(&dir.join("ws").join(name), hour_ago);
    }
    let copy = dir.join("work/src");
    let runtime = copy.join("src/__tmt_rt.rs");
    let run = || {
        let state = copy_run(&dir, &[], false);
        for name in ["src/lib.rs", "src/edited.rs"] {
            let original = state.original(&copy.join(name), &dir.join("ws")).unwrap();
            state
                .write(&copy.join(name), &format!("probe {}", original.unwrap()))
                .unwrap();
        }
        // A file of the tool's own, with no source: not taken for one to instrument.
        assert_eq!(state.original(&runtime, &dir.join("ws")).ok(), {
            if runtime.exists() { Some(None) } else { None }
        });
        state.write(&runtime, "runtime").unwrap();
        state.settle(&dir.join("ws")).unwrap();
    };
    run();
    for name in names.iter().map(|n| copy.join(n)).chain([runtime.clone()]) {
        set_modified(&name, hour_ago);
    }
    fs::write(dir.join("ws/src/edited.rs"), "// edited since").unwrap();
    run();
    // Nothing but the edited file was touched: cargo has one file to look at.
    for name in ["src/lib.rs", "src/plain.rs", "src/__tmt_rt.rs"] {
        assert_eq!(modified(&copy.join(name)), hour_ago, "{name}");
    }
    assert_ne!(modified(&copy.join("src/edited.rs")), hour_ago);
    assert_eq!(
        fs::read_to_string(copy.join("src/edited.rs")).unwrap(),
        "probe // edited since"
    );
    assert_eq!(
        fs::read_to_string(copy.join("src/lib.rs")).unwrap(),
        "probe // src/lib.rs"
    );
    assert_eq!(
        fs::read_to_string(dir.join("work").join(WRITTEN_LOG)).unwrap(),
        "src/__tmt_rt.rs\nsrc/edited.rs\nsrc/lib.rs\n"
    );
    // A source that was only touched is still what the copy holds: nothing to do.
    let later = hour_ago + Duration::from_secs(60);
    set_modified(&dir.join("ws/src/plain.rs"), later);
    run();
    assert_eq!(modified(&copy.join("src/plain.rs")), hour_ago);
    // Other bytes are copied, also where the size and the time of the source say
    // nothing (a file put back as it was long ago).
    let plain = fs::read_to_string(dir.join("ws/src/plain.rs")).unwrap();
    fs::write(dir.join("ws/src/plain.rs"), plain.to_uppercase()).unwrap();
    set_modified(
        &dir.join("ws/src/plain.rs"),
        hour_ago - Duration::from_secs(60),
    );
    run();
    assert_eq!(
        fs::read_to_string(copy.join("src/plain.rs")).unwrap(),
        plain.to_uppercase()
    );
    assert!(modified(&copy.join("src/plain.rs")) > later);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn work_copy_log_is_not_trusted() {
    let dir = scratch("copy-log");
    let (workspace, work) = (dir.join("ws"), dir.join("work"));
    let copy = work.join("src");
    let outside = dir.join("outside.txt");
    fs::write(&outside, "keep").unwrap();
    fs::write(workspace.join("src/a.rs"), "a").unwrap();
    // Entries that leave the copy are not entries.
    fs::write(
        work.join(WRITTEN_LOG),
        format!(
            "../../outside.txt\n{}\n\nsrc/../../../outside.txt\nsrc/a.rs\n",
            outside.display()
        ),
    )
    .unwrap();
    let state = WorkCopy::open(&work, &copy);
    assert_eq!(
        state.earlier,
        [copy.join("src/a.rs")].into_iter().collect::<HashSet<_>>()
    );
    copy_tree(&workspace, &copy, &workspace, &|_| false, &state).unwrap();
    state.settle(&workspace).unwrap();
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    assert_eq!(fs::read_to_string(copy.join("src/a.rs")).unwrap(), "a");

    // Nothing is written outside the copy, and a name that would break the log is refused.
    let state = WorkCopy::open(&work, &copy);
    assert!(state.write(&outside, "x").is_err());
    assert!(state.write(&copy.join("src/a\nb.rs"), "x").is_err());
    assert!(!copy.join("src/a\nb.rs").exists());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    fs::remove_dir_all(&dir).unwrap();
}
#[test]
fn work_copy_log_follows_every_write() {
    let dir = scratch("copy-log-order");
    let (workspace, work) = (dir.join("ws"), dir.join("work"));
    let copy = work.join("src");
    let log = work.join(WRITTEN_LOG);
    let names = ["h", "c", "f", "a", "e", "b", "g", "d"].map(|n| format!("src/{n}.rs"));
    for name in &names {
        fs::write(workspace.join(name), "x").unwrap();
    }
    let state = copy_run(&dir, &[], false);
    // The entry is there before the file changes, once.
    state.record(&copy.join(&names[0])).unwrap();
    state.record(&copy.join(&names[0])).unwrap();
    assert_eq!(fs::read_to_string(&log).unwrap(), "src/h.rs\n");
    assert_eq!(fs::read_to_string(copy.join(&names[0])).unwrap(), "x");
    for name in &names {
        state.write(&copy.join(name), "probe").unwrap();
    }
    state.settle(&workspace).unwrap();
    let mut sorted = names.to_vec();
    sorted.sort();
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        sorted.iter().map(|n| format!("{n}\n")).collect::<String>()
    );

    // After the log was trimmed, a later write is logged again.
    let state = copy_run(&dir, &[], false);
    state.settle(&workspace).unwrap();
    assert_eq!(fs::read_to_string(&log).unwrap(), "");
    state.write(&copy.join(&names[3]), "probe").unwrap();
    assert_eq!(fs::read_to_string(&log).unwrap(), "src/a.rs\n");
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn sync_copies_what_is_not_up_to_date_and_nothing_else() {
    let dir = scratch("copy-sync");
    let (workspace, work) = (dir.join("ws"), dir.join("work"));
    let copy = work.join("src");
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    for name in [
        "same",
        "longer",
        "newer",
        "was_dir",
        "was_link",
        "short_link",
        "twin_link",
        "shorter",
    ] {
        fs::write(workspace.join("src").join(name), "source").unwrap();
        set_modified(&workspace.join("src").join(name), hour_ago);
    }
    // A file that cannot be written to is copied like any other.
    let locked = workspace.join("src/locked");
    fs::write(&locked, "read only").unwrap();
    let mut permissions = fs::metadata(&locked).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&locked, permissions).unwrap();
    fs::create_dir_all(copy.join("src/was_dir/inner")).unwrap();
    // The same size and newer, and not the same: no copy of the source.
    fs::write(copy.join("src/same"), "SOURCE").unwrap();
    // A copy is one whatever its time says, and keeps that time (nothing to rebuild).
    fs::write(workspace.join("src/copied"), "as it is").unwrap();
    fs::write(copy.join("src/copied"), "as it is").unwrap();
    let long_ago = hour_ago - Duration::from_secs(7200);
    set_modified(&copy.join("src/copied"), long_ago);
    // A directory of the copy that has become a link is not walked into.
    let elsewhere = dir.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, copy.join("linked")).unwrap();
    fs::create_dir_all(workspace.join("linked/deep")).unwrap();
    fs::write(workspace.join("linked/deep/z"), "z").unwrap();
    fs::write(copy.join("src/longer"), "SOURCE+").unwrap();
    fs::write(copy.join("src/newer"), "SOURCE").unwrap();
    set_modified(&copy.join("src/newer"), hour_ago - Duration::from_secs(60));
    // A link in the copy is replaced, not written through.
    let outside = dir.join("outside");
    fs::write(&outside, "keep").unwrap();
    std::os::unix::fs::symlink(&outside, copy.join("src/was_link")).unwrap();
    // Not even one to a file that holds what the source holds.
    let twin = dir.join("twin");
    fs::write(&twin, "source").unwrap();
    std::os::unix::fs::symlink(&twin, copy.join("src/twin_link")).unwrap();
    // The beginning of the source is not the source.
    fs::write(copy.join("src/shorter"), "sour").unwrap();
    // Not even one whose own size and time would pass for the file's.
    std::os::unix::fs::symlink("abcdef", copy.join("src/short_link")).unwrap();
    // What the run does not want goes, with the directories it leaves empty.
    fs::create_dir_all(copy.join("old/deep")).unwrap();
    fs::write(copy.join("old/deep/x"), "x").unwrap();
    fs::create_dir_all(workspace.join("keep/deep")).unwrap();
    fs::write(workspace.join("keep/deep/y"), "y").unwrap();

    copy_run(&dir, &[], true);
    let read = |name: &str| fs::read_to_string(copy.join(name)).unwrap();
    assert_eq!(read("src/locked"), "read only");
    assert_eq!(read("src/copied"), "as it is");
    assert_eq!(
        fs::metadata(copy.join("src/copied"))
            .unwrap()
            .modified()
            .unwrap(),
        long_ago
    );
    assert_eq!(read("linked/deep/z"), "z");
    assert!(fs::symlink_metadata(copy.join("linked")).unwrap().is_dir());
    assert_eq!(
        fs::read_dir(&elsewhere).unwrap().count(),
        0,
        "nothing written through"
    );
    for name in [
        "src/same",
        "src/longer",
        "src/newer",
        "src/was_dir",
        "src/was_link",
        "src/short_link",
        "src/twin_link",
        "src/shorter",
    ] {
        assert_eq!(read(name), "source", "{name}");
        assert!(
            fs::symlink_metadata(copy.join(name)).unwrap().is_file(),
            "{name}"
        );
    }
    assert!(
        fs::symlink_metadata(copy.join("src/was_link"))
            .unwrap()
            .is_file()
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    assert!(!copy.join("old").exists());
    assert_eq!(read("keep/deep/y"), "y");
    fs::remove_dir_all(&dir).unwrap();
}
#[test]
fn a_finding_keeps_its_number_when_the_one_before_it_is_closed() {
    let source = "impl S {\n    fn f(a: u8, b: u8) -> u8 {\n        let x = if a > b { 1 } else { 0 };\n        let y = if a > b { 2 } else { 0 };\n        x + y\n    }\n}\nfn g(a: u8, b: u8) -> bool {\n    a > b\n}\n";
    let found = instrument::discover(source, 0).unwrap();
    let mut all: Vec<SitePlace> = found
        .sites
        .iter()
        .map(|site| SitePlace::of(report::location("", site)))
        .collect();
    let again = found
        .sites
        .iter()
        .find(|s| s.line == 3 && s.text == "a > b");
    all.push(SitePlace::of(report::location("", again.unwrap())));
    all.reverse();
    let places = [FilePlaces {
        display: "src/lib.rs",
        source,
        lines: &scope::LineIndex::new(source),
        places: &all,
    }];
    let gap = |line: usize, column: usize, file: &str| Finding::InputGap {
        at: report::Location {
            file: file.to_string(),
            line,
            column,
            code: "a > b".to_string(),
            ..report::Location::default()
        },
        survivors: vec![],
        survivor_count: 0,
        add_tests: vec![],
        observed: None,
        tests: vec![],
        verified: true,
        likely_equivalent: None,
    };
    let name = |finding: &Finding| {
        let at = finding.at();
        (at.item.clone(), at.id.clone())
    };
    // Only the second of the two in `f` is a finding: it is still the second.
    let mut findings = [
        gap(4, 20, "src/lib.rs"),
        gap(9, 5, "src/lib.rs"),
        gap(9, 5, "src/other.rs"),
        gap(5, 9, "src/lib.rs"), // A finding without a corresponding catalogued location.
    ];
    name_findings(&mut findings, &places);
    assert_eq!(
        name(&findings[0]),
        (
            "S::f".to_string(),
            "input_gap|src/lib.rs|S::f|a > b|1".to_string()
        )
    );
    assert_eq!(
        name(&findings[1]),
        (
            "g".to_string(),
            "input_gap|src/lib.rs|g|a > b|0".to_string()
        )
    );
    // A finding of a file that is not among the given ones is left without a name.
    assert_eq!(name(&findings[2]), (String::new(), String::new()));
    assert_eq!(
        name(&findings[3]),
        (
            "S::f".to_string(),
            "input_gap|src/lib.rs|S::f|a > b|2".to_string()
        )
    );
}

/// The findings of one place that were printed alike have ids of their own, which do not
/// depend on which of the others are findings.
#[test]
fn findings_at_one_place_have_ids_of_their_own() {
    let long = "a_rather_long_name_of_a_function";
    let source = format!(
        "fn size(n: usize) -> Option<usize> {{\n    let m = n;\n    m.checked_add(1)\n}}\n\
         fn sum(x: u32) -> u32 {{\n    {long}(x) + {long}(x) + {long}(x) + x - 7\n}}\n\
         fn bound(x: i32) -> i32 {{\n    x.clamp(1, 9)\n}}\n"
    );
    let found = instrument::discover(&source, 0).unwrap();
    let places: Vec<SitePlace> = found
        .sites
        .iter()
        .chain(&found.rebuild_sites)
        .map(|site| SitePlace::of(report::location("", site)))
        .collect();
    let lines = scope::LineIndex::new(&source);
    let places = [FilePlaces {
        display: "src/lib.rs",
        source: &source,
        lines: &lines,
        places: &places,
    }];
    let gap = |at: report::Location, survivor: &str| Finding::AssertionGap {
        at,
        survivors: vec![survivor.to_string()],
        tests: vec![],
        effects: vec![],
        effects_of: None,
        effects_missing: None,
        witness: None,
        likely_equivalent: None,
    };
    let mut all: Vec<Finding> = vec![];
    for site in &found.sites {
        let at = report::location("src/lib.rs", site);
        let mutants = match site.kind {
            SiteKind::Clamp { .. } => vec![Mutation::ClampDropLower, Mutation::ClampDropUpper],
            _ => vec![Mutation::Delete],
        };
        for mutation in mutants {
            let mut at = at.clone();
            at.origin.mutant = mutation.further_gap().unwrap_or_default();
            all.push(gap(at, &mutation.encode()));
        }
    }
    // Changes undone since a revision, which are not at the place of a site.
    for (line, what) in [(3, "one"), (3, "two"), (3, "two")] {
        let at = report::Location {
            file: "src/lib.rs".into(),
            line,
            column: 1,
            code: "m.checked_add(1)".into(),
            ..Default::default()
        };
        all.push(gap(at, what));
    }
    let ids = |findings: &[Finding]| -> Vec<String> {
        findings.iter().map(|f| f.at().id.clone()).collect()
    };
    let named = |mut findings: Vec<Finding>| {
        name_findings(&mut findings, &places);
        findings
    };
    let together = named(all.clone());
    let distinct: BTreeSet<String> = ids(&together).into_iter().collect();
    assert_eq!(distinct.len(), all.len(), "{:#?}", ids(&together));

    // Without what sets them apart they are fewer, by each of the ways they can meet.
    let shared = |code: &str| {
        let of_code: Vec<&Finding> = together
            .iter()
            .filter(|f| f.at().code.starts_with(code))
            .collect();
        let shared: BTreeSet<&str> = of_code
            .iter()
            .map(|f| report::shared_finding_id(&f.at().id))
            .collect();
        (of_code.len(), shared.len())
    };
    let (size, size_shared) = shared("fn size");
    assert!(size > 2 && size_shared == 1, "result and values: {size}");
    let (cut, cut_shared) = shared(long);
    assert!(cut > cut_shared, "cut to the same code: {cut} {cut_shared}");
    assert_eq!(shared("x.clamp"), (2, 1));
    assert_eq!(shared("m.checked_add"), (3, 1));

    // Alone, each finding of a site has the id it had among the others.
    for (index, finding) in all.iter().enumerate() {
        if !finding.at().origin.site.is_empty() {
            let alone = named(vec![finding.clone()]);
            assert_eq!(ids(&alone)[0], ids(&together)[index]);
        }
    }

    // Where the code ends: a signature, and an expression.
    let end_of = |code: &str| {
        let finding = together.iter().find(|f| f.at().code.starts_with(code));
        finding.unwrap().at().end
    };
    assert_eq!(end_of("fn size"), Some((1, 35)));
    assert_eq!(end_of("x.clamp"), Some((9, 18)));
}

/// From where a finding is to where its code ends is the code it names, or the operator it
/// is at in a chain. In every kind of site, also behind characters of several bytes.
#[test]
fn a_finding_ends_where_the_code_it_names_ends() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let sources = vec![
        "fn f(a: bool, b: bool, c: &str) -> bool {\n    c == \"\u{e9}\u{1f600}\" && a\n        || b\n}\n"
            .to_string(),
        // Self-contained coverage of all 30 `SiteKind::name` variants so packaged `cargo test --lib`
        // (which excludes `fixtures/`) still exercises every kind.
        "struct Pair { a: i32, b: i32 }\n\
         fn g(s: &str, x: f64, n: u32, i: i32, v: &[u32], m: &mut Vec<u32>, base: Pair) -> i32 {\n\
         if !s.is_empty() { m.push(n); }\n\
         let mut acc = (n + 1).max(2);\n\
         let _p = Pair { a: -i, ..base };\n\
         for k in 0..n {\n\
             if k == 1 { break; }\n\
             acc = acc.wrapping_add(k);\n\
         }\n\
         let _ = (v.first(), s.trim(), n.to_be_bytes(), v.iter().position(|y| *y == n));\n\
         let _ = (s.starts_with(\"\u{e9}\"), s.replace(\"\u{e9}\", \"e\"), i.clamp(1, 9));\n\
         let _ = (x.floor(), v.iter().any(|y| *y > n), n.saturating_add(1), i.abs());\n\
         let _ = (s.eq_ignore_ascii_case(\"a\"), v.iter().take(3).count(), n.leading_zeros());\n\
         let _ = (matches!(n, 1 | 2 | 3), (1..=9).contains(&n), [\"a\", \"b\"].contains(&s));\n\
         match n { 0 => 0, k if k > 1 => return 1, _ => acc as i32 }\n}\n\
         const fn h(x: u32) -> u32 { x + 1 }\n\
         fn res(x: u32) -> Result<u32, ()> { if x > 0 { Ok(x) } else { Err(()) } }\n"
            .to_string(),
    ];
    let check_source = |source: &str, kinds: &mut BTreeSet<&'static str>| {
        let found = instrument::discover(source, 0).unwrap();
        let lines = scope::LineIndex::new(source);
        let file = FilePlaces {
            display: "src/lib.rs",
            source,
            lines: &lines,
            places: &[],
        };
        for site in found.sites.iter().chain(&found.rebuild_sites) {
            let mut at = report::location("src/lib.rs", site);
            file.mark_end(&mut at);
            let offset = |(line, column)| lines.offset_of(source, line, column).unwrap();
            let code = &source[offset((at.line, at.column))..offset(at.end.unwrap())];
            match site.kind {
                SiteKind::Logic { and, .. } => assert_eq!(code, if and { "&&" } else { "||" }),
                // The name of an arm leaves out what it does.
                SiteKind::Arm { .. } => {
                    assert!(code.starts_with(site.text.trim_end_matches("..")), "{code}")
                }
                _ => assert_eq!(code, site.text, "{:?}", site.kind),
            }
            kinds.insert(site.kind.name());
        }
    };
    let mut kinds = BTreeSet::new();
    for source in &sources {
        check_source(source, &mut kinds);
    }
    // All that `SiteKind::name` tells apart (verified without `fixtures/`, which are excluded
    // from packaged crates).
    assert_eq!(kinds.len(), 30, "{kinds:?}");
    if fixture.is_dir() {
        for package in fs::read_dir(fixture).unwrap() {
            if let Ok(source) = fs::read_to_string(package.unwrap().path().join("src/lib.rs")) {
                check_source(&source, &mut kinds);
            }
        }
    }
}

/// `|` also parts the pieces of a name, and a file may have one in its own.
#[test]
fn findings_of_two_files_do_not_get_one_id() {
    // `x.rs|g|y+1` in `f` of one, and `y+1` in `g` of the other.
    let sources = [
        (
            "src/a.rs",
            "fn f(x: P, g: u8, y: u8) -> u8 {\n    x.rs|g|y+1\n}\n",
        ),
        ("src/a.rs|f|x.rs", "fn g(y: u8) -> u8 {\n    y+1\n}\n"),
    ];
    let found = sources.map(|(_, source)| instrument::discover(source, 0).unwrap());
    let lines = sources.map(|(_, source)| scope::LineIndex::new(source));
    let places = found.each_ref().map(|found| {
        (found.sites.iter())
            .map(|site| SitePlace::of(report::location("", site)))
            .collect::<Vec<_>>()
    });
    let files: Vec<FilePlaces> = (0..2)
        .map(|i| FilePlaces {
            display: sources[i].0,
            source: sources[i].1,
            lines: &lines[i],
            places: &places[i],
        })
        .collect();
    let gap = |i: usize, code: &str| {
        let site = found[i].sites.iter().find(|site| site.text == code);
        Finding::AssertionGap {
            at: report::location(sources[i].0, site.unwrap()),
            survivors: vec!["deleted".into()],
            tests: vec![],
            effects: vec![],
            effects_of: None,
            effects_missing: None,
            witness: None,
            likely_equivalent: None,
        }
    };
    let named = |mut findings: Vec<Finding>| -> Vec<String> {
        name_findings(&mut findings, &files);
        findings.iter().map(|f| f.at().id.clone()).collect()
    };
    let both = named(vec![gap(0, "x.rs|g|y+1"), gap(1, "y+1")]);
    assert_eq!(both[0], "assertion_gap|src/a.rs|f|x.rs|g|y+1|0");
    assert_eq!(report::shared_finding_id(&both[1]), both[0]);
    assert_ne!(both[0], both[1]);
    // Whether the other file has a finding makes no difference.
    assert_eq!(named(vec![gap(1, "y+1")]), both[1..]);
}

#[test]
fn an_audit_searches_only_the_jobs_for_its_site() {
    let jobs: Vec<_> = [1, 1, 3, 8, 8]
        .into_iter()
        .map(|site| Job {
            site,
            mutation: Mutation::Negate,
            tests: vec![],
        })
        .collect();
    for (site, range) in [
        (0, 0..0),
        (1, 0..2),
        (2, 2..2),
        (3, 2..3),
        (4, 3..3),
        (8, 3..5),
        (9, 5..5),
    ] {
        let found = jobs_for_site(&jobs, site);
        assert_eq!(found, range);
        assert_eq!(
            found
                .clone()
                .find(|&index| jobs[index].mutation == Mutation::Negate),
            jobs.iter()
                .position(|job| job.site == site && job.mutation == Mutation::Negate)
        );
    }
}

#[test]
fn an_audit_takes_its_sample_evenly_and_the_same_every_time() {
    assert_eq!(spread(0, 3), Vec::<usize>::new());
    assert_eq!(spread(5, 0), Vec::<usize>::new());
    assert_eq!(spread(3, 3), [0, 1, 2]);
    assert_eq!(spread(3, 10), [0, 1, 2]);
    assert_eq!(spread(10, 1), [0]);
    assert_eq!(spread(10, 3), [0, 3, 6]);
    assert_eq!(spread(10, 5), [0, 2, 4, 6, 8]);
    assert_eq!(spread(4, 3), [0, 1, 2]);
    assert_eq!(spread(7, 6), [0, 1, 2, 3, 4, 5]);
}

#[test]
fn a_mutant_of_the_source_is_the_mutation_its_probe_runs() {
    // The runtime and the driver have to mean the same status.
    // The runtime ends a run it gives up as a failed one: the mark says which it was.
    assert_ne!(crate::tmt_rt::CANNOT_EVALUATE, 0);
    let source = "fn f(a: i32, b: i32, ok: bool, k: Option<i32>, base: O) -> O { \
                      go(); \
                      let x = match k { Some(n) if n > 1 => !ok && a < b, _ => -a + b > 0 || ok }; \
                      for _ in a..b {} for _ in a..=b {} \
                      O { on: x, ..base } }";
    let found = instrument::discover(source, 0).unwrap().sites;
    let mut seen = BTreeSet::new();
    for site in &found {
        for mutant in instrument::source_mutants(site) {
            let kind = format!("{:?}", site.kind);
            let kind = kind.split([' ', '{', '(']).next().unwrap().to_string();
            seen.insert((
                kind,
                mutant.into.clone(),
                format!("{:?}", mutation_of(site, &mutant)),
            ));
        }
    }
    let expected = [
        ("Arith", "*", "ArithSwap2"),
        ("Arith", "-", "ArithSwap"),
        ("Arm", "Some(n) if n > 1", "Delete"),
        ("Body", "Default::default()", "Delete"),
        ("Cmp", "<", "Op(Lt)"),
        ("Cmp", "<=", "Op(Le)"),
        ("Cmp", "==", "Op(Eq)"),
        ("Cmp", ">", "Op(Gt)"),
        ("Cmp", ">=", "Op(Ge)"),
        ("Field", "on", "Delete"),
        ("Guard", "true", "Const(true)"),
        ("Logic", "&&", "LogicSwap"),
        ("Logic", "||", "LogicSwap"),
        ("Neg", "", "Delete"),
        ("Not", "", "DropNot"),
        ("Range", "..", "RangeEnd"),
        ("Range", "..=", "RangeEnd"),
        ("Stmt", "", "Delete"),
    ];
    // A comparison is planned in other words than it is written in: the mutations
    // that are the same change, as an audit looks for them.
    let like = |source: &str, into: &str| -> Vec<Mutation> {
        let sites = instrument::discover(source, 0).unwrap().sites;
        let site = sites
            .iter()
            .find(|site| matches!(site.kind, SiteKind::Cmp { .. }))
            .unwrap();
        let mutant = instrument::source_mutants(site)
            .into_iter()
            .find(|mutant| mutant.into == into)
            .unwrap();
        mutations_like(site, &mutant, true)
    };
    use plan::CmpOp::*;
    for (op, into, expected) in [
        ("==", "!=", vec![Mutation::Op(Ne), Mutation::Negate]),
        ("!=", "==", vec![Mutation::Op(Eq), Mutation::Negate]),
        ("<=", ">", vec![Mutation::Op(Gt), Mutation::Negate]),
        (">=", "<", vec![Mutation::Op(Lt), Mutation::Negate]),
        ("<", "<=", vec![Mutation::Op(Le), Mutation::Shift(1)]),
        (">", ">=", vec![Mutation::Op(Ge), Mutation::Shift(-1)]),
        ("<", "==", vec![Mutation::Op(Eq)]),
        ("<", ">", vec![Mutation::Op(Gt)]),
        (">", "==", vec![Mutation::Op(Eq)]),
        (">", "<", vec![Mutation::Op(Lt)]),
    ] {
        let source = format!("fn f(a: i32, b: i32) -> bool {{ a {op} b }}");
        assert_eq!(like(&source, into), expected, "{op} as {into}");
    }
    // Where the tests gave operands without an order, the negation of `>=` is not
    // `<`: only the operator itself is the same change. `!=` is still the negation.
    let unordered = |op: &str, into: &str| -> Vec<Mutation> {
        let source = format!("fn f(a: f64, b: f64) -> bool {{ a {op} b }}");
        let sites = instrument::discover(&source, 0).unwrap().sites;
        let site = sites
            .iter()
            .find(|site| matches!(site.kind, SiteKind::Cmp { .. }))
            .unwrap();
        let mutant = instrument::source_mutants(site)
            .into_iter()
            .find(|mutant| mutant.into == into)
            .unwrap();
        mutations_like(site, &mutant, false)
    };
    assert_eq!(unordered(">=", "<"), [Mutation::Op(Lt)]);
    assert_eq!(unordered("<=", ">"), [Mutation::Op(Gt)]);
    assert_eq!(unordered("==", "!="), [Mutation::Op(Ne), Mutation::Negate]);
    // The moved bound is the operator it is taken for, at every distance.
    for d in -3..=3 {
        assert_eq!(
            plan::eval_mutated_d(Lt, Mutation::Shift(1), d),
            Le.eval_d(d)
        );
        assert_eq!(
            plan::eval_mutated_d(Gt, Mutation::Shift(-1), d),
            Ge.eval_d(d)
        );
    }
    let seen: Vec<(&str, &str, &str)> = seen
        .iter()
        .map(|(kind, into, mutation)| (kind.as_str(), into.as_str(), mutation.as_str()))
        .collect();
    assert_eq!(seen, expected);
}

#[test]
fn the_mark_of_a_run_is_a_new_file_and_says_one_of_three_things() {
    let dir = scratch("unable-mark");
    fs::create_dir_all(&dir).unwrap();
    let runs = std::sync::atomic::AtomicUsize::new(0);
    let name = |n: usize| dir.join(format!("tmt-unable-{}-{n}", std::process::id()));
    // A file of the name that would be next belongs to someone: it is not emptied,
    // and the mark gets another name.
    fs::write(name(0), "not ours").unwrap();
    fs::write(name(1), "nor this").unwrap();
    let mark = reserve_file(&dir, "unable", &runs).unwrap();
    assert_eq!(mark, name(2));
    assert!(mark.is_absolute());
    assert_eq!(fs::read_to_string(&mark).unwrap(), "");
    assert_eq!(fs::read_to_string(name(0)).unwrap(), "not ours");
    assert_eq!(fs::read_to_string(name(1)).unwrap(), "nor this");
    // Still there after the run: the run went to its end, and the mark is taken away.
    assert!(!release_mark(&mark).unwrap());
    assert!(!mark.exists());
    // Gone: the run gave up.
    let mark = reserve_file(&dir, "unable", &runs).unwrap();
    assert_eq!(mark, name(3));
    fs::remove_file(&mark).unwrap();
    assert!(release_mark(&mark).unwrap());
    // There, and not to be taken away (a directory is not a file to remove): neither
    // of the two, and said as an error. Whoever runs the tests, with whatever rights.
    let in_the_way = dir.join("a-directory");
    fs::create_dir_all(&in_the_way).unwrap();
    let refused = format!("{:#}", release_mark(&in_the_way).unwrap_err());
    assert!(refused.contains("cannot tell whether"), "{refused}");
    assert!(refused.contains("a-directory"), "{refused}");
    assert!(in_the_way.is_dir());
    // A mark cannot be made in what is no directory, and that is not tried for ever.
    let unmade = format!("{:#}", reserve_file(&name(0), "unable", &runs).unwrap_err());
    assert!(unmade.contains("creating"), "{unmade}");
    assert_eq!(fs::read_to_string(name(0)).unwrap(), "not ours");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_directory_of_the_marks_is_made_or_used_and_nothing_is_removed_for_it() {
    let dir = scratch("marks-dir");
    let work = dir.join("work");
    // Not there: made. There as a directory, with whatever is in it: used.
    assert_eq!(marks_dir(&work).unwrap(), work.join("marks"));
    assert!(work.join("marks").is_dir());
    fs::write(work.join("marks/left-over"), "x").unwrap();
    assert_eq!(marks_dir(&work).unwrap(), work.join("marks"));
    assert_eq!(
        fs::read_to_string(work.join("marks/left-over")).unwrap(),
        "x"
    );
    // A file of that name is somebody's: it stays, and the run does not start.
    let taken = dir.join("taken");
    fs::create_dir_all(&taken).unwrap();
    fs::write(taken.join("marks"), "grades of the class").unwrap();
    let said = format!("{:#}", marks_dir(&taken).unwrap_err());
    assert!(
        said.contains("is in the way") && said.contains("marks"),
        "{said}"
    );
    assert_eq!(
        fs::read_to_string(taken.join("marks")).unwrap(),
        "grades of the class"
    );
    // So is a link, whatever it points to: neither followed nor removed.
    #[cfg(unix)]
    {
        let linked = dir.join("linked");
        let elsewhere = dir.join("elsewhere");
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, linked.join("marks")).unwrap();
        assert!(marks_dir(&linked).is_err());
        assert!(
            fs::symlink_metadata(linked.join("marks"))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn what_the_runs_left_is_said_only_when_there_was_something() {
    assert_eq!(leftover_note(0, 0), None);
    assert_eq!(
        leftover_note(3, 0).unwrap(),
        "stopped 3 processes that the tests had left running after their run"
    );
    assert_eq!(
        leftover_note(0, 2).unwrap(),
        "after 2 runs something the tests started may still be running (it could not be \
             found or stopped)"
    );
    let both = leftover_note(1, 1).unwrap();
    assert!(both.starts_with("stopped 1 processes") && both.contains("; after 1 runs"));
}

#[test]
fn a_predicted_survivor_is_unstable_only_when_a_re_run_was_found_out() {
    let run = |survived: bool, unable: bool, unconfirmed_timeout: bool| JobResult {
        external_kill: false,
        first_pass_timeout: unconfirmed_timeout,
        unconfirmed_timeout,
        survived: survived.then(Vec::new),
        timed_out: unconfirmed_timeout,
        unable,
        spent: false,
    };
    let passed = || run(true, false, false);
    let found_out = || run(false, false, false);
    let unable = || run(false, true, false);
    let unconfirmed = || run(false, false, true);
    let of = |runs: Vec<JobResult>| Prediction::of(runs.iter());
    assert_eq!(of(vec![]), Prediction::Confirmed);
    assert_eq!(of(vec![passed(), passed()]), Prediction::Confirmed);
    assert_eq!(of(vec![passed(), found_out()]), Prediction::Refuted);
    assert_eq!(of(vec![found_out(), passed()]), Prediction::Refuted);
    // A run that says nothing does not hide one that was found out, in either order.
    assert_eq!(of(vec![unable(), found_out()]), Prediction::Refuted);
    assert_eq!(of(vec![found_out(), unconfirmed()]), Prediction::Refuted);
    assert_eq!(of(vec![passed(), unable()]), Prediction::Unknown);
    assert_eq!(of(vec![unable(), passed()]), Prediction::Unknown);
    assert_eq!(of(vec![unconfirmed()]), Prediction::Unknown);
}

#[cfg(unix)]
#[test]
fn a_build_that_failed_is_not_code_the_compiler_refused() {
    use std::os::unix::process::ExitStatusExt;
    let output = |status: i32, stdout: &str, stderr: &str| std::process::Output {
        status: std::process::ExitStatus::from_raw(status),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    };
    // The work copy of the workspace, which rustc names absolute files in.
    let copy = Path::new("/work/src");
    // An error-level message with a code (or none) and a primary span in `file` (or none).
    let error = |code: Option<&str>, file: Option<&str>, message: &str| {
        let code = code.map_or("null".to_string(), |code| {
            format!(r#"{{"code":"{code}","explanation":null}}"#)
        });
        let spans = file.map_or(String::new(), |file| {
            format!(r#"{{"file_name":"{file}","byte_start":0,"line_start":1,"is_primary":true}}"#)
        });
        format!(
            r#"{{"reason":"compiler-message","message":{{"level":"error","code":{code},"message":"{message}","rendered":"error: {message}","spans":[{spans}]}}}}"#
        )
    };
    let refusal = error(Some("E0308"), Some("src/lib.rs"), "mismatched types");
    let warning = r#"{"reason":"compiler-message","message":{"level":"warning","message":"unused","rendered":"warning: unused","spans":[]}}"#;
    let judged = |stdout: &str| {
        source_build(
            &output(101 << 8, stdout, "error: could not compile"),
            Some(copy),
        )
    };
    // A wait status: exit code 101 is 101 << 8, a signal is its number.
    assert_eq!(
        source_build(&output(0, warning, ""), Some(copy)),
        SourceBuild::Built
    );
    assert_eq!(judged(&refusal), SourceBuild::Refused);
    // Ended badly with nothing said against the code: killed, or cargo itself failed.
    let killed = source_build(&output(9, warning, "Compiling x\nlast words"), Some(copy));
    assert!(
        matches!(&killed, SourceBuild::Failed(why) if why.contains("last words")),
        "{killed:?}"
    );
    let cargo = source_build(
        &output(
            101 << 8,
            "",
            "error: failed to open lock\nno space left on device",
        ),
        Some(copy),
    );
    assert!(
        matches!(&cargo, SourceBuild::Failed(why) if why.contains("no space left")),
        "{cargo:?}"
    );

    // An error at the workspace's code is a refusal wherever in the workspace it shows,
    // with a code or without one.
    for stdout in [
        // A constant the mutant changed breaks an array type in another module.
        error(Some("E0308"), Some("src/consumer.rs"), "mismatched types"),
        // A lint that is denied.
        error(
            Some("unused_variables"),
            Some("src/lib.rs"),
            "unused variable",
        ),
        // Errors that rustc gives without a code.
        error(
            None,
            Some("src/lib.rs"),
            "lifetime may not live long enough",
        ),
        error(None, Some("src/lib.rs"), "argument never used"),
        // A file included by an absolute path (`CARGO_MANIFEST_DIR`) in the work copy.
        error(
            Some("E0308"),
            Some("/work/src/src/rules.rs"),
            "mismatched types",
        ),
    ] {
        assert_eq!(judged(&stdout), SourceBuild::Refused, "{stdout}");
    }
    // Nothing said against the workspace's code: no span, a span only outside the
    // workspace, an error that carries a failure to read or to load a crate.
    let secondary_only = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308","explanation":null},"message":"x","rendered":"error: x","spans":[{"file_name":"src/lib.rs","byte_start":0,"line_start":1,"is_primary":false}]}}"#;
    for stdout in [
        error(None, None, "linking with `cc` failed: exit status: 1"),
        error(
            None,
            None,
            "failed to write output: No space left on device (os error 28)",
        ),
        error(None, None, "aborting due to 1 previous error"),
        error(
            None,
            Some("src/lib.rs"),
            "couldn't read `src/data.bin`: No such file or directory (os error 2)",
        ),
        error(
            Some("E0786"),
            Some("src/lib.rs"),
            "found invalid metadata files for crate `dep`",
        ),
        error(
            Some("E0463"),
            Some("src/lib.rs"),
            "can't find crate for `dep`",
        ),
        error(
            Some("E0308"),
            Some("/home/u/.cargo/registry/src/x/lib.rs"),
            "x",
        ),
        error(
            Some("E0308"),
            Some("/rustc/0123/library/core/src/lib.rs"),
            "x",
        ),
        error(Some("E0308"), Some("<anon>"), "x"),
        error(Some("E0308"), None, "x"),
        secondary_only.to_owned(),
    ] {
        let built = judged(&stdout);
        assert!(
            matches!(built, SourceBuild::Failed(_)),
            "{stdout}: {built:?}"
        );
    }
    // One error at the workspace's code among them is a refusal.
    let mixed = format!(
        "{}\n{refusal}",
        error(None, None, "aborting due to 1 previous error")
    );
    assert_eq!(judged(&mixed), SourceBuild::Refused);
}

/// The refusal rule over the pairwise table PICT generated from the span of an error,
/// its code, whether it carries an I/O error, and whether the workspace root is known.
#[cfg(unix)]
#[test]
fn a_build_is_refused_only_by_an_error_at_the_workspace_that_is_not_infrastructure() {
    use std::os::unix::process::ExitStatusExt;
    let rows = [
        "absolute_in_copy E0308 none given",
        "relative none os_error given",
        "relative E0786 none given",
        "absolute_outside E0308 os_error absent",
        "secondary_only E0308 none absent",
        "absolute_outside none none absent",
        "angle none none absent",
        "none none os_error absent",
        "absolute_outside E0786 os_error absent",
        "relative E0308 os_error absent",
        "angle E0786 os_error given",
        "secondary_only E0786 os_error given",
        "secondary_only none none given",
        "absolute_in_copy E0786 os_error given",
        "none E0786 none given",
        "none E0308 os_error absent",
        "angle E0308 none absent",
        "absolute_in_copy none os_error given",
        "absolute_outside E0786 none given",
    ];
    for row in rows {
        let [span, code, infra, root]: [&str; 4] =
            row.split(' ').collect::<Vec<_>>().try_into().unwrap();
        let (file, primary) = match span {
            "relative" => (Some("src/lib.rs"), true),
            "absolute_in_copy" => (Some("/work/src/src/rules.rs"), true),
            "absolute_outside" => (Some("/home/u/.cargo/registry/src/x/lib.rs"), true),
            "angle" => (Some("<anon>"), true),
            "secondary_only" => (Some("src/lib.rs"), false),
            _ => (None, true),
        };
        let code = match code {
            "none" => "null".to_string(),
            code => format!(r#"{{"code":"{code}","explanation":null}}"#),
        };
        let message = if infra == "os_error" {
            "couldn't read `src/data.bin`: No such file or directory (os error 2)"
        } else {
            "mismatched types"
        };
        let spans = file.map_or(String::new(), |file| {
            format!(
                r#"{{"file_name":"{file}","byte_start":0,"line_start":1,"is_primary":{primary}}}"#
            )
        });
        let stdout = format!(
            r#"{{"reason":"compiler-message","message":{{"level":"error","code":{code},"message":"{message}","rendered":"error: {message}","spans":[{spans}]}}}}"#
        );
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(101 << 8),
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
        };
        let root = (root == "given").then(|| Path::new("/work/src"));
        let refused = matches!(span, "relative" | "absolute_in_copy")
            && !row.contains("E0786")
            && infra == "none";
        let built = source_build(&output, root);
        assert_eq!(built == SourceBuild::Refused, refused, "{row}: {built:?}");
        assert!(
            refused || matches!(built, SourceBuild::Failed(_)),
            "{row}: {built:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_error_in_a_file_named_by_another_path_to_the_work_copy_is_a_refusal() {
    use std::os::unix::process::ExitStatusExt;
    // The work copy reached through a symbolic link, and a file in it named by its real
    // path (as `CARGO_MANIFEST_DIR` may give it), and the other way round.
    let base = scratch("refusal-canonical");
    let real = base.join("real");
    fs::create_dir_all(real.join("src")).unwrap();
    fs::write(real.join("src/rules.rs"), "").unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let outside = base.join("registry");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("lib.rs"), "").unwrap();
    let judged = |root: &Path, file: &Path| {
        let stdout = format!(
            r#"{{"reason":"compiler-message","message":{{"level":"error","code":{{"code":"E0308","explanation":null}},"message":"mismatched types","rendered":"error: mismatched types","spans":[{{"file_name":"{}","byte_start":0,"line_start":1,"is_primary":true}}]}}}}"#,
            file.display()
        );
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(101 << 8),
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
        };
        source_build(&output, Some(root))
    };
    let real_file = real.canonicalize().unwrap().join("src/rules.rs");
    assert_eq!(judged(&link, &real_file), SourceBuild::Refused);
    assert_eq!(
        judged(&real, &link.join("src/rules.rs")),
        SourceBuild::Refused
    );
    // A sibling whose name only starts like the root's is not in it.
    let sibling = base.join("realm");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("lib.rs"), "").unwrap();
    assert!(matches!(
        judged(&real, &sibling.join("lib.rs")),
        SourceBuild::Failed(_)
    ));
    assert!(matches!(
        judged(&link, &outside.join("lib.rs")),
        SourceBuild::Failed(_)
    ));
    fs::remove_dir_all(&base).unwrap();
}

#[cfg(unix)]
#[test]
fn a_failure_of_the_machine_is_read_from_what_rustc_said_not_from_the_quoted_source() {
    use std::os::unix::process::ExitStatusExt;
    // An error at `src/lib.rs` with a code, the message, a note, and what rustc rendered
    // (which quotes the line of source it points at).
    let error = |code: &str, message: &str, note: &str, rendered: &str| {
        let note = serde_json::json!({
            "message": note,
            "level": "note",
            "code": null,
            "spans": [],
            "children": [],
            "rendered": null,
        });
        serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error",
                "code": { "code": code, "explanation": null },
                "message": message,
                "rendered": rendered,
                "spans": [{"file_name": "src/lib.rs", "byte_start": 0, "line_start": 1, "is_primary": true}],
                "children": [note],
            }
        })
        .to_string()
    };
    let judged = |stdout: String| {
        source_build(
            &std::process::Output {
                status: std::process::ExitStatus::from_raw(101 << 8),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            },
            Some(Path::new("/work/src")),
        )
    };
    // A type error on a line of source that holds the words: the change was refused.
    let quoted = "error[E0308]: mismatched types\n --> src/lib.rs:1:1\n  |\n1 | let n: u8 = \"(os error \";\n  |             ^^^^^^^^^^^^ expected `u8`, found `&str`\n";
    assert_eq!(
        judged(error("E0308", "mismatched types", "expected `u8`", quoted)),
        SourceBuild::Refused
    );
    // The failure in a note under the error, as rustc gives some I/O errors.
    let built = judged(error(
        "E0583",
        "file not found for module `gen`",
        "couldn't read `src/gen.rs`: Permission denied (os error 13)",
        "error[E0583]: file not found for module `gen`",
    ));
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");
    // In the message itself.
    let built = judged(error(
        "E0308",
        "couldn't read `src/data.bin`: No such file or directory (os error 2)",
        "",
        "error: couldn't read",
    ));
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");
}

#[test]
fn concurrent_runs_share_the_cores() {
    // Alone a binary has them all; four at a time have a quarter each.
    assert_eq!(test_threads(16, 1), 16);
    assert_eq!(test_threads(16, 4), 4);
    assert_eq!(test_threads(18, 4), 4);
    // Never fewer than two: a single thread is the main thread, without a name.
    assert_eq!(test_threads(16, 8), 2);
    assert_eq!(test_threads(16, 9), 2);
    assert_eq!(test_threads(4, 16), 2);
    assert_eq!(test_threads(1, 1), 2);
    assert_eq!(test_threads(8, 0), 8);
}

#[test]
fn cargo_is_told_the_same_everywhere() {
    assert!(CargoConfig::default().flags().is_empty());
    let some = CargoConfig {
        features: vec!["a".to_string(), "dep/b".to_string()],
        no_default_features: true,
        ..CargoConfig::default()
    };
    assert_eq!(
        some.flags(),
        ["--features", "a,dep/b", "--no-default-features"]
    );
    let all = CargoConfig {
        all_features: true,
        locked: true,
        ..CargoConfig::default()
    };
    assert_eq!(all.flags(), ["--all-features", "--locked"]);
}

#[test]
fn source_mutants_are_described_like_the_others() {
    let source = "fn f(a: i32, b: i32, k: Option<i32>) -> bool { \
                      match k { Some(n) if n > 1 => !(a < b) || a + b == 0, _ => -a * b > 1 } }";
    let found = instrument::discover(source, 0).unwrap().sites;
    let described: Vec<String> = found
        .iter()
        .flat_map(|site| {
            instrument::source_mutants(site)
                .into_iter()
                .map(|mutant| report::describe(site, mutation_of(site, &mutant)))
        })
        .collect();
    assert_eq!(
        described,
        [
            "the body of `f` replaced by `true`",
            "the body of `f` replaced by `false`",
            // The arm can be removed, which is its guard being `false`.
            "remove the arm `Some(n) if n > 1 => ..`",
            "the guard `n > 1` replaced by `true`",
            "`n == 1`",
            "`n < 1`",
            "`n >= 1`",
            "`!(a < b) && a + b == 0`",
            "`(a < b)`",
            "`a == b`",
            "`a > b`",
            "`a <= b`",
            "`a + b != 0`",
            "`a - b`",
            "`a * b`",
            "`-a * b == 1`",
            "`-a * b < 1`",
            "`-a * b >= 1`",
            "`-a / b`",
            "`-a + b`",
            "`a`",
        ]
    );
    // Without a catch-all arm the guard can be `false` in its own right.
    let source = "fn f(k: K) -> u8 { match k { K::A(n) if n > 1 => 1, K::A(_) => 2 } }";
    let found = instrument::discover(source, 0).unwrap().sites;
    let guard = found
        .iter()
        .find(|s| matches!(s.kind, SiteKind::Guard { .. }))
        .unwrap();
    let described: Vec<String> = instrument::source_mutants(guard)
        .iter()
        .map(|mutant| report::describe(guard, mutation_of(guard, mutant)))
        .collect();
    assert_eq!(
        described,
        [
            "the guard `n > 1` replaced by `true`",
            "the guard `n > 1` replaced by `false`"
        ]
    );
}

#[test]
fn dependents_are_found_once_through_a_cycle_that_leaves_the_package_out() {
    let package = |name: &str, deps: &[&str]| Package {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        features: BTreeMap::new(),
        dependencies: deps
            .iter()
            .map(|d| Dependency {
                name: d.to_string(),
                path: None,
            })
            .collect(),
        manifest_path: PathBuf::new(),
        targets: vec![],
    };
    // `x` and `y` depend on each other: the search has to end although each of them
    // is reached again from the other.
    let packages = [
        package("z", &[]),
        package("x", &["y", "z"]),
        package("y", &["x"]),
    ];
    assert_eq!(dependents_of("z", &packages), ["x", "y"]);
}

#[test]
fn an_error_is_said_once_and_only_when_it_says_something() {
    let stdout = r#"
{"reason":"compiler-message","message":{"level":"error","spans":[]}}
{"reason":"compiler-message","message":{"level":"error","message":"","rendered":null,"spans":[]}}
{"reason":"compiler-message","message":{"level":"error","rendered":"aborting","spans":[]}}
{"reason":"compiler-message","message":{"level":"error","rendered":"aborting","spans":[]}}
"#;
    assert_eq!(parse_build_output(stdout, &["p"]).diagnostics, ["aborting"]);
}

/// A test binary in `dir` whose tests are the shell script `body`.
#[cfg(unix)]
fn script_binary(dir: &Path, body: &str) -> TestBinary {
    use std::os::unix::fs::PermissionsExt as _;
    let work = dir.join("work");
    let exe = work.join("runner");
    fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    TestBinary {
        name: "runner".into(),
        cwd: work.join("src"),
        marks: marks_dir(&work).unwrap(),
        git_ceiling: work,
        work_lock: None,
        tests: BTreeSet::new(),
        runner: Runner::Exe(exe),
        baseline: Duration::ZERO,
        untraced_baseline: None,
        timeout_diagnostic: std::sync::Once::new(),
        traced: Duration::ZERO,
        timeout: None,
        wrapper_grace: Duration::ZERO,
        wrapper_grace_counter: None,
        report_slow: false,
        disable_proptest_persistence: false,
        baseline_threads: None,
        filtered_timings: Default::default(),
        test_times: Default::default(),
        trace: Trace::default(),
        effects_baseline: std::sync::OnceLock::new(),
    }
}

/// The same binary, run one test to a process.
#[cfg(unix)]
fn isolated(mut bin: TestBinary) -> TestBinary {
    let exe = bin.runner.executable().unwrap().to_path_buf();
    bin.runner = Runner::Isolated {
        exe,
        test: "t".to_string(),
        ignored: false,
        wrapper: None,
    };
    bin
}

/// Whether the process `pid` ends within a generous time. One that was stopped is
/// gone or, until its parent takes notice, only waits to be collected.
#[cfg(unix)]
fn ends(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout);
        if state.trim().is_empty() || state.trim().starts_with('Z') {
            return true;
        }
        if Instant::now() >= deadline {
            // Not left behind by a test that fails.
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether, within a generous time, no process is left that was started with `path`
/// among its arguments.
#[cfg(unix)]
fn nothing_runs(path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let processes = Command::new("ps")
            .args(["-e", "-o", "args="])
            .output()
            .unwrap();
        let processes = String::from_utf8_lossy(&processes.stdout).into_owned();
        if !processes.contains(&*path.to_string_lossy()) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
#[test]
fn a_filter_is_timed_only_for_a_slow_libtest_binary_without_a_given_limit() {
    let dir = scratch("unmeasured-filters");
    let slow = Duration::from_secs(70);
    let fast = ["fast".to_string()];
    let all = ["fast".to_string(), "slow".to_string()];
    let binary = |baseline, timeout| {
        let mut bin = script_binary(&dir, "exit 0");
        bin.tests = all.iter().cloned().collect();
        bin.baseline = baseline;
        bin.timeout = timeout;
        bin
    };
    let timed = |bin: &TestBinary| bin.filtered_timings.lock().unwrap().len();

    // A limit that was given is the limit: nothing is run to find one.
    let given = binary(slow, Some(Duration::from_secs(8)));
    assert_eq!(
        given.filtered_limit(Some(&fast), 1).unwrap().unwrap(),
        Duration::from_secs(8)
    );
    assert_eq!(timed(&given), 0);
    // Tests that are fast as a whole are not timed again in parts.
    let quick = binary(Duration::from_secs(1), None);
    assert_eq!(
        quick.filtered_limit(Some(&fast), 1).unwrap().unwrap(),
        Duration::from_secs(10)
    );
    assert_eq!(timed(&quick), 0);
    // From two seconds on they are.
    let at_the_threshold = binary(SLOW_TRACE, None);
    at_the_threshold.filtered_limit(Some(&fast), 1).unwrap();
    assert_eq!(timed(&at_the_threshold), 1);
    // A runner that is not the libtest binary itself cannot be asked for a part.
    let one_by_one = isolated(binary(slow, None));
    assert_eq!(
        one_by_one.filtered_limit(Some(&fast), 1).unwrap().unwrap(),
        Duration::from_secs(355)
    );
    assert_eq!(timed(&one_by_one), 0);
    // No names and all the names are the whole binary, which has its timing.
    let whole = binary(slow, None);
    for filter in [&[][..], &all[..]] {
        assert_eq!(
            whole.filtered_limit(Some(filter), 1).unwrap().unwrap(),
            Duration::from_secs(355),
            "{filter:?}"
        );
    }
    assert_eq!(timed(&whole), 0);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_command_in_the_copy_cannot_reach_the_repository_around_it() {
    use std::ffi::OsStr;
    let mut command = Command::new("git");
    isolate_copy_command(&mut command, Path::new("/work"));
    let set: Vec<_> = command.get_envs().collect();
    for removed in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        assert!(set.contains(&(OsStr::new(removed), None)), "{removed}");
    }
    assert!(set.contains(&(
        OsStr::new("GIT_CEILING_DIRECTORIES"),
        Some(OsStr::new("/work"))
    )));
}

#[cfg(unix)]
#[test]
fn the_tests_are_given_the_mark_the_mutant_and_the_fence_for_git() {
    let dir = scratch("run-environment");
    let work = dir.join("work");
    let bin = script_binary(
        &dir,
        &format!(
            "[ -f \"$TMT_UNABLE\" ] && [ \"$TMT_MUTANT\" = 7 ] \
                 && [ \"$GIT_CEILING_DIRECTORIES\" = '{}' ]",
            work.display()
        ),
    );
    assert_eq!(
        run_binary(
            &bin,
            None,
            &[("TMT_MUTANT", "7")],
            Duration::from_secs(60),
            RunOutput::Quiet,
            1
        )
        .unwrap(),
        Outcome::Pass
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_failure_line_ends_the_run_before_the_tests_do() {
    let dir = scratch("first-failure");
    // The tests go on for longer than the run is given: only the line can end it as
    // a failure. They and what they started are stopped then.
    let bin = script_binary(
        &dir,
        "sleep 30 &\necho $! > child.pid\necho 'test tests::a ... FAILED'\nwait",
    );
    let outcome = run_binary(
        &bin,
        None,
        &[],
        Duration::from_secs(20),
        RunOutput::FirstFailure,
        1,
    );
    let pid = fs::read_to_string(bin.cwd.join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stopped = ends(pid);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(outcome.unwrap(), Outcome::Fail);
    assert!(stopped, "the failed run left a process behind");
}

#[cfg(unix)]
#[test]
fn failure_lines_are_found_in_output_that_comes_in_pieces() {
    use std::io::Write as _;
    let dir = scratch("failure-output");
    let path = dir.join("output");
    let mut written = fs::File::create(&path).unwrap();
    let mut output = FailureOutput::new(fs::File::open(&path).unwrap());
    let mut next = |text: &str| {
        written.write_all(text.as_bytes()).unwrap();
        output.failed().unwrap()
    };
    assert!(!next(""));
    assert!(!next("running 2 tests\ntest tests::a ... ok\n"));
    // A line counts when its end has come.
    assert!(!next("test tests::b ... FA"));
    assert!(next("ILED\n"));
    // A line longer than is kept is not judged by its end, and the one after it is
    // a line of its own.
    let long = format!("test {} ... FAILED\n", "x".repeat(8 * 1024));
    assert!(!next(&long));
    assert!(!next("test tests::c ... ok\n"));
    assert!(next("test tests::d ... FAILED\n"));
    // Every line of a piece is looked at, not only its last.
    assert!(next(
        "noise\ntest tests::e ... FAILED\ntest tests::f ... ok\n"
    ));

    // The longest line that is kept, and one byte more in two pieces.
    let longest = format!("test {} ... FAILED\n", "x".repeat(8 * 1024 - 17));
    assert_eq!(longest.len(), 8 * 1024);
    for (pieces, found) in [(vec![&longest[..]], true), (vec!["t", &longest[1..]], true)] {
        let path = dir.join("longest");
        let mut written = fs::File::create(&path).unwrap();
        let mut output = FailureOutput::new(fs::File::open(&path).unwrap());
        let mut last = false;
        for piece in pieces {
            written.write_all(piece.as_bytes()).unwrap();
            last = output.failed().unwrap();
        }
        assert_eq!(last, found);
    }
    let over = format!("test {} ... FAILED\n", "x".repeat(8 * 1024 - 16));
    assert_eq!(over.len(), 8 * 1024 + 1);
    let path = dir.join("over");
    let mut written = fs::File::create(&path).unwrap();
    let mut output = FailureOutput::new(fs::File::open(&path).unwrap());
    written.write_all(b"t").unwrap();
    assert!(!output.failed().unwrap());
    written.write_all(&over.as_bytes()[1..]).unwrap();
    assert!(!output.failed().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn output_nobody_reads_is_discarded() {
    let dir = scratch("discarded-output");
    let nowhere = "[ /dev/stdout -ef /dev/null ] && [ /dev/stderr -ef /dev/null ]";
    let run = |bin: &TestBinary, output| {
        run_binary(bin, None, &[], Duration::from_secs(60), output, 1).unwrap()
    };
    // A quiet run is not watched at all.
    let quiet = script_binary(&dir, nowhere);
    assert_eq!(run(&quiet, RunOutput::Quiet), Outcome::Pass);
    // A test in a process of its own is judged by how the process ends, also when
    // the first failure is asked for.
    // It is told which test it is, as libtest and the runtime want to hear it.
    let one_by_one = isolated(script_binary(
        &dir,
        &format!("{nowhere} && [ \"$*\" = '--exact --test-threads=1 t' ] && [ \"$TMT_TEST\" = t ]"),
    ));
    assert_eq!(run(&one_by_one, RunOutput::FirstFailure), Outcome::Pass);
    // Only the standard output of a watched run is kept.
    let watched = script_binary(
        &dir,
        "[ ! /dev/stdout -ef /dev/null ] && [ /dev/stderr -ef /dev/null ]",
    );
    assert_eq!(run(&watched, RunOutput::FirstFailure), Outcome::Pass);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn what_a_finished_run_left_running_is_stopped() {
    let left_running = "sleep 30 &\necho $! > child.pid";
    let check = |name: &str, one_by_one: bool, output| {
        let dir = scratch(name);
        let mut bin = script_binary(&dir, left_running);
        if one_by_one {
            bin = isolated(bin);
        }
        let outcome = run_binary(&bin, None, &[], Duration::from_secs(60), output, 1);
        let pid = fs::read_to_string(bin.cwd.join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let stopped = ends(pid);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(outcome.unwrap(), Outcome::Pass, "{name}");
        assert!(stopped, "{name}: the run left a process behind");
    };
    check("left-running-watched", false, RunOutput::FirstFailure);
    check("left-running-isolated", true, RunOutput::Quiet);
}

#[cfg(unix)]
#[test]
fn tests_that_do_not_end_in_time_are_stopped_as_a_timeout() {
    let dir = scratch("run-timeout");
    let bin = script_binary(&dir, "sleep 20");
    let outcome = run_binary(
        &bin,
        None,
        &[],
        Duration::from_millis(100),
        RunOutput::Quiet,
        1,
    );
    // The shell that ran the script is known by the path of the script.
    let stopped = nothing_runs(bin.runner.executable().unwrap());
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(outcome.unwrap(), Outcome::Timeout);
    assert!(stopped, "the tests went on after the timeout");
}

#[cfg(unix)]
#[test]
fn stopping_nextest_asks_first_and_takes_the_answer() {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;

    // Ends by itself after a minute, should a test leave it behind.
    let mut child = Command::new("sh")
        .args(["-c", "trap 'exit 7' TERM; printf X; sleep 60; exit 3"])
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();

    let grace = Duration::from_secs(30);
    let started = Instant::now();
    stop_nextest(&mut child, grace);
    let status = child.try_wait().unwrap().expect("runner was reaped");
    // It ended the way it chose to when asked, and at once: nothing waited for the
    // grace to run out before asking.
    assert_eq!(status.code(), Some(7));
    assert!(started.elapsed() < grace);
}

#[cfg(unix)]
#[test]
fn stopping_nextest_stops_the_groups_its_tests_run_in() {
    use std::io::BufRead as _;
    use std::os::unix::process::CommandExt as _;

    // Stands for nextest with one test: the test runs in a group of its own, and
    // neither of the two ends when asked to. Both end by themselves after a minute.
    let dir = scratch("nextest-groups");
    let source = dir.join("runner.rs");
    let exe = dir.join("runner");
    fs::write(
        &source,
        r#"
use std::os::unix::process::CommandExt;
extern "C" {
    fn signal(signal: i32, handler: usize) -> usize;
}
fn main() {
    // Ignored (SIG_IGN), which what is started from here inherits.
    unsafe { signal(15, 1) };
    let test = std::process::Command::new("sleep").arg("60").process_group(0).spawn().unwrap();
    println!("{}", test.id());
    std::thread::sleep(std::time::Duration::from_secs(60));
}
"#,
    )
    .unwrap();
    let output = Command::new("rustc")
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut child = Command::new(&exe)
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let test: u32 = line.trim().parse().unwrap();

    stop_nextest(&mut child, Duration::from_millis(10));
    let reaped = child.try_wait().unwrap();
    let stopped = ends(test);
    fs::remove_dir_all(dir).unwrap();
    assert!(reaped.is_some(), "runner was not reaped");
    assert!(stopped, "the group of the test was left running");
}

#[cfg(unix)]
fn process(pid: u32, parent: u32, group: u32, started: &str) -> TestProcess {
    TestProcess {
        pid,
        parent,
        group,
        started: started.to_string(),
    }
}

#[cfg(unix)]
#[test]
fn the_processes_of_a_runner_are_its_descendants_in_groups_they_lead() {
    let table = || {
        vec![
            // Listed before its parent: one pass over the table does not find it.
            process(30, 20, 30, "t"),
            process(20, 10, 10, "t"),
            process(10, 1, 10, "t"),
            // A child that joined a group of somebody else.
            process(40, 10, 77, "t"),
            process(77, 1, 77, "t"),
            // Somebody else's process that joined the group of the runner.
            process(50, 1, 10, "t"),
            process(60, 1, 60, "t"),
        ]
    };
    assert_eq!(
        owned_among(table(), 10),
        [
            process(30, 20, 30, "t"),
            process(20, 10, 10, "t"),
            process(10, 1, 10, "t")
        ]
    );
    // A runner that is gone has nothing.
    assert!(owned_among(table(), 11).is_empty());
}

#[cfg(unix)]
#[test]
fn a_group_survives_only_through_the_very_process_seen_in_it() {
    let owned = [process(10, 1, 10, "a"), process(30, 10, 30, "b")];
    let surviving = |current: &[TestProcess]| surviving_groups(&owned, current);
    assert_eq!(
        surviving(&[
            process(10, 1, 10, "a"),
            process(30, 1, 30, "b"),
            process(60, 1, 60, "a")
        ]),
        BTreeSet::from([10, 30])
    );
    // The number of a process that ended, given to a later one.
    assert_eq!(surviving(&[process(10, 1, 10, "later")]), BTreeSet::new());
    // A process that left for a group which was never the runner's.
    assert_eq!(surviving(&[process(30, 1, 99, "b")]), BTreeSet::new());
    // Another process of the same second in the group, which nobody saw there.
    assert_eq!(surviving(&[process(31, 1, 30, "b")]), BTreeSet::new());
}

#[test]
fn a_working_directory_that_cannot_be_inspected_is_not_created_over() {
    let dir = scratch("marks-below-a-file");
    let file = dir.join("file");
    fs::write(&file, "").unwrap();
    let error = work_directory(&file, "marks").unwrap_err();
    assert!(error.to_string().starts_with("inspecting "), "{error:#}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_error_is_blamed_on_the_file_it_names() {
    let copy = Path::new("/work");
    let make = |name: &str, source: &str, first_id| {
        let sites = instrument::discover(source, first_id).unwrap().sites;
        let rendered = instrument::render(source, &sites, &|_| true);
        SourceFile {
            display: name.to_string(),
            path: copy.join(name),
            owners: BTreeSet::new(),
            compiled_by: BTreeSet::new(),
            lines: scope::LineIndex::new(source),
            original: source.to_string(),
            places: vec![],
            sites,
            rebuild_sites: vec![],
            rendered: Some(rendered),
        }
    };
    let files = [
        make("first.rs", "pub fn f(n: u32) -> bool { n >= 4 }", 0),
        make("second.rs", "pub fn g(a: u8, b: u8) -> bool { a < b }", 100),
    ];
    let rendered = files[1].rendered.as_ref().unwrap();
    let probe = rendered.text.find("__tmt_rt::").unwrap();
    let blamed = rendered.inserted_by(probe).unwrap();
    assert!(blamed >= 100, "{blamed}");
    let error = CompileError {
        code: None,
        message: String::new(),
        primary: vec![ErrorSpan {
            file: "second.rs".to_string(),
            byte_start: probe,
            line: 1,
        }],
        secondary: vec![],
        notes: vec![],
        rendered: String::new(),
    };
    assert_eq!(blame_error(&error, &files, copy, &HashSet::new()), [blamed]);
}

#[test]
fn non_probe_errors_are_detected_and_never_blamed() {
    let copy = Path::new("/copy");
    let source = "pub fn f(n: u32) -> bool { n >= 4 }\nconst S: &str = include_str!(\"../../missing.json\");\n";
    let mut found = instrument::discover(source, 0).unwrap();
    let rendered = instrument::render(source, &found.sites, &|_| true);
    let files = [SourceFile {
        display: "src/lib.rs".into(),
        path: copy.join("src/lib.rs"),
        owners: BTreeSet::new(),
        compiled_by: BTreeSet::new(),
        original: source.into(),
        lines: scope::LineIndex::new(source),
        sites: std::mem::take(&mut found.sites),
        rebuild_sites: vec![],
        places: vec![],
        rendered: Some(rendered),
    }];
    let span = ErrorSpan {
        file: "src/lib.rs".into(),
        byte_start: 0,
        line: 2,
    };
    let cases = [
        (
            None,
            "couldn't read `src/../../missing.json`: No such file or directory",
            "error: couldn't read `src/../../missing.json`: No such file or directory",
        ),
        (
            None,
            "environment variable `MISSING_VAR` not defined at compile time",
            "error: environment variable `MISSING_VAR` not defined at compile time",
        ),
        (
            Some("E0583"),
            "file not found for module `ghost`",
            "error[E0583]: file not found for module `ghost`",
        ),
    ];
    for (code, message, rendered) in cases {
        let error = CompileError {
            code: code.map(str::to_string),
            message: message.to_string(),
            primary: vec![span.clone()],
            secondary: vec![],
            notes: vec![],
            rendered: rendered.to_string(),
        };
        assert!(is_non_probe_error(&error, &files, copy), "{message}");
        assert!(blame_error(&error, &files, copy, &HashSet::new()).is_empty());
    }

    // An env! error originating inside probe-inserted text (e.g., --error 'env!("TMT_UNSET")')
    // must still be treated as a probe error and blamed so repair can disable it.
    let probe_offset = files[0]
        .rendered
        .as_ref()
        .unwrap()
        .text
        .find("__tmt_rt::")
        .unwrap();
    let probe_env_error = CompileError {
        code: None,
        message: "environment variable `TMT_UNSET` not defined at compile time".into(),
        primary: vec![ErrorSpan {
            file: "src/lib.rs".into(),
            byte_start: probe_offset,
            line: 1,
        }],
        secondary: vec![],
        notes: vec![],
        rendered: "error: environment variable `TMT_UNSET` not defined at compile time".into(),
    };
    assert!(!is_non_probe_error(&probe_env_error, &files, copy));
    assert!(!blame_error(&probe_env_error, &files, copy, &HashSet::new()).is_empty());
}

#[test]
fn stage_external_parses_and_validates_parent_relative_specs() {
    let shorthand: StageExternal = "../../proto".parse().unwrap();
    assert_eq!(shorthand.from, PathBuf::from("../../proto"));
    assert_eq!(shorthand.rel, PathBuf::from("../../proto"));

    let explicit: StageExternal = "/abs/shared/proto=../../proto".parse().unwrap();
    assert_eq!(explicit.from, PathBuf::from("/abs/shared/proto"));
    assert_eq!(explicit.rel, PathBuf::from("../../proto"));

    for bad in [
        "",
        "proto",
        "./proto",
        "../..",
        "/abs/dest",
        "src=/abs/dest",
        "=../../proto",
        "../../proto\n",
    ] {
        assert!(
            bad.parse::<StageExternal>().is_err(),
            "should reject {bad:?}"
        );
    }
}

#[test]
fn test_selection_matches_pict_table() {
    let target = |name: &str, kind: &str| Target {
        name: name.to_string(),
        kind: vec![kind.to_string()],
        src_path: PathBuf::from("src/lib.rs"),
        edition: "2021".to_string(),
        test: true,
        doctest: false,
        required_features: vec![],
    };
    let pkg = Package {
        name: "my-api".to_string(),
        version: "0.1.0".to_string(),
        dependencies: vec![],
        features: BTreeMap::new(),
        manifest_path: PathBuf::from("workspace/Cargo.toml"),
        targets: vec![
            target("my_api", "lib"),
            target("my-api", "bin"),
            target("smoke", "test"),
        ],
    };
    let tests = [
        ("presentation::pagination::page_one", false),
        ("presentation::pagination::page_two", false),
        ("domain::auth::ignored_case", true),
    ];
    for row in include_str!("../../tests/data/test-selection-filter.pict.tsv")
        .lines()
        .skip(1)
    {
        let cols: Vec<_> = row.split('\t').collect();
        let &[selector, filter, include, exclude, ignored] = cols.as_slice() else {
            panic!("invalid PICT row: {row}");
        };
        let mut sel = TestSelection::default();
        match selector {
            "none" => {}
            "lib" => sel.lib = true,
            "bins" => sel.bins = true,
            "integration_test" => sel.integration_tests.push("smoke".into()),
            "test_target_lib" => sel.targets.push("my_api".into()),
            "test_target_bin" => sel.targets.push("my-api".into()),
            _ => panic!("unknown selector: {selector}"),
        }
        match filter {
            "none" => {}
            "matching_prefix" => sel.filter.push("presentation::pagination".into()),
            "matching_multi" => {
                sel.filter.push("page_one".into());
                sel.filter.push("ignored_case".into());
            }
            "unmatched" => sel.filter.push("nonexistent::mod".into()),
            _ => panic!("unknown filter: {filter}"),
        }
        match include {
            "none" => {}
            "matching" => sel
                .include
                .push("presentation::pagination::page_one".into()),
            "unmatched" => sel.include.push("presentation::pagination".into()),
            _ => panic!("unknown include: {include}"),
        }
        match exclude {
            "none" => {}
            "matching" => sel
                .exclude
                .push("presentation::pagination::page_one".into()),
            _ => panic!("unknown exclude: {exclude}"),
        }
        sel.include_ignored = ignored == "true";

        assert!(validate_target_selection(&[&pkg], &sel).is_ok(), "{row}");
        let build_flags = test_build_flags(
            &[&pkg],
            &sel,
            Path::new("workspace"),
            &CargoConfig::default(),
            false,
        );
        match selector {
            "none" => assert_eq!(build_flags, None, "{row}"),
            "lib" | "test_target_lib" => {
                assert_eq!(build_flags, Some(vec!["--lib".into()]), "{row}")
            }
            "bins" | "test_target_bin" => {
                assert_eq!(build_flags, Some(vec!["--bin=my-api".into()]), "{row}")
            }
            "integration_test" => {
                assert_eq!(build_flags, Some(vec!["--test=smoke".into()]), "{row}")
            }
            _ => unreachable!(),
        }

        let matched: Vec<&str> = tests
            .iter()
            .filter(|(name, is_ign)| sel.matches_test(name, *is_ign))
            .map(|(name, _)| *name)
            .collect();
        if exclude == "matching" {
            assert!(
                !matched.contains(&"presentation::pagination::page_one"),
                "{row}"
            );
        }
        if !sel.include_ignored {
            assert!(!matched.contains(&"domain::auth::ignored_case"), "{row}");
        }
        if filter == "unmatched" && include != "matching" {
            assert!(matched.is_empty(), "{row}");
        }
        if selector == "test_target_bin" {
            let hint =
                no_tests_matched_hint(&[&pkg], &sel, &[("my-api".into(), "my-api".into())], &[]);
            assert!(hint.contains("--lib") && hint.contains("my_api"), "{hint}");
        }
        if include == "unmatched" && filter == "none" {
            let discovered: Vec<String> = tests.iter().map(|(n, _)| (*n).to_string()).collect();
            let hint = no_tests_matched_hint(&[&pkg], &sel, &[], &discovered);
            assert!(hint.contains("--test-filter"), "{hint}");
        }
    }
}

#[test]
fn validate_target_selection_rejects_missing_targets_before_build() {
    let pkg = Package {
        name: "my-api".to_string(),
        version: "0.1.0".to_string(),
        dependencies: vec![],
        features: BTreeMap::new(),
        manifest_path: PathBuf::from("workspace/Cargo.toml"),
        targets: vec![Target {
            name: "my_api".to_string(),
            kind: vec!["lib".to_string()],
            src_path: PathBuf::from("src/lib.rs"),
            edition: "2021".to_string(),
            test: true,
            doctest: false,
            required_features: vec![],
        }],
    };
    let bins_err = validate_target_selection(
        &[&pkg],
        &TestSelection {
            bins: true,
            ..TestSelection::default()
        },
    )
    .unwrap_err();
    assert!(bins_err.to_string().contains("--bins"), "{bins_err}");

    let int_err = validate_target_selection(
        &[&pkg],
        &TestSelection {
            integration_tests: vec!["missing".into()],
            ..TestSelection::default()
        },
    )
    .unwrap_err();
    assert!(int_err.to_string().contains("--test missing"), "{int_err}");

    let hyphen_err = validate_target_selection(
        &[&pkg],
        &TestSelection {
            targets: vec!["my-api".into()],
            ..TestSelection::default()
        },
    )
    .unwrap_err();
    assert!(hyphen_err.to_string().contains("--lib"), "{hyphen_err}");
}

#[test]
fn build_progress_tracks_compiled_and_cached_artifacts() {
    let mut state = BuildProgressState::default();
    assert_eq!(state.format_line(), "building: compiling...");
    state.observe_line(
        r#"{"reason":"compiler-artifact","target":{"name":"serde","kind":["lib"]},"fresh":true}"#,
    );
    assert_eq!(state.format_line(), "building: 1 cached (latest: serde)");
    state.observe_line(
        r#"{"reason":"compiler-artifact","target":{"name":"aws-sdk-s3","kind":["lib"]},"fresh":false}"#,
    );
    assert_eq!(
        state.format_line(),
        "building: 1 compiled (1 cached, latest: aws-sdk-s3)"
    );

    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"printf '%s\n' '{"reason":"compiler-artifact","target":{"name":"clap","kind":["lib"]},"fresh":true}'; sleep 0.6"#,
        ]);
        let mut lines = Vec::new();
        let output = run_cargo_with_progress_interval(
            &mut cmd,
            true,
            std::time::Duration::from_millis(30),
            None,
            |line| lines.push(line.to_string()),
        )
        .unwrap();
        assert!(output.status.success());
        assert!(
            lines.len() >= 2,
            "expected repeated progress ticks: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("s elapsed)")),
            "expected elapsed suffix on repeated line: {lines:?}"
        );
    }
}

#[test]
fn repair_cache_matches_pict_table() {
    let dir = scratch("repair-cache-pict");
    for (idx, row) in include_str!("../../tests/data/repair-cache.pict.tsv")
        .lines()
        .skip(1)
        .enumerate()
    {
        let cols: Vec<_> = row.split('\t').collect();
        let &[stage_ext, err_kind, cache_state, src_changed] = cols.as_slice() else {
            panic!("invalid PICT row: {row}");
        };
        let work = dir.join(format!("row-{idx}"));
        fs::create_dir_all(&work).unwrap();

        match stage_ext {
            "none" => {}
            "shorthand_parent" => {
                let parsed: StageExternal = "../../proto".parse().unwrap();
                assert_eq!(parsed.rel, PathBuf::from("../../proto"));
            }
            "explicit_mapping" => {
                let parsed: StageExternal = "/abs/proto=../../proto".parse().unwrap();
                assert_eq!(parsed.from, PathBuf::from("/abs/proto"));
            }
            _ => panic!("unknown stage_ext: {stage_ext}"),
        }

        let err = match err_kind {
            "none" => None,
            "probe_error" => Some(CompileError {
                code: Some("E0308".into()),
                message: "mismatched types".into(),
                primary: vec![],
                secondary: vec![],
                notes: vec![],
                rendered: "error[E0308]: mismatched types".into(),
            }),
            "include_str_missing" => Some(CompileError {
                code: None,
                message: "couldn't read `../../missing`: No such file or directory".into(),
                primary: vec![],
                secondary: vec![],
                notes: vec![],
                rendered: "error: couldn't read `../../missing`: No such file or directory".into(),
            }),
            "env_missing" => Some(CompileError {
                code: None,
                message: "environment variable `FOO` not defined at compile time".into(),
                primary: vec![],
                secondary: vec![],
                notes: vec![],
                rendered: "error: environment variable `FOO` not defined at compile time".into(),
            }),
            "mod_missing" => Some(CompileError {
                code: Some("E0583".into()),
                message: "file not found for module `bar`".into(),
                primary: vec![],
                secondary: vec![],
                notes: vec![],
                rendered: "error[E0583]: file not found for module `bar`".into(),
            }),
            _ => panic!("unknown err_kind: {err_kind}"),
        };
        if let Some(err) = &err {
            let expected_non_probe = err_kind != "probe_error";
            assert_eq!(
                is_non_probe_error(err, &[], Path::new("/copy")),
                expected_non_probe,
                "{row}"
            );
        }

        let fp_old = "fp-old";
        let fp_cur = if src_changed == "true" {
            "fp-new"
        } else {
            fp_old
        };
        let site1 = repair_cache::CachedSite {
            file: "src/lib.rs".into(),
            site_index: 0,
            start: 10,
            end: 20,
            text: "a < b".into(),
            kind: "Cmp".into(),
            reason: "E0308".into(),
            exact: false,
        };
        match cache_state {
            "miss" => {}
            "hit_exact" | "hit_stale_partial" => {
                repair_cache::save(&work, fp_old, std::slice::from_ref(&site1)).unwrap();
            }
            "corrupt" => {
                fs::write(work.join(".tmt-repair-cache.json"), "{not-valid-json").unwrap();
            }
            _ => panic!("unknown cache_state: {cache_state}"),
        }

        let loaded = repair_cache::load(&work, fp_cur);
        if (cache_state == "hit_exact" || cache_state == "hit_stale_partial")
            && src_changed == "false"
        {
            assert_eq!(loaded, vec![site1], "{row}");
        } else {
            assert!(loaded.is_empty(), "{row}");
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn repair_cache_save_does_not_overwrite_hardlinked_outside_file() {
    let dir = scratch("repair-cache-hardlink");
    let work = dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let victim = dir.join("victim.txt");
    fs::write(&victim, "original-secret").unwrap();
    fs::hard_link(&victim, work.join(".tmt-repair-cache.json")).unwrap();
    fs::hard_link(&victim, work.join(".tmt-repair-cache.json.new")).unwrap();

    repair_cache::save(&work, "fp", &[]).unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "original-secret");
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn stage_external_rejects_symlink_escaping_staged_root() {
    let dir = scratch("stage-external-escape");
    let ext = dir.join("ext");
    let work = dir.join("work");
    fs::create_dir_all(&ext).unwrap();
    fs::create_dir_all(work.join("src")).unwrap();
    let secret = dir.join("secret.txt");
    fs::write(&secret, "top-secret").unwrap();
    std::os::unix::fs::symlink(&secret, ext.join("leak.txt")).unwrap();

    let state = WorkCopy::open(&work, &work.join("src"));
    let err = copy_external_entry(
        &ext,
        &work.join("src/ext"),
        None,
        &work,
        &|_| false,
        &state,
        &mut BTreeSet::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("escapes its staged root"), "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stage_external_case_insensitive_collision_is_detected() {
    assert!(paths_overlap_case_insensitive(
        Path::new("_parent_0"),
        Path::new("_PARENT_0")
    ));
    assert!(paths_overlap_case_insensitive(
        Path::new("apps/api"),
        Path::new("APPS")
    ));
    assert!(!paths_overlap_case_insensitive(
        Path::new("apps/api"),
        Path::new("proto")
    ));
}

#[test]
fn build_progress_handles_non_utf8_stdout_identically_to_quiet() {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf '{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"demo\",\"kind\":[\"lib\"]}}\\n\\377\\376\\n'"]);
        let mut lines = Vec::new();
        let out = run_cargo_with_progress_interval(
            &mut cmd,
            true,
            Duration::from_secs(60),
            None,
            |line| lines.push(line.to_string()),
        )
        .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.windows(2).any(|w| w == [0xff, 0xfe]));
    }
}

#[test]
fn modules_are_followed_to_files_that_exist_in_the_copy() {
    let scratch = scratch("module-files");
    let copy = scratch.join("work/src");
    let library = copy.join("lib.rs");
    let directory_module = copy.join("nested/mod.rs");
    let outside = scratch.join("work/outside.rs");
    let sources = BTreeMap::from([
        (
            library.clone(),
            r#"mod nested; #[path = "../outside.rs"] mod outside;"#,
        ),
        (directory_module.clone(), "fn nested() {}"),
        (outside.clone(), "fn outside() {}"),
    ]);
    for path in sources.keys() {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::File::create(path).unwrap();
    }
    let graph = source_graph([(library.clone(), true)], &copy, |path| {
        Ok(sources.get(path).map(|source| (*source).to_string()))
    })
    .unwrap();
    fs::remove_dir_all(scratch).unwrap();
    // `nested.rs` comes first among the places of `mod nested;` and is not there;
    // `outside.rs` is there, but is not a file of the copy.
    assert_eq!(
        graph.keys().collect::<Vec<_>>(),
        [&library, &directory_module]
    );
}

#[test]
fn an_empty_directory_the_run_asked_for_is_not_pruned() {
    let dir = scratch("prune-kept-directory");
    let copy = dir.join("work/src");
    fs::create_dir(copy.join("fixture")).unwrap();
    fs::create_dir(copy.join("stale")).unwrap();
    let state = WorkCopy::open(&dir.join("work"), &copy);
    // As the copy of a fixture directory without files leaves it.
    state.kept.borrow_mut().insert(copy.join("fixture"));
    prune(&copy, &state).unwrap();
    assert!(copy.join("fixture").is_dir());
    assert!(!copy.join("stale").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pool_with_one_worker_runs_nothing_after_the_first_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = AtomicUsize::new(0);
    let failed = run_pool(3, 1, |index| {
        calls.fetch_add(1, Ordering::SeqCst);
        if index == 0 {
            Err(anyhow!("job {index} broke"))
        } else {
            Ok(index)
        }
    });
    assert_eq!(failed.unwrap_err().to_string(), "job 0 broke");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_checkpoint_gets_every_verdict_once_it_is_final() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = scratch("checkpointed-verdicts");
    let keys = || vec!["first".to_string(), "second".to_string()];
    for serial in [false, true] {
        let checkpoint = Checkpoint::open(&dir.join(format!("checkpoint-{serial}"))).unwrap();
        let runs = AtomicUsize::new(0);
        // The first mutant runs out of time next to the other and passes alone.
        let run = |index: usize, attempt: Attempt| {
            runs.fetch_add(1, Ordering::SeqCst);
            let timed_out = index == 0 && attempt.sharing > 1;
            Ok(JobResult {
                external_kill: false,
                first_pass_timeout: false,
                unconfirmed_timeout: false,
                survived: (!timed_out).then(|| vec![index.to_string()]),
                timed_out,
                unable: false,
                spent: false,
            })
        };
        checkpoint.start("campaign", serde_json::json!({})).unwrap();
        let phase = checkpoint.begin("mutants", "context", keys()).unwrap();
        // Finishing the phase fails when a verdict was not recorded, and recording
        // fails when one was recorded twice.
        let results = evaluate_jobs(2, 2, serial, false, "test", Some(&phase), &run).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), if serial { 3 } else { 2 });
        assert_eq!(results[0].unconfirmed_timeout, !serial);
        assert_eq!(results[0].survived.is_some(), serial);
        // The phase was finished, or the campaign could not be.
        checkpoint.finish().unwrap();

        // The campaign started again has nothing left to run.
        checkpoint.start("campaign", serde_json::json!({})).unwrap();
        let phase = checkpoint.begin("mutants", "context", keys()).unwrap();
        let again = evaluate_jobs(2, 2, serial, false, "test", Some(&phase), &run).unwrap();
        assert_eq!(again, results);
        assert_eq!(runs.load(Ordering::SeqCst), if serial { 3 } else { 2 });
        checkpoint.finish().unwrap();
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn copy_entry_pict_table() {
    use std::os::unix::fs::symlink;

    let dir = scratch("copy-entry-pict");
    let workspace = dir.join("ws");
    let outside = dir.join("outside");
    let copy = dir.join("copy");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&copy).unwrap();
    let ws_canon = workspace.canonicalize().unwrap();

    let rows = [
        ("symlink", "file", "outside", "no", true),
        ("symlink", "file", "inside", "yes", false),
        ("symlink", "dir", "outside", "no", false),
        ("symlink", "dir", "inside", "no", true),
        ("symlink", "special", "inside", "no", false),
        ("special", "none", "inside", "no", false),
        ("file", "none", "inside", "no", true),
        ("symlink", "file", "inside", "no", true),
        ("symlink", "dir", "outside", "yes", false),
        ("dir", "none", "inside", "yes", true),
        ("symlink", "special", "outside", "no", false),
        ("symlink", "dir", "inside", "yes", false),
        ("symlink", "dangling", "inside", "no", false),
        ("dir", "none", "inside", "no", true),
        ("file", "none", "inside", "yes", true),
        ("symlink", "file", "outside", "yes", false),
    ];

    for (index, (entry_kind, target_kind, location, skipped, should_copy)) in
        rows.into_iter().enumerate()
    {
        let case_ws = workspace.join(format!("case-{index}"));
        let case_out = outside.join(format!("case-{index}"));
        let case_dst = copy.join(format!("case-{index}"));
        fs::create_dir_all(&case_ws).unwrap();
        fs::create_dir_all(&case_out).unwrap();
        let src = case_ws.join("entry");
        let mut skip_target = None;

        match entry_kind {
            "file" => fs::write(&src, "plain").unwrap(),
            "dir" => {
                fs::create_dir_all(&src).unwrap();
                fs::write(src.join("inner.txt"), "inner").unwrap();
            }
            "special" => {
                let status = Command::new("mkfifo").arg(&src).status().unwrap();
                assert!(status.success());
            }
            "symlink" => {
                let base = if location == "outside" {
                    &case_out
                } else {
                    &case_ws
                };
                let target = base.join("target");
                match target_kind {
                    "file" => fs::write(&target, "linked").unwrap(),
                    "dir" => {
                        fs::create_dir_all(&target).unwrap();
                        fs::write(target.join("inner.txt"), "inner").unwrap();
                    }
                    "special" => {
                        let status = Command::new("mkfifo").arg(&target).status().unwrap();
                        assert!(status.success());
                    }
                    "dangling" => {}
                    other => panic!("unexpected target_kind {other}"),
                }
                if skipped == "yes" && target_kind != "dangling" {
                    skip_target = Some(target.canonicalize().unwrap());
                }
                symlink(&target, &src).unwrap();
            }
            other => panic!("unexpected entry_kind {other}"),
        }

        fs::create_dir_all(&case_dst).unwrap();
        let state = WorkCopy::open(&case_dst, &case_dst);
        let dst = case_dst.join("entry");
        let skip = |path: &Path| skip_target.as_ref().is_some_and(|blocked| blocked == path);
        copy_entry(&src, &dst, &ws_canon, &skip, &state).unwrap();
        assert_eq!(
            dst.exists(),
            should_copy,
            "row {index}: {entry_kind}/{target_kind}/{location}/{skipped}"
        );
    }
    // A symlink pointing to a file nested under a skipped ancestor directory is also skipped.
    let nested_ws = workspace.join("skipped-ancestor");
    let blocked_dir = nested_ws.join("blocked");
    fs::create_dir_all(&blocked_dir).unwrap();
    let nested_file = blocked_dir.join("secret.txt");
    fs::write(&nested_file, "blocked").unwrap();
    let link = nested_ws.join("link.txt");
    symlink(&nested_file, &link).unwrap();
    let blocked_canon = blocked_dir.canonicalize().unwrap();
    let nested_dst = copy.join("skipped-ancestor");
    fs::create_dir_all(&nested_dst).unwrap();
    let state = WorkCopy::open(&nested_dst, &nested_dst);
    copy_entry(
        &link,
        &nested_dst.join("link.txt"),
        &ws_canon,
        &|path| path == blocked_canon,
        &state,
    )
    .unwrap();
    assert!(!nested_dst.join("link.txt").exists());
    // A workspace whose own outer ancestor has a skipped name (e.g. `node_modules`)
    // still copies symlinks pointing to files inside the workspace.
    let outer_ws = dir.join("node_modules/pkg");
    fs::create_dir_all(&outer_ws).unwrap();
    let real = outer_ws.join("real.txt");
    fs::write(&real, "ok").unwrap();
    let inner_link = outer_ws.join("alias.txt");
    symlink(&real, &inner_link).unwrap();
    let outer_ws_canon = outer_ws.canonicalize().unwrap();
    let outer_dst = copy.join("outer-ancestor");
    fs::create_dir_all(&outer_dst).unwrap();
    let state = WorkCopy::open(&outer_dst, &outer_dst);
    let skip_node_modules =
        |path: &Path| path.file_name().is_some_and(|name| name == "node_modules");
    copy_entry(
        &inner_link,
        &outer_dst.join("alias.txt"),
        &outer_ws_canon,
        &skip_node_modules,
        &state,
    )
    .unwrap();
    assert!(outer_dst.join("alias.txt").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn audit_verdict_pict_table() {
    let rows = [
        ("pass", "unable", "source_twin"),
        ("fail", "unable", "source_twin"),
        ("unconfirmed_timeout", "pass", "source_twin"),
        ("pass", "fail", "source_twin"),
        ("pass", "unable", "all_tests"),
        ("pass", "fail", "all_tests"),
        ("pass", "pass", "all_tests"),
        ("fail", "pass", "source_twin"),
        ("fail", "fail", "source_twin"),
        ("fail", "timeout", "all_tests"),
        ("unconfirmed_timeout", "timeout", "source_twin"),
        ("pass", "pass", "source_twin"),
        ("unable", "unable", "all_tests"),
        ("unable", "timeout", "all_tests"),
        ("fail", "timeout", "source_twin"),
        ("unable", "fail", "all_tests"),
        ("unable", "fail", "source_twin"),
        ("unconfirmed_timeout", "unable", "all_tests"),
        ("pass", "timeout", "source_twin"),
        ("unable", "pass", "source_twin"),
        ("unable", "unviable", "source_twin"),
        ("unable", "unable", "source_twin"),
        ("pass", "timeout", "all_tests"),
        ("fail", "fail", "all_tests"),
        ("fail", "pass", "all_tests"),
        ("unconfirmed_timeout", "fail", "all_tests"),
        ("unconfirmed_timeout", "unviable", "source_twin"),
        ("unconfirmed_timeout", "pass", "all_tests"),
        ("pass", "unviable", "source_twin"),
        ("unconfirmed_timeout", "timeout", "all_tests"),
        ("unconfirmed_timeout", "fail", "source_twin"),
        ("fail", "unable", "all_tests"),
        ("unable", "timeout", "source_twin"),
        ("fail", "unviable", "source_twin"),
        ("unconfirmed_timeout", "unable", "source_twin"),
        ("unable", "pass", "all_tests"),
    ];
    let job_of = |state: &str| JobResult {
        external_kill: false,
        first_pass_timeout: false,
        unconfirmed_timeout: state == "unconfirmed_timeout",
        survived: (state == "pass").then(|| vec!["bin".to_string()]),
        timed_out: state == "unconfirmed_timeout",
        unable: state == "unable",
        spent: false,
    };
    let outcome_of = |outcome: &str| match outcome {
        "unviable" => None,
        "pass" => Some(Outcome::Pass),
        "fail" => Some(Outcome::Fail),
        "timeout" => Some(Outcome::Timeout),
        "unable" => Some(Outcome::Unable),
        other => panic!("unexpected outcome {other}"),
    };
    for (probe_state, built_outcome, mode) in rows {
        let probe = job_of(probe_state);
        match mode {
            "all_tests" => {
                let again = JobResult {
                    external_kill: false,
                    first_pass_timeout: false,
                    unconfirmed_timeout: false,
                    survived: (built_outcome == "pass").then(|| vec!["bin".to_string()]),
                    timed_out: built_outcome == "timeout",
                    unable: built_outcome == "unable",
                    spent: false,
                };
                let expected = matches!(built_outcome, "fail" | "timeout");
                assert_eq!(
                    audit_all_tests_disagrees(&again),
                    expected,
                    "{probe_state}/{built_outcome}/{mode}"
                );
            }
            "source_twin" => {
                let built = outcome_of(built_outcome);
                let expected = if matches!(probe_state, "unable" | "unconfirmed_timeout")
                    || matches!(built_outcome, "unviable" | "unable")
                {
                    None
                } else {
                    Some((built_outcome == "pass") != (probe_state == "pass"))
                };
                assert_eq!(
                    audit_source_comparison(&probe, built),
                    expected,
                    "{probe_state}/{built_outcome}/{mode}"
                );
            }
            other => panic!("unexpected mode {other}"),
        }
    }
    assert!(!audit_all_tests_disagrees(&job_of("unconfirmed_timeout")));
    assert_eq!(
        audit_source_comparison(&job_of("pass"), Some(Outcome::ExternalKill)),
        None
    );
}

#[test]
fn wrapper_relative_rejects_escape_and_control_characters() {
    assert_eq!(
        wrapper_relative(Path::new("./scripts/wrap.sh")).unwrap(),
        PathBuf::from("scripts/wrap.sh")
    );
    for bad in [
        "",
        ".",
        "../wrap.sh",
        "a/../wrap.sh",
        "/usr/bin/env",
        "scripts/wrap\0.sh",
        "scripts/wrap\n.sh",
    ] {
        assert!(wrapper_relative(Path::new(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn stronger_assertions_includes_boundary_mutants() {
    let source = "\
pub fn is_adult(age: u32) -> bool {
    age >= 18
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_only_above_boundary() {
        let _ = is_adult(18);
        assert!(is_adult(20));
    }
}
";
    let parsed = syn::parse_file(source).unwrap();
    let found = instrument::discover(source, 0).unwrap();
    assert!(!found.sites.is_empty());
    let candidates = stronger_assertions(
        source,
        &parsed,
        found.sites.iter().chain(&found.rebuild_sites),
    );
    assert!(
        candidates
            .iter()
            .any(|c| c.description.contains("age > 18")),
        "expected strict boundary candidate `age > 18`, got: {:?}",
        candidates
            .iter()
            .map(|c| c.description.as_str())
            .collect::<Vec<_>>()
    );
}

#[cfg(unix)]
#[test]
fn shared_witness_preserves_original_binary_across_mutant_overwrite() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = std::env::temp_dir().join(format!("tmt-shared-witness-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let marks = root.join("marks");
    fs::create_dir_all(&marks).unwrap();
    let exe_path = root.join("deps_test_bin");
    let write_script = |body: &str| {
        fs::write(&exe_path, body).unwrap();
        fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).unwrap();
    };

    let baseline = TestBinary {
        name: "unit".into(),
        cwd: root.clone(),
        marks: marks.clone(),
        git_ceiling: root.clone(),
        work_lock: None,
        tests: BTreeSet::new(),
        runner: Runner::Isolated {
            exe: exe_path.clone(),
            test: "unit".into(),
            ignored: false,
            wrapper: None,
        },
        baseline: Duration::from_millis(50),
        untraced_baseline: None,
        timeout_diagnostic: std::sync::Once::new(),
        traced: Duration::ZERO,
        timeout: Some(Duration::from_secs(5)),
        wrapper_grace: Duration::from_millis(100),
        wrapper_grace_counter: None,
        report_slow: false,
        disable_proptest_persistence: false,
        baseline_threads: None,
        filtered_timings: Default::default(),
        test_times: Default::default(),
        trace: Trace::default(),
        effects_baseline: std::sync::OnceLock::new(),
    };

    let mut scenario = witness::Scenario::default();
    scenario.expression = "f(1)".into();
    let make_candidate = || witness::Candidate {
        edits: vec![],
        scope: 1..=1,
        signature_lines: vec![1],
        description: "m".into(),
        rule: "bit-mask",
        existing: false,
        advice: None,
        file: PathBuf::from("src/lib.rs"),
        scenarios: vec![scenario.clone()],
        finding_at: None,
    };
    let c1 = make_candidate();
    let c2 = make_candidate();
    let survivors = vec![
        WitnessSurvivor {
            candidate: &c1,
            at: report::Location::default(),
            existing: None,
            scenarios: vec![(&c1.scenarios[0], &baseline)],
        },
        WitnessSurvivor {
            candidate: &c2,
            at: report::Location::default(),
            existing: None,
            scenarios: vec![(&c2.scenarios[0], &baseline)],
        },
    ];

    let build_count = std::cell::Cell::new(0usize);
    let originals = shared_witnesses(
        "fn f(x: i32) -> i32 { x }\n",
        &survivors,
        None,
        true,
        DEFAULT_BASELINE_TIMEOUT,
        |_edits| {
            let n = build_count.get();
            build_count.set(n + 1);
            if n == 0 {
                write_script("#!/bin/sh\nprintf '42\\n' >> \"$TMT_WITNESS_OUTPUT\"\n");
            } else {
                write_script("#!/bin/sh\nprintf '42\\ttrue\\n' >> \"$TMT_WITNESS_OUTPUT\"\n");
            }
            Ok(Some(exe_path.clone()))
        },
        |_| {},
    )
    .unwrap();

    let shared = originals[0].as_ref().expect("shared witness");
    let saved_path = shared.original_exe.path.clone();
    assert_ne!(saved_path, exe_path);
    assert!(saved_path.exists());

    // Simulate Cargo overwriting the exact same output path when building a mutant.
    write_script("#!/bin/sh\nprintf '99\\tfalse\\n' >> \"$TMT_WITNESS_OUTPUT\"\n");

    let mutant = observe_witness(
        &baseline,
        exe_path.clone(),
        None,
        &c1.scenarios[0],
        &shared.name,
        true,
        true,
        DEFAULT_BASELINE_TIMEOUT,
    )
    .unwrap()
    .expect("mutant observation");
    assert_eq!(mutant.value, "99");
    assert_eq!(mutant.equals_expected, Some(false));

    let rechecked = observe_witness(
        &baseline,
        saved_path.clone(),
        None,
        &c1.scenarios[0],
        &shared.name,
        true,
        true,
        DEFAULT_BASELINE_TIMEOUT,
    )
    .unwrap()
    .expect("preserved original observation");
    assert_eq!(rechecked.value, "42");
    assert_eq!(rechecked.equals_expected, Some(true));

    drop(originals);
    assert!(
        !saved_path.exists(),
        "preserved witness binary should be cleaned up on drop"
    );

    // Colliding pre-existing files and symlinks at candidate backup paths must be preserved.
    let pid = std::process::id();
    let existing_file = root.join(format!("tmt-orig-{pid}-0-deps_test_bin"));
    let symlink_target = root.join("keep_me");
    let existing_link = root.join(format!("tmt-orig-{pid}-1-deps_test_bin"));
    fs::write(&existing_file, "preexisting").unwrap();
    fs::write(&symlink_target, "link-target").unwrap();
    std::os::unix::fs::symlink(&symlink_target, &existing_link).unwrap();

    let counter = std::sync::atomic::AtomicUsize::new(0);
    let saved = SavedExecutable::copy_from_with_counter(&exe_path, &counter).unwrap();
    let expected_slot = root.join(format!("tmt-orig-{pid}-2-deps_test_bin"));
    assert_eq!(saved.path, expected_slot);
    assert_eq!(fs::read_to_string(&existing_file).unwrap(), "preexisting");
    assert_eq!(fs::read_to_string(&symlink_target).unwrap(), "link-target");
    drop(saved);
    assert!(!expected_slot.exists());
    assert_eq!(fs::read_to_string(&existing_file).unwrap(), "preexisting");
    assert_eq!(fs::read_to_string(&symlink_target).unwrap(), "link-target");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn workspace_report_prefix_preserves_literal_backslashes_on_unix_and_keeps_crate_api() {
    let found = crate::instrument::discover_with_errors("fn f() -> bool { true }", 0, &[]).unwrap();
    assert!(!found.sites.is_empty());
    assert_eq!(workspace_report_prefix(Path::new("")), "");
    assert_eq!(
        workspace_report_prefix(Path::new("crates/core")),
        "crates/core/"
    );
    #[cfg(unix)]
    assert_eq!(
        workspace_report_prefix(Path::new(r"crates/a\b")),
        r"crates/a\b/"
    );
}

#[test]
fn describe_effects_skips_unknown_test_marker_in_multi_test_list() {
    let source = "fn f(s: &mut S) -> bool { s.reset(); s.count > 1 }";
    let discovered = instrument::discover(source, 0).unwrap();
    let sites: BTreeMap<u32, (&str, &Site)> = discovered
        .sites
        .iter()
        .map(|s| (s.id, ("src/lib.rs", s)))
        .collect();
    let set = |items: &[Change]| items.iter().cloned().collect::<BTreeSet<_>>();

    let stmt_id = discovered
        .sites
        .iter()
        .find(|s| matches!(s.kind, SiteKind::Stmt))
        .expect("stmt site")
        .id;
    let cmp_id = discovered
        .sites
        .iter()
        .find(|s| matches!(s.kind, SiteKind::Cmp { .. }))
        .expect("cmp site")
        .id;

    // UNKNOWN_TEST ("?") sorts before alphabetic test names in BTreeMap, so mixed lists
    // must pick the first named test as representative and never display raw `?`.
    let mut mixed = BTreeMap::new();
    mixed.insert(
        UNKNOWN_TEST.to_string(),
        set(&[Change::NowRuns { site: stmt_id }]),
    );
    mixed.insert(
        "tests::alpha".to_string(),
        set(&[Change::NowRuns { site: stmt_id }]),
    );
    mixed.insert(
        "tests::beta".to_string(),
        set(&[Change::NowRuns { site: stmt_id }]),
    );
    let lines = describe_effects(&mixed, &sites);
    assert_eq!(
        lines,
        ["with the mutant, `tests::alpha` (and 2 more) now runs `s.reset();` (src/lib.rs:1)"]
    );
    assert!(lines.iter().all(|line| !line.contains("`?`")));

    // Single UNKNOWN_TEST still renders as "a test".
    let mut only_unknown = BTreeMap::new();
    only_unknown.insert(
        UNKNOWN_TEST.to_string(),
        set(&[Change::NoLongerRuns { site: cmp_id }]),
    );
    assert_eq!(
        describe_effects(&only_unknown, &sites),
        ["with the mutant, a test no longer runs `s.count > 1` (src/lib.rs:1)"]
    );
}

#[test]
fn proptest_persistence_policy_matches_pict_table() {
    let copy = PathBuf::from("/work/src");
    let pkg = copy.join("crates/alpha");
    let other_pkg = copy.join("crates/beta");

    let mut rows = 0usize;
    for line in include_str!("../../tests/data/proptest_persistence.pict.tsv")
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
    {
        rows += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 3, "unexpected PICT row: {line}");
        let (existing, parent_disable, keep_opt_out) = (cols[0], cols[1], cols[2]);

        let mut kept_files = HashSet::new();
        kept_files.insert(pkg.join("src/lib.rs"));
        kept_files.insert(other_pkg.join("src/lib.rs"));
        match existing {
            "none" => {}
            "dir_in_pkg" => {
                kept_files.insert(pkg.join("proptest-regressions/lib.txt"));
            }
            "ext_in_pkg" => {
                kept_files.insert(pkg.join("tests/props.proptest-regressions"));
            }
            "workspace_root" => {
                kept_files.insert(copy.join("proptest-regressions/lib.txt"));
            }
            "other_pkg" => {
                kept_files.insert(other_pkg.join("proptest-regressions/lib.txt"));
            }
            other => panic!("unknown existing_regressions: {other}"),
        }

        let parent_env_set = match parent_disable {
            "unset" => false,
            "set" => true,
            other => panic!("unknown parent_disable_env: {other}"),
        };
        let keep_setting = match keep_opt_out {
            "unset" => None,
            "empty" => Some(std::ffi::OsString::new()),
            "set" => Some(std::ffi::OsString::from("1")),
            other => panic!("unknown keep_opt_out_env: {other}"),
        };
        let keep_requested = keep_proptest_persistence_requested(keep_setting);

        let expected = existing == "none" && !parent_env_set && !keep_requested;

        assert_eq!(
            should_disable_proptest_persistence(
                scope_has_proptest_regressions(&copy, &kept_files),
                parent_env_set,
                keep_requested,
            ),
            expected,
            "mismatch for PICT row: {line}"
        );
    }
    assert_eq!(rows, 30, "expected full 3-way PICT table");
}

#[test]
fn proptest_regressions_detection_ignores_ancestor_names_and_empty_dirs() {
    // An ancestor directory named `proptest-regressions` above `scope_root` must not
    // trigger a false positive for files inside `scope_root`.
    let scope = PathBuf::from("/tmp/proptest-regressions/work/src/pkg");
    let mut kept_files = HashSet::new();
    kept_files.insert(scope.join("src/lib.rs"));
    assert!(!scope_has_proptest_regressions(&scope, &kept_files));

    // A nested `proptest-regressions` file inside the scope must be detected.
    kept_files.insert(scope.join("proptest-regressions/nested/mod.txt"));
    assert!(scope_has_proptest_regressions(&scope, &kept_files));
}

#[cfg(unix)]
#[test]
fn run_binary_applies_proptest_persistence_env_policy() {
    let dir = scratch("proptest-env-policy");
    let seen = dir.join("seen.txt");
    let body = format!(
        "#!/bin/sh\nprintf '%s' \"${{{}:-<unset>}}\" > \"{}\"\n",
        PROPTEST_DISABLE_ENV,
        seen.display()
    );

    // When disabled=true and parent env is unset, run_binary injects `=1`.
    let mut disabled = script_binary(&dir, &body);
    disabled.disable_proptest_persistence = true;
    let outcome = run_binary(
        &disabled,
        None,
        &[],
        Duration::from_secs(10),
        RunOutput::Quiet,
        1,
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Pass);
    if std::env::var_os(PROPTEST_DISABLE_ENV).is_none()
        && !keep_proptest_persistence_requested(std::env::var_os(TMT_KEEP_PROPTEST_PERSISTENCE_ENV))
    {
        assert_eq!(fs::read_to_string(&seen).unwrap(), "1");
    }

    // When disabled=false and parent env is unset, run_binary does not inject it.
    let mut enabled = script_binary(&dir, &body);
    enabled.disable_proptest_persistence = false;
    let outcome = run_binary(
        &enabled,
        None,
        &[],
        Duration::from_secs(10),
        RunOutput::Quiet,
        1,
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Pass);
    if std::env::var_os(PROPTEST_DISABLE_ENV).is_none()
        && !keep_proptest_persistence_requested(std::env::var_os(TMT_KEEP_PROPTEST_PERSISTENCE_ENV))
    {
        assert_eq!(fs::read_to_string(&seen).unwrap(), "<unset>");
    }
}

#[test]
fn validate_target_selection_checks_every_test_target_and_hints_non_test_targets() {
    let target = |name: &str, kind: &str, test: bool, required: &[&str]| Target {
        name: name.to_string(),
        kind: vec![kind.to_string()],
        src_path: PathBuf::from(format!("src/{name}.rs")),
        edition: "2021".to_string(),
        test,
        doctest: false,
        required_features: required.iter().map(|s| (*s).to_string()).collect(),
    };
    let pkg = Package {
        name: "ws-app".to_string(),
        version: "0.1.0".to_string(),
        dependencies: vec![],
        features: BTreeMap::from([("contract".to_string(), vec![])]),
        manifest_path: PathBuf::from("ws/app/Cargo.toml"),
        targets: vec![
            target("uses_core", "test", true, &[]),
            target("contract", "test", true, &["contract"]),
            target("sample", "example", false, &[]),
            target("timing", "bench", false, &[]),
        ],
    };

    // One valid + one misspelled target must fail rather than silently dropping the typo.
    let err = validate_target_selection(
        &[&pkg],
        &TestSelection {
            targets: vec!["uses_core".to_string(), "uses_cor".to_string()],
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("uses_cor"), "{err}");

    // Existing example/bench with `test = false` gives an actionable hint.
    let ex_err = validate_target_selection(
        &[&pkg],
        &TestSelection {
            targets: vec!["sample".to_string()],
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(ex_err.to_string().contains("example"), "{ex_err}");
    assert!(ex_err.to_string().contains("test = true"), "{ex_err}");

    // Post-build validation catches missing required-features on one of multiple `--test` flags.
    let built = vec![(
        "uses_core".to_string(),
        PathBuf::from("target/debug/deps/uses_core"),
        "ws-app".to_string(),
        vec!["test".to_string()],
    )];
    let missing_err = validate_built_targets(
        &[&pkg],
        &TestSelection {
            integration_tests: vec!["uses_core".to_string(), "contract".to_string()],
            ..Default::default()
        },
        &built,
    )
    .unwrap_err();
    assert!(
        missing_err.to_string().contains("contract"),
        "{missing_err}"
    );
    assert!(
        missing_err
            .to_string()
            .contains("requires feature(s): contract"),
        "{missing_err}"
    );

    // Virtual workspace: unqualified `-F contract` applies to selected package and keeps selected_targets.
    let flags = test_build_flags(
        &[&pkg],
        &TestSelection {
            integration_tests: vec!["contract".to_string()],
            ..Default::default()
        },
        Path::new("ws"),
        &CargoConfig {
            features: vec!["contract".to_string()],
            ..Default::default()
        },
        true,
    );
    assert_eq!(flags, Some(vec!["--test=contract".to_string()]));

    // Non-virtual workspace (root package exists): unqualified `-F contract` is not assumed for a child member.
    let non_virtual_flags = test_build_flags(
        &[&pkg],
        &TestSelection {
            integration_tests: vec!["contract".to_string()],
            ..Default::default()
        },
        Path::new("ws"),
        &CargoConfig {
            features: vec!["contract".to_string()],
            ..Default::default()
        },
        false,
    );
    assert_eq!(non_virtual_flags, None);
}

#[test]
fn dependents_and_cargo_spec_separate_external_same_name_path_dependency() {
    let ws_core = Package {
        name: "ws-core".to_string(),
        version: "0.0.0".to_string(),
        dependencies: vec![],
        features: BTreeMap::new(),
        manifest_path: PathBuf::from("/repo/core/Cargo.toml"),
        targets: vec![],
    };
    let ws_app = Package {
        name: "ws-app".to_string(),
        version: "0.0.0".to_string(),
        dependencies: vec![Dependency {
            name: "ws-core".to_string(),
            path: Some(PathBuf::from("/repo/core")),
        }],
        features: BTreeMap::new(),
        manifest_path: PathBuf::from("/repo/app/Cargo.toml"),
        targets: vec![],
    };
    let ws_viewer = Package {
        name: "ws-viewer".to_string(),
        version: "0.0.0".to_string(),
        dependencies: vec![Dependency {
            name: "ws-core".to_string(),
            path: Some(PathBuf::from("/external/ws-core-9")),
        }],
        features: BTreeMap::new(),
        manifest_path: PathBuf::from("/repo/viewer/Cargo.toml"),
        targets: vec![],
    };
    let ws_registry = Package {
        name: "ws-reg".to_string(),
        version: "0.0.0".to_string(),
        dependencies: vec![Dependency {
            name: "ws-core".to_string(),
            path: None,
        }],
        features: BTreeMap::new(),
        manifest_path: PathBuf::from("/repo/reg/Cargo.toml"),
        targets: vec![],
    };
    let packages = [ws_core, ws_app, ws_viewer, ws_registry];

    assert_eq!(dependents_of("ws-core", &packages), vec!["ws-app"]);
    assert_eq!(
        packages[0].cargo_spec(PathBuf::from("member")).fragment,
        "ws-core@0.0.0"
    );
    assert_eq!(
        packages[1].cargo_spec(PathBuf::from("member")).fragment,
        "ws-app@0.0.0"
    );
    // Even without any path dependencies at all, a same-name registry dep must not match.
    let reg_only = [
        Package {
            name: "ws-core".to_string(),
            version: "0.0.0".to_string(),
            dependencies: vec![],
            features: BTreeMap::new(),
            manifest_path: PathBuf::from("/repo/core/Cargo.toml"),
            targets: vec![],
        },
        Package {
            name: "ws-reg".to_string(),
            version: "0.0.0".to_string(),
            dependencies: vec![Dependency {
                name: "ws-core".to_string(),
                path: None,
            }],
            features: BTreeMap::new(),
            manifest_path: PathBuf::from("/repo/reg/Cargo.toml"),
            targets: vec![],
        },
    ];
    assert!(dependents_of("ws-core", &reg_only).is_empty());
    assert_eq!(
        reg_only[0].cargo_spec(PathBuf::from("member")).fragment,
        "ws-core@0.0.0"
    );
    assert_eq!(
        find_package(&packages, "ws-core@0.0.0").map(|p| p.name.as_str()),
        Some("ws-core")
    );
    assert!(find_package(&packages, "ws-core@9.0.0").is_none());
}

#[test]
fn comparable_path_normalizes_windows_verbatim_separators_and_drive_case() {
    assert_eq!(
        comparable_path_windows(Path::new(r"\\?\C:\review-app\src\lib.rs")),
        comparable_path_windows(Path::new(r"c:\review-app\src\lib.rs"))
    );
    assert_eq!(
        comparable_path_windows(Path::new(r"\\?\Z:\review\win-source\src\lib.rs")),
        comparable_path_windows(Path::new("z:/review/win-source/src/lib.rs"))
    );
    #[cfg(unix)]
    assert_ne!(
        comparable_path(Path::new(r"a\b.rs")),
        comparable_path(Path::new("a/b.rs"))
    );
}

#[test]
fn is_js_package_node_modules_only_skips_js_package_roots() {
    let dir = std::env::temp_dir().join(format!("tmt-node-modules-skip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("node_modules")).unwrap();
    fs::create_dir_all(dir.join("src/node_modules")).unwrap();
    fs::write(
        dir.join("src/node_modules/rules.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("web/node_modules")).unwrap();
    fs::write(dir.join("web/package.json"), "{}\n").unwrap();
    fs::create_dir_all(dir.join("docs")).unwrap();
    fs::write(dir.join("docs/node_modules"), "plain file\n").unwrap();

    assert!(is_js_package_node_modules(&dir.join("node_modules"), &dir));
    assert!(is_js_package_node_modules(
        &dir.join("web/node_modules"),
        &dir
    ));
    assert!(!is_js_package_node_modules(
        &dir.join("src/node_modules"),
        &dir
    ));
    assert!(!is_js_package_node_modules(
        &dir.join("src/node_modules/rules.rs"),
        &dir
    ));
    assert!(!is_js_package_node_modules(
        &dir.join("docs/node_modules"),
        &dir
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn repair_cache_fingerprint_hashes_nested_target_and_node_modules_in_external_dep() {
    let root =
        std::env::temp_dir().join(format!("tmt-repair-cache-ext-dep-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let stage = root.join("work/src");
    let copy = stage.clone();
    let workspace = root.join("ws");
    let ext = root.join("ext-dep");
    fs::create_dir_all(&copy).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(ext.join(".git")).unwrap();
    fs::create_dir_all(ext.join("src/target")).unwrap();
    fs::create_dir_all(ext.join("src/node_modules")).unwrap();
    fs::create_dir_all(ext.join("target")).unwrap();
    fs::create_dir_all(ext.join("cached-target")).unwrap();
    fs::create_dir_all(ext.join("web/node_modules")).unwrap();
    fs::write(ext.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(ext.join("web/package.json"), "{}\n").unwrap();
    fs::write(ext.join("src/target/api.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    fs::write(
        ext.join("src/node_modules/mod.rs"),
        "pub fn m() -> i32 { 1 }\n",
    )
    .unwrap();
    // Cargo build output carries CACHEDIR.TAG; a plain `target/lib.rs` source dir does not.
    fs::write(ext.join("target/lib.rs"), "pub fn t() -> i32 { 1 }\n").unwrap();
    fs::write(
        ext.join("cached-target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    fs::write(ext.join("cached-target/build.log"), "initial\n").unwrap();
    fs::write(ext.join("web/node_modules/pkg.js"), "v1\n").unwrap();
    fs::write(ext.join("z_after.rs"), "pub fn z() -> i32 { 1 }\n").unwrap();
    #[cfg(unix)]
    {
        let linked = root.join("linked-target");
        fs::create_dir_all(&linked).unwrap();
        fs::write(linked.join("sym.rs"), "pub fn s() -> i32 { 1 }\n").unwrap();
        std::os::unix::fs::symlink(&linked, ext.join("src/sym_target")).unwrap();
    }

    let state = WorkCopy::open_with_copy_root(&root.join("work"), &stage, &copy);
    let ext_deps = BTreeSet::from([ext.clone()]);
    let cargo = CargoConfig::default();

    let fp = || {
        repair_cache::compute_fingerprint(
            &stage,
            &copy,
            &workspace,
            &state,
            &ext_deps,
            "demo",
            &["demo"],
            &cargo,
            None,
            None,
            &[],
            false,
            &[],
        )
    };

    let fp0 = fp();

    // Editing cached build output (CACHEDIR.TAG) should NOT change fingerprint.
    fs::write(ext.join("cached-target/build.log"), "changed\n").unwrap();
    assert_eq!(fp0, fp());

    // Without gitignore, web/node_modules/pkg.js IS hashed (tracked Rust sources beside package.json are not dropped).
    fs::write(ext.join("web/node_modules/pkg.js"), "v2\n").unwrap();
    let fp_nm = fp();
    assert_ne!(fp0, fp_nm);

    // Editing ext/target/lib.rs (no CACHEDIR.TAG) MUST change fingerprint.
    fs::write(ext.join("target/lib.rs"), "pub fn t() -> i32 { 2 }\n").unwrap();
    let fp_root_target = fp();
    assert_ne!(fp_nm, fp_root_target);

    // Editing ext/src/target/api.rs MUST change fingerprint.
    fs::write(ext.join("src/target/api.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    let fp1 = fp();
    assert_ne!(fp_root_target, fp1);

    // Editing ext/src/node_modules/mod.rs MUST change fingerprint.
    fs::write(
        ext.join("src/node_modules/mod.rs"),
        "pub fn m() -> i32 { 2 }\n",
    )
    .unwrap();
    let fp2 = fp();
    assert_ne!(fp1, fp2);

    // Entries sorting after `.git` and `target` must still be hashed (not skipped by early break).
    fs::write(ext.join("z_after.rs"), "pub fn z() -> i32 { 2 }\n").unwrap();
    let fp3 = fp();
    assert_ne!(fp2, fp3);

    // Editing a file behind a symlinked directory AND retargeting a symlink between
    // two already-visited directories MUST both change fingerprint.
    #[cfg(unix)]
    {
        fs::write(
            root.join("linked-target/sym.rs"),
            "pub fn s() -> i32 { 2 }\n",
        )
        .unwrap();
        let fp4 = fp();
        assert_ne!(fp3, fp4);

        fs::create_dir_all(ext.join("a_dir")).unwrap();
        fs::create_dir_all(ext.join("b_dir")).unwrap();
        fs::write(ext.join("a_dir/x.rs"), "pub fn x() {}\n").unwrap();
        fs::write(ext.join("b_dir/y.rs"), "pub fn y() {}\n").unwrap();
        let z_link = ext.join("z_link");
        std::os::unix::fs::symlink(ext.join("a_dir"), &z_link).unwrap();
        let fp_a = fp();
        fs::remove_file(&z_link).unwrap();
        std::os::unix::fs::symlink(ext.join("b_dir"), &z_link).unwrap();
        let fp_b = fp();
        assert_ne!(fp_a, fp_b);
    }

    let _ = fs::remove_dir_all(&root);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn try_reap_child_cleans_descendant_in_group_before_reaping() {
    use std::os::unix::process::CommandExt as _;

    let dir = std::env::temp_dir().join(format!("tmt-try-reap-child-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let child_pid_file = dir.join("descendant.pid");

    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        &format!(
            "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}'; exit 0",
            child_pid_file.display()
        ),
    ]);
    cmd.process_group(0);
    let mut child = cmd.spawn().unwrap();
    let group = child.id();

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = runner::try_reap_child(&mut child, group, true).unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "child did not exit in time");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());

    // The descendant spawned in the same process group must have been killed before reap.
    let desc_pid: u32 = fs::read_to_string(&child_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Check `ps -o state=` rather than `kill -0` so unreaped zombies in containers
    // without an eager PID 1 reaper are not misclassified as still running.
    let is_running = |pid: u32| -> bool {
        let out = Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .expect("ps must be executable to verify descendant termination");
        if !out.status.success() {
            // `ps -p <pid>` exits 1 with empty stdout/stderr when the PID no longer exists.
            assert_eq!(
                out.status.code(),
                Some(1),
                "unexpected ps exit status: {:?}, stderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.stdout.is_empty() && out.stderr.is_empty(),
                "unexpected ps failure output: stdout={:?}, stderr={:?}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return false;
        }
        let state = String::from_utf8_lossy(&out.stdout);
        let trimmed = state.trim();
        !trimmed.is_empty() && !trimmed.starts_with('Z')
    };
    let kill_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < kill_deadline {
        if !is_running(desc_pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !is_running(desc_pid),
        "descendant {desc_pid} survived try_reap_child"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
const DIE_WITH_PARENT_REPORT: &str = "TMT_DIE_WITH_PARENT_UNIT_TEST_REPORT";

/// Run as a process of its own by the test below: starts a command that is to die with
/// it, says which one, and waits to be killed.
#[cfg(target_os = "linux")]
#[test]
fn a_helper_starts_a_command_that_is_to_die_with_it() {
    let Some(report) = std::env::var_os(DIE_WITH_PARENT_REPORT) else {
        return;
    };
    let report = PathBuf::from(report);
    let mut command = Command::new("sleep");
    command.arg("60");
    die_with_parent(&mut command);
    // Never waited for: the kernel is to kill it when this helper is killed.
    #[allow(clippy::zombie_processes)]
    let child = command.spawn().unwrap();
    let unfinished = report.with_extension("tmp");
    fs::write(&unfinished, child.id().to_string()).unwrap();
    fs::rename(&unfinished, &report).unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// SIGKILL runs no handler in the tool, so nothing there can stop the children: the
/// kernel has to.
#[cfg(target_os = "linux")]
#[test]
fn a_direct_child_is_killed_by_the_kernel_when_the_tool_is_killed() {
    let dir = scratch("die-with-parent");
    let report = dir.join("child.pid");
    let module = module_path!().split_once("::").unwrap().1;
    let mut helper = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::a_helper_starts_a_command_that_is_to_die_with_it"),
            "--nocapture",
        ])
        .env(DIE_WITH_PARENT_REPORT, &report)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let child: u32 = loop {
        if let Ok(text) = fs::read_to_string(&report) {
            break text.trim().parse().unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the helper never started its command"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let running = |pid: u32| {
        // A process that has ended and is not yet collected is a zombie ("Z").
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat[stat.rfind(')')? + 1..]
                    .split_whitespace()
                    .next()
                    .map(|state| state != "Z")
            })
            .unwrap_or(false)
    };
    assert!(running(child), "the command is running under the helper");
    helper.kill().unwrap();
    helper.wait().unwrap();
    let killed = Instant::now();
    while running(child) && killed.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let survived = running(child);
    if survived {
        signal_test_group(child, 9);
        let _ = Command::new("kill")
            .args(["-9", &child.to_string()])
            .status();
    }
    assert!(
        !survived,
        "the command outlived the process that started it"
    );
}

/// A filesystem that keeps modification times to a granularity, with a clock of its
/// own: what the rebuild decisions are tested against.
struct SimulatedDisk {
    granularity: Duration,
    /// No modification time can be changed any more.
    frozen: std::cell::Cell<bool>,
    now: std::cell::Cell<std::time::SystemTime>,
    mtimes: RefCell<BTreeMap<PathBuf, std::time::SystemTime>>,
    /// Outputs of compilations that do not read the changed file.
    without_the_file: BTreeSet<PathBuf>,
}

impl SimulatedDisk {
    fn new(granularity: Duration) -> Self {
        Self {
            granularity,
            frozen: std::cell::Cell::new(false),
            // A tenth of a second into a second, so that a build and the write after
            // it fall into one second.
            now: std::cell::Cell::new(
                std::time::UNIX_EPOCH + Duration::from_millis(1_000_000_000_100),
            ),
            mtimes: RefCell::default(),
            without_the_file: BTreeSet::new(),
        }
    }

    /// The time as this filesystem keeps it.
    fn stamp(&self, time: std::time::SystemTime) -> std::time::SystemTime {
        let since = time.duration_since(std::time::UNIX_EPOCH).unwrap();
        let kept = since.as_nanos() / self.granularity.as_nanos() * self.granularity.as_nanos();
        std::time::UNIX_EPOCH + Duration::from_nanos(u64::try_from(kept).unwrap())
    }

    fn pass(&self, time: Duration) {
        self.now.set(self.now.get() + time);
    }

    fn touch(&self, path: &Path, ahead: Duration) {
        if !self.frozen.get() {
            self.mtimes
                .borrow_mut()
                .insert(path.to_path_buf(), self.stamp(self.now.get() + ahead));
        }
    }
}

impl SourceDisk for SimulatedDisk {
    fn modified(&self, path: &Path) -> std::io::Result<std::time::SystemTime> {
        self.mtimes
            .borrow()
            .get(path)
            .copied()
            .ok_or_else(|| std::io::ErrorKind::NotFound.into())
    }

    fn set_modified(&self, path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
        if !self.frozen.get() {
            self.mtimes
                .borrow_mut()
                .insert(path.to_path_buf(), self.stamp(time));
        }
        Ok(())
    }

    fn compiled(&self, unit: &BuiltUnit, _: &Path) -> bool {
        !unit
            .outputs
            .iter()
            .any(|output| self.without_the_file.contains(output))
    }
}

#[test]
fn a_written_source_is_made_newer_than_the_last_build_at_every_granularity() {
    let file = Path::new("/copy/src/lib.rs");
    for granularity in [
        Duration::from_nanos(1),
        Duration::from_micros(1),
        Duration::from_secs(1),
        Duration::from_secs(2),
    ] {
        let disk = SimulatedDisk::new(granularity);
        // The build started and ended, and the file is written, within one tick.
        let build_started = disk.stamp(disk.now.get());
        disk.pass(Duration::from_millis(300));
        let build_seen_until = disk.now.get();
        disk.touch(file, Duration::ZERO);
        if granularity >= Duration::from_secs(1) {
            assert!(
                disk.modified(file).unwrap() <= build_started,
                "the write alone is not newer than the build at {granularity:?}: cargo would not recompile"
            );
        }
        advance_past(&disk, file, build_seen_until).unwrap();
        let modified = disk.modified(file).unwrap();
        assert!(modified > build_seen_until, "{granularity:?}");
        assert!(modified > build_started, "{granularity:?}");
        // No further into the future than it has to be: cargo would otherwise take the
        // file for changed again and again until the clock had caught up.
        assert!(
            modified <= build_seen_until + granularity.max(Duration::from_nanos(1)),
            "{granularity:?}: {modified:?}"
        );
        // A file that is newer already is left alone.
        advance_past(&disk, file, build_seen_until).unwrap();
        assert_eq!(disk.modified(file).unwrap(), modified);
    }

    // After the clock was set back the file is older than the builds: moved as well.
    let disk = SimulatedDisk::new(Duration::from_nanos(1));
    let build_seen_until = disk.now.get() + Duration::from_secs(3600);
    disk.touch(file, Duration::ZERO);
    advance_past(&disk, file, build_seen_until).unwrap();
    assert!(disk.modified(file).unwrap() > build_seen_until);

    // A time that cannot be moved is an error, not a silent success.
    let disk = SimulatedDisk::new(Duration::from_secs(1));
    disk.touch(file, Duration::ZERO);
    disk.frozen.set(true);
    assert!(advance_past(&disk, file, disk.now.get()).is_err());
    assert!(advance_past(&disk, Path::new("/copy/absent.rs"), disk.now.get()).is_err());
}

#[test]
fn the_modification_time_of_a_real_file_is_moved_past_a_moment() {
    let dir = scratch("advance-past");
    let file = dir.join("lib.rs");
    fs::write(&file, "pub fn f() {}\n").unwrap();
    let disk = OnDisk { copy: &dir };
    // As after a clock that was set back: the builds are an hour ahead of the file.
    let until = std::time::SystemTime::now() + Duration::from_secs(3600);
    advance_past(&disk, &file, until).unwrap();
    assert!(fs::metadata(&file).unwrap().modified().unwrap() > until);
    assert_eq!(fs::read_to_string(&file).unwrap(), "pub fn f() {}\n");
    let _ = fs::remove_dir_all(&dir);
}

fn artifact_line(root: &str, output: &str, fresh: bool, test: bool) -> String {
    serde_json::json!({
        "reason": "compiler-artifact",
        "package_id": "path+file:///copy#demo@0.1.0",
        "target": {"name": "demo", "kind": ["lib"], "src_path": root},
        "profile": {"test": test},
        "filenames": [output],
        "executable": null,
        "fresh": fresh,
        "features": [],
    })
    .to_string()
}

#[cfg(unix)]
fn build_output(code: i32, stdout: String) -> std::process::Output {
    use std::os::unix::process::ExitStatusExt as _;
    std::process::Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: stdout.into_bytes(),
        stderr: b"error: could not compile `demo`".to_vec(),
    }
}

/// Recorded from cargo: on a filesystem with coarse timestamps the unit whose
/// compilation started in an earlier second is recompiled and the other is not.
#[cfg(unix)]
#[test]
fn a_build_that_reuses_one_unit_of_a_changed_file_is_not_a_build_of_it() {
    let file = Path::new("/copy/src/math.rs");
    let owners = BTreeSet::from([PathBuf::from("/copy/src/lib.rs")]);
    let lib = "/copy/target/debug/deps/libdemo-1.rlib";
    let unit_tests = "/copy/target/debug/deps/demo-2";
    let other = artifact_line(
        "/copy/other/src/lib.rs",
        "/copy/target/libother.rlib",
        true,
        false,
    );
    let build_with = |lib_fresh: bool, tests_fresh: bool| {
        [
            artifact_line("/copy/src/lib.rs", lib, lib_fresh, false),
            artifact_line("/copy/src/lib.rs", unit_tests, tests_fresh, true),
            other.clone(),
            r#"{"reason":"build-finished","success":true}"#.to_string(),
        ]
        .join("\n")
    };
    assert_eq!(
        built_units(&build_with(true, false)),
        [
            BuiltUnit {
                root: PathBuf::from("/copy/src/lib.rs"),
                outputs: vec![PathBuf::from(lib)],
                fresh: true,
            },
            BuiltUnit {
                root: PathBuf::from("/copy/src/lib.rs"),
                outputs: vec![PathBuf::from(unit_tests)],
                fresh: false,
            },
            BuiltUnit {
                root: PathBuf::from("/copy/other/src/lib.rs"),
                outputs: vec![PathBuf::from("/copy/target/libother.rlib")],
                fresh: true,
            },
        ]
    );

    for (lib_fresh, tests_fresh, is_build) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
        (true, true, false),
    ] {
        let disk = SimulatedDisk::new(Duration::from_secs(1));
        disk.frozen.set(true);
        let changed = ChangedSources::new(&disk);
        changed.changed(file, &owners);
        let mut builds = 0;
        let (built, _) = changed
            .build(true, |_| {
                builds += 1;
                Ok(build_output(0, build_with(lib_fresh, tests_fresh)))
            })
            .unwrap();
        if is_build {
            assert_eq!(built, SourceBuild::Built);
            assert_eq!(builds, 1);
        } else {
            let SourceBuild::Failed(why) = built else {
                panic!("lib fresh: {lib_fresh}, unit tests fresh: {tests_fresh}: {built:?}")
            };
            assert!(why.contains("cargo reused an earlier compilation"), "{why}");
            assert!(why.contains("/copy/src/math.rs"), "{why}");
            assert_eq!(builds, 2, "tried once more before giving up");
        }
    }

    // The second build compiles the unit that the first one reused, and reuses the one
    // that the first one compiled: together they are a build of the file.
    let disk = SimulatedDisk::new(Duration::from_secs(1));
    let changed = ChangedSources::new(&disk);
    changed.changed(file, &owners);
    let mut builds = 0;
    let (built, _) = changed
        .build(true, |_| {
            builds += 1;
            Ok(build_output(0, build_with(builds == 1, builds == 2)))
        })
        .unwrap();
    assert_eq!(built, SourceBuild::Built);
    assert_eq!(builds, 2);

    // With nothing changed, a build that compiles nothing is the build of what is there.
    let disk = SimulatedDisk::new(Duration::from_secs(1));
    let changed = ChangedSources::new(&disk);
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build_with(true, true))))
        .unwrap();
    assert_eq!(built, SourceBuild::Built);

    // A build without any unit of the changed file is not a build of it.
    let changed = ChangedSources::new(&disk);
    changed.changed(file, &owners);
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, other.clone())))
        .unwrap();
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");

    // What a build did not compile stays to be compiled: the next build is asked the
    // same, and one that compiles it settles it.
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build_with(true, true))))
        .unwrap();
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build_with(false, false))))
        .unwrap();
    assert_eq!(built, SourceBuild::Built);
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build_with(true, true))))
        .unwrap();
    assert_eq!(built, SourceBuild::Built, "settled by the build before");

    // The build of the observer alone settles nothing for the build of all the tests.
    let changed = ChangedSources::new(&disk);
    changed.changed(file, &owners);
    let (built, _) = changed
        .build(false, |_| Ok(build_output(0, build_with(false, false))))
        .unwrap();
    assert_eq!(built, SourceBuild::Built);
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build_with(true, true))))
        .unwrap();
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");
}

/// A test file as it was is written for the earlier tests; which targets compile it is
/// not known exactly. A unit that read it and was reused is a build of the old text, and
/// a file that no unit reads holds no build back.
#[cfg(unix)]
#[test]
fn a_test_file_as_it_was_counts_only_in_the_units_that_read_it() {
    let file = Path::new("/copy/tests/common/mod.rs");
    let roots = BTreeSet::from([
        PathBuf::from("/copy/src/lib.rs"),
        PathBuf::from("/copy/tests/api.rs"),
    ]);
    let lib = "/copy/target/debug/deps/libdemo-1.rlib";
    let api = "/copy/target/debug/deps/api-2";
    let build = |api_fresh: bool| {
        [
            artifact_line("/copy/src/lib.rs", lib, true, false),
            artifact_line("/copy/tests/api.rs", api, api_fresh, true),
        ]
        .join("\n")
    };

    // The test target that reads it was compiled: a build of it, though the library was
    // reused (it does not read the file).
    let mut disk = SimulatedDisk::new(Duration::from_nanos(1));
    disk.without_the_file.insert(PathBuf::from(lib));
    let changed = ChangedSources::new(&disk);
    changed.changed_where_read(file, &roots);
    let mut builds = 0;
    let (built, _) = changed
        .build(true, |_| {
            builds += 1;
            Ok(build_output(0, build(false)))
        })
        .unwrap();
    assert_eq!(built, SourceBuild::Built);
    assert_eq!(builds, 1);

    // The test target that reads it was reused, twice: not a build of the text.
    let changed = ChangedSources::new(&disk);
    changed.changed_where_read(file, &roots);
    let mut builds = 0;
    let (built, _) = changed
        .build(true, |_| {
            builds += 1;
            Ok(build_output(0, build(true)))
        })
        .unwrap();
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");
    assert_eq!(builds, 2);

    // No unit reads it (its target is not built): nothing is held back.
    disk.without_the_file.insert(PathBuf::from(api));
    let changed = ChangedSources::new(&disk);
    changed.changed_where_read(file, &roots);
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build(true))))
        .unwrap();
    assert_eq!(built, SourceBuild::Built);

    // A file that is known to be compiled keeps having to be.
    let changed = ChangedSources::new(&disk);
    changed.changed(file, &roots);
    changed.changed_where_read(file, &roots);
    let (built, _) = changed
        .build(true, |_| Ok(build_output(0, build(true))))
        .unwrap();
    assert!(matches!(built, SourceBuild::Failed(_)), "{built:?}");
}

/// One unit of the simulated build.
#[cfg(unix)]
struct SimulatedUnit {
    root: &'static str,
    output: &'static str,
    /// Its compilation reads the changed file; otherwise it follows the units that do
    /// (`follows`) or is never recompiled.
    reads: bool,
    follows: bool,
    /// The start of its last compilation, as the filesystem kept it.
    started: std::time::SystemTime,
    /// The text of the file that its last compilation read.
    holds: String,
}

/// Cargo's decision, on the simulated filesystem: a unit is recompiled if the file is
/// strictly newer than the start of the unit's last compilation.
#[cfg(unix)]
struct SimulatedCargo<'a> {
    disk: &'a SimulatedDisk,
    file: &'static Path,
    text: RefCell<String>,
    units: RefCell<Vec<SimulatedUnit>>,
    builds: std::cell::Cell<usize>,
    /// How far ahead of the clock the compilations are stamped (a clock that is set
    /// back afterwards).
    ahead: std::cell::Cell<Duration>,
    /// Until when the tool has seen builds run.
    seen_until: std::cell::Cell<std::time::SystemTime>,
}

#[cfg(unix)]
impl SimulatedCargo<'_> {
    fn build(&self, outcome: &str) -> Result<std::process::Output> {
        self.builds.set(self.builds.get() + 1);
        let modified = self.disk.modified(self.file).unwrap();
        let mut units = self.units.borrow_mut();
        let dirty: Vec<bool> = {
            let read: Vec<bool> = units
                .iter()
                .map(|unit| unit.reads && modified > unit.started)
                .collect();
            let any = read.iter().any(|dirty| *dirty);
            units
                .iter()
                .zip(&read)
                .map(|(unit, read)| *read || unit.follows && any)
                .collect()
        };
        let result: Result<std::process::Output> = if dirty.iter().any(|dirty| *dirty) {
            match outcome {
                "timed_out" => Err(BuildTimedOut(Duration::from_secs(1)).into()),
                "refused" => Ok(build_output(
                    101,
                    r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","rendered":"error: mismatched types","spans":[{"file_name":"src/math.rs","byte_start":1,"line_start":1,"is_primary":true}],"code":{"code":"E0308","explanation":null}}}"#.to_string(),
                )),
                "failed" => Ok(build_output(101, String::new())),
                "built" => {
                    for (unit, _) in units.iter_mut().zip(&dirty).filter(|(_, dirty)| **dirty) {
                        unit.started = self.disk.stamp(self.disk.now.get() + self.ahead.get());
                        unit.holds = self.text.borrow().clone();
                        self.disk.pass(Duration::from_millis(300));
                        let was_frozen = self.disk.frozen.replace(false);
                        self.disk.touch(Path::new(unit.output), self.ahead.get());
                        self.disk.frozen.set(was_frozen);
                    }
                    Ok(build_output(0, String::new()))
                }
                other => panic!("unknown outcome {other}"),
            }
        } else {
            Ok(build_output(0, String::new()))
        };
        let result = result.map(|mut output| {
            if output.status.success() {
                output.stdout = units
                    .iter()
                    .zip(&dirty)
                    .map(|(unit, dirty)| artifact_line(unit.root, unit.output, !dirty, false))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into_bytes();
            }
            output
        });
        self.disk.pass(Duration::from_millis(200));
        self.seen_until.set(self.disk.now.get());
        result
    }

    /// The tool writes the file as `WorkCopy::write` does: only a text that differs,
    /// and newer than the builds it has seen.
    fn write(&self, text: &str, changed: &ChangedSources<'_>, owners: &BTreeSet<PathBuf>) {
        if *self.text.borrow() == text {
            return;
        }
        *self.text.borrow_mut() = text.to_string();
        self.disk.touch(self.file, Duration::ZERO);
        let _ = advance_past(self.disk, self.file, self.seen_until.get());
        changed.changed(self.file, owners);
    }
}

/// tests/data/source_rebuild.pict.tsv (formal/pict/source_rebuild.pict): whatever the
/// filesystem does with timestamps, a build counts as built only if every unit that
/// compiles the file holds the text that was written.
#[cfg(unix)]
#[test]
fn a_build_of_changed_source_is_built_only_from_the_text_that_was_written() {
    let table = include_str!("../../tests/data/source_rebuild.pict.tsv");
    let mut rows = 0;
    for line in table.lines().skip(1) {
        let cells: Vec<&str> = line.split('\t').collect();
        let [timestamps, previous, owner, outcome] = cells[..] else {
            panic!("{line}")
        };
        rows += 1;
        let granularity = match timestamps {
            "one_second" => Duration::from_secs(1),
            "two_seconds" => Duration::from_secs(2),
            "nanoseconds" | "clock_set_back" | "never_advance" => Duration::from_nanos(1),
            other => panic!("{other}"),
        };
        let mut disk = SimulatedDisk::new(granularity);
        let unit = |root, output, reads, follows| SimulatedUnit {
            root,
            output,
            reads,
            follows,
            started: std::time::UNIX_EPOCH,
            holds: String::new(),
        };
        let root = "/copy/dep/src/lib.rs";
        let units = match owner {
            "tested_package" => vec![
                unit(root, "/copy/target/libdep.rlib", true, false),
                unit(root, "/copy/target/dep-tests", true, false),
            ],
            "dependency" => vec![
                unit(root, "/copy/target/libdep.rlib", true, false),
                unit(
                    "/copy/app/src/lib.rs",
                    "/copy/target/app-tests",
                    false,
                    true,
                ),
            ],
            "second_unit_without_the_file" => {
                disk.without_the_file
                    .insert(PathBuf::from("/copy/target/libdep-plain.rlib"));
                vec![
                    unit(root, "/copy/target/libdep.rlib", true, false),
                    unit(root, "/copy/target/dep-tests", true, false),
                    unit(root, "/copy/target/libdep-plain.rlib", false, false),
                ]
            }
            "another_package" => vec![
                unit(root, "/copy/target/libdep.rlib", true, false),
                unit(
                    "/copy/other/src/lib.rs",
                    "/copy/target/other-tests",
                    true,
                    false,
                ),
            ],
            other => panic!("{other}"),
        };
        // Every target that compiles the file, of whatever package (`compiled_by`).
        let owners = if owner == "another_package" {
            BTreeSet::from([PathBuf::from(root), PathBuf::from("/copy/other/src/lib.rs")])
        } else {
            BTreeSet::from([PathBuf::from(root)])
        };
        let disk = disk;
        let cargo = SimulatedCargo {
            disk: &disk,
            file: Path::new("/copy/dep/src/math.rs"),
            text: RefCell::new("original".to_string()),
            units: RefCell::new(units),
            builds: std::cell::Cell::new(0),
            ahead: std::cell::Cell::new(if timestamps == "clock_set_back" {
                Duration::from_secs(100)
            } else {
                Duration::ZERO
            }),
            seen_until: std::cell::Cell::new(disk.now.get()),
        };
        let changed = ChangedSources::new(&disk);

        // The baseline: everything is compiled from the original.
        disk.touch(cargo.file, Duration::ZERO);
        cargo.build("built").unwrap();
        if timestamps == "never_advance" {
            disk.frozen.set(true);
        }
        if previous == "other_mutant" {
            // Another mutant was built and judged, and the original written back.
            cargo.write("another mutant", &changed, &owners);
            let _ = changed.build(true, |_| cargo.build("built")).unwrap();
            cargo.write("original", &changed, &owners);
        }
        cargo.ahead.set(Duration::ZERO);

        let text = if previous == "same_text" {
            "original"
        } else {
            "this mutant"
        };
        cargo.write(text, &changed, &owners);
        let before = cargo.builds.get();
        let result = changed.build(true, |_| cargo.build(outcome));
        let builds = cargo.builds.get() - before;

        // The first build compiles the mutant where the write could be made newer than
        // the last build; after a clock that was set back only the second one does;
        // where no time can be moved, none.
        let compiles_at = match (previous, timestamps) {
            ("same_text", _) | (_, "never_advance") => None,
            (_, "clock_set_back") => Some(2),
            _ => Some(1),
        };
        match (compiles_at, outcome) {
            (None, _) if previous == "same_text" => {
                assert_eq!(result.unwrap().0, SourceBuild::Built, "{line}");
                assert_eq!(builds, 1, "{line}");
            }
            (None, _) => {
                let SourceBuild::Failed(why) = result.unwrap().0 else {
                    panic!("{line}")
                };
                assert!(
                    why.contains("cargo reused an earlier compilation"),
                    "{line}: {why}"
                );
                assert_eq!(builds, 2, "{line}");
            }
            (Some(at), "built") => {
                assert_eq!(result.unwrap().0, SourceBuild::Built, "{line}");
                assert_eq!(builds, at, "{line}");
            }
            (Some(at), "refused") => {
                assert_eq!(result.unwrap().0, SourceBuild::Refused, "{line}");
                assert_eq!(builds, at, "{line}");
            }
            (Some(at), "failed") => {
                let SourceBuild::Failed(why) = result.unwrap().0 else {
                    panic!("{line}")
                };
                assert!(!why.contains("cargo reused"), "{line}: {why}");
                assert_eq!(builds, at, "{line}");
            }
            // A build that did not end says nothing about the tests: not evaluated, as
            // a build that failed, and never a verdict.
            (Some(at), "timed_out") => {
                let (built, output) = result.unwrap();
                let SourceBuild::Failed(why) = built else {
                    panic!("{line}: {built:?}")
                };
                assert!(why.contains("stopped after its limit"), "{line}: {why}");
                assert!(output.is_none(), "{line}");
                assert_eq!(builds, at, "{line}");
            }
            other => panic!("{other:?}"),
        }
        // The invariant: a build that counts holds the written text in every unit that
        // reads the file. (Checked on a fresh run of the same build, so that it also
        // holds for the rows whose compiler refused.)
        if let Ok((SourceBuild::Built, _)) = changed.build(true, |_| cargo.build("built")) {
            for unit in cargo.units.borrow().iter().filter(|unit| unit.reads) {
                assert_eq!(unit.holds, text, "{line}: {}", unit.output);
            }
        } else {
            assert_eq!(timestamps, "never_advance", "{line}");
            assert_ne!(previous, "same_text", "{line}");
        }
    }
    assert_eq!(rows, 32);
}

#[test]
fn the_limit_of_a_mutant_build_follows_the_longest_build_that_compiled_the_crate() {
    // Nothing known (the baseline build may have been answered from the cache): the
    // default limit of the baseline's tests.
    assert_eq!(mutant_build_limit(None), DEFAULT_BASELINE_TIMEOUT);
    // Never less than two minutes, and ten times the longest build.
    assert_eq!(
        mutant_build_limit(Some(Duration::from_millis(300))),
        Duration::from_secs(120)
    );
    assert_eq!(
        mutant_build_limit(Some(Duration::from_secs(12))),
        Duration::from_secs(120)
    );
    assert_eq!(
        mutant_build_limit(Some(Duration::from_secs(13))),
        Duration::from_secs(130)
    );
    assert_eq!(mutant_build_limit(Some(Duration::MAX)), Duration::MAX);

    let disk = SimulatedDisk::new(Duration::from_nanos(1));
    let changed = ChangedSources::new(&disk);
    let root = Path::new("/copy/src/lib.rs");
    assert_eq!(changed.build_limit(), DEFAULT_BASELINE_TIMEOUT);
    // A build that reused the crate says nothing about how long compiling it takes,
    // and neither does the compilation of another crate.
    changed.timed(
        &artifact_line("/copy/src/lib.rs", "/copy/target/libdemo.rlib", true, false),
        root,
        Duration::from_secs(40),
    );
    changed.timed(
        &artifact_line("/copy/other.rs", "/copy/target/libother.rlib", false, false),
        root,
        Duration::from_secs(40),
    );
    assert_eq!(changed.build_limit(), DEFAULT_BASELINE_TIMEOUT);
    let compiled = artifact_line(
        "/copy/src/lib.rs",
        "/copy/target/libdemo.rlib",
        false,
        false,
    );
    changed.timed(&compiled, root, Duration::from_secs(40));
    assert_eq!(changed.build_limit(), Duration::from_secs(400));
    // The longest counts: a quicker build afterwards does not tighten the limit.
    changed.timed(&compiled, root, Duration::from_secs(20));
    assert_eq!(changed.build_limit(), Duration::from_secs(400));
    changed.timed(&compiled, root, Duration::from_secs(50));
    assert_eq!(changed.build_limit(), Duration::from_secs(500));
}

/// A build whose output a helper kept open past the grace is no build of the mutant:
/// it is counted as failed (never a reason to end the campaign).
#[test]
fn a_build_whose_output_was_kept_open_is_a_failed_build() {
    let disk = SimulatedDisk::new(Duration::from_nanos(1));
    let changed = ChangedSources::new(&disk);
    let (built, output) = changed
        .build(true, |_| {
            Err(OutputKeptOpen(kept_open("cargo test --no-run", "partial line")).into())
        })
        .unwrap();
    assert!(output.is_none());
    assert!(
        matches!(&built, SourceBuild::Failed(why) if why.contains("kept its output open") && why.contains("partial line")),
        "{built:?}"
    );
    // Any other error still ends the campaign.
    assert!(
        changed
            .build(true, |_| Err(anyhow::anyhow!("other")))
            .is_err()
    );
}

/// A wrapper of cargo can close its output and still wait for a compiler that hangs: the
/// limit holds until the build has ended, not until its output has.
#[cfg(unix)]
#[test]
fn a_build_that_closes_its_output_is_still_stopped_at_its_limit() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "exec >&- 2>&-; sleep 20"]);
    let started = Instant::now();
    let err = run_cargo_with_progress_interval(
        &mut cmd,
        false,
        Duration::from_secs(60),
        Some(Duration::from_millis(300)),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(
        build_timed_out(&err),
        Some(BuildTimedOut(Duration::from_millis(300)))
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "stopped at the limit, not at the end of the command: {:?}",
        started.elapsed()
    );
}

/// A process that cargo started in a group of its own can keep cargo's output open after
/// cargo's group was stopped, or after cargo ended: the build ends all the same, a
/// moment later, and output that never ended makes it fail.
#[cfg(unix)]
#[test]
fn a_build_whose_output_a_helper_keeps_open_still_ends() {
    // Stopped at its limit while a helper of another group has its output.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "set -m; sleep 20 & sleep 60"]);
    let started = Instant::now();
    let err = run_cargo_with_progress_interval(
        &mut cmd,
        false,
        Duration::from_secs(60),
        Some(Duration::from_millis(300)),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(
        build_timed_out(&err),
        Some(BuildTimedOut(Duration::from_millis(300)))
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );

    // Ended by itself, the helper still writing nothing to the output it has.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo built; set -m; sleep 20 & exit 0"]);
    let started = Instant::now();
    let err =
        run_cargo_with_progress_interval(&mut cmd, false, Duration::from_secs(60), None, |_| {})
            .unwrap_err();
    assert!(
        format!("{err:#}").contains("kept its output open"),
        "{err:#}"
    );
    assert!(build_timed_out(&err).is_none());
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
}

/// The same for the short commands whose output is read whole (`cargo metadata`, a
/// listing of tests).
#[cfg(unix)]
#[test]
fn a_command_whose_output_a_helper_keeps_open_still_ends() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo listed; set -m; sleep 20 & exit 0"]);
    let started = Instant::now();
    let err = output_interruptible(&mut cmd).unwrap_err();
    assert!(
        format!("{err:#}").contains("kept its output open"),
        "{err:#}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );

    // One that does not end is stopped at its limit, where it has one, with what it started.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo listed; sleep 60 & wait"]);
    let started = Instant::now();
    let err = output_within(&mut cmd, Some(Duration::from_millis(300))).unwrap_err();
    assert!(
        format!("{err:#}").contains("did not end within 0.3s"),
        "{err:#}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    // A command whose output ends with it is read whole.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo listed; echo said >&2"]);
    let output = output_interruptible(&mut cmd).unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"listed\n");
    assert_eq!(output.stderr, b"said\n");
}

/// tests/data/outliving_output.pict.tsv (formal/pict/outliving_output.pict): whatever a
/// helper the command started does with its output, the command ends within the grace
/// after its own process; it fails if the output did not end, and keeps all it was
/// told when it did.
#[cfg(unix)]
#[test]
fn a_command_ends_with_its_process_whatever_a_helper_does_with_its_output() {
    let table = include_str!("../../tests/data/outliving_output.pict.tsv");
    let rows: Vec<Vec<String>> = table
        .lines()
        .skip(1)
        .map(|line| line.split('\t').map(str::to_owned).collect())
        .collect();
    assert_eq!(rows.len(), 7);
    let runs: Vec<_> = rows
        .into_iter()
        .map(|cells| {
            std::thread::spawn(move || {
                let [path, end, helper, volume] = &cells[..] else {
                    panic!("{cells:?}")
                };
                let said = match volume.as_str() {
                    "small" => "echo said >&2",
                    "over_pipe" => "head -c 200000 /dev/zero | tr '\\0' x >&2",
                    other => panic!("{other}"),
                };
                let helper_script = match helper.as_str() {
                    "none" => "",
                    "holds_stdout" => "set -m; sleep 20 2>/dev/null & ",
                    "holds_stderr" => "set -m; sleep 20 >/dev/null & ",
                    other => panic!("{other}"),
                };
                let ending = match end.as_str() {
                    "exits" => "exit 0",
                    "limit" => "sleep 60",
                    other => panic!("{other}"),
                };
                let script = format!("echo out; {said}; {helper_script}{ending}");
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", &script]);
                let started = Instant::now();
                let result = match path.as_str() {
                    "build" => run_cargo_with_progress_interval(
                        &mut cmd,
                        false,
                        Duration::from_secs(60),
                        Some(Duration::from_millis(500)),
                        |_| {},
                    ),
                    "output" => output_interruptible(&mut cmd),
                    other => panic!("{other}"),
                };
                let took = started.elapsed();
                assert!(took < Duration::from_secs(15), "{cells:?}: {took:?}");
                match (end.as_str(), helper.as_str(), result) {
                    ("limit", _, Err(err)) => assert_eq!(
                        build_timed_out(&err),
                        Some(BuildTimedOut(Duration::from_millis(500))),
                        "{cells:?}: {err:#}"
                    ),
                    ("exits", "none", Ok(output)) => {
                        assert!(output.status.success(), "{cells:?}");
                        assert_eq!(output.stdout, b"out\n", "{cells:?}");
                        let expected = if volume == "small" { 5 } else { 200_000 };
                        assert_eq!(output.stderr.len(), expected, "{cells:?}");
                    }
                    ("exits", _, Err(err)) => {
                        assert!(
                            format!("{err:#}").contains("kept its output open"),
                            "{cells:?}: {err:#}"
                        );
                        assert!(build_timed_out(&err).is_none(), "{cells:?}");
                    }
                    (_, _, result) => panic!("{cells:?}: {:?}", result.map(|o| o.status)),
                }
            })
        })
        .collect();
    for run in runs {
        run.join().unwrap();
    }
}

/// What a pipe says is taken a bounded amount at a time, so that the loop that reads it
/// also watches the command; and a line that is not ended yet is taken all the same.
#[cfg(unix)]
#[test]
fn a_pipe_is_read_a_bounded_amount_at_a_time_and_to_its_last_byte() {
    // Plenty, all at once.
    let plenty = std::io::Cursor::new(vec![b'x'; 64 << 20]);
    let mut reader = super::runner::PipeReader::spawn(Some(plenty));
    std::thread::sleep(Duration::from_millis(500));
    reader.receive(Duration::from_secs(1), |_| {}).unwrap();
    assert!(
        reader.bytes.len() <= super::runner::PipeReader::MOST_AT_ONCE,
        "{} bytes at once",
        reader.bytes.len()
    );
    assert!(!reader.ended);

    // A line that is not ended, from a pipe that is still open.
    let mut child = Command::new("/bin/sh")
        .args(["-c", "printf 'one\\npartial'; sleep 5"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = super::runner::PipeReader::spawn(child.stdout.take());
    let mut lines = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        reader
            .receive(Duration::from_millis(50), |line| lines.push(line.to_vec()))
            .unwrap();
    }
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(reader.bytes, b"one\npartial");
    assert_eq!(lines, [b"one\n".to_vec()]);
    // And at the end, the last line is a line.
    let mut reader = super::runner::PipeReader::spawn(Some(std::io::Cursor::new(b"a\nb".to_vec())));
    let mut lines = Vec::new();
    while !reader.ended {
        reader
            .receive(Duration::from_millis(50), |line| lines.push(line.to_vec()))
            .unwrap();
    }
    assert_eq!(lines, [b"a\n".to_vec(), b"b".to_vec()]);
}

/// A long line without its end is searched for the end once per byte, not once per
/// chunk over all of it.
#[test]
fn a_long_unended_line_is_scanned_once() {
    let long = std::io::Cursor::new(vec![b'x'; 8 << 20]);
    let mut reader = super::runner::PipeReader::spawn(Some(long));
    while !reader.ended {
        reader.receive(Duration::from_millis(50), |_| {}).unwrap();
    }
    assert_eq!(reader.bytes.len(), 8 << 20);
    assert!(
        reader.scanned <= reader.bytes.len(),
        "{} bytes scanned for {}",
        reader.scanned,
        reader.bytes.len()
    );
}

/// A mutant can make the compiler itself loop; cargo and all it started are stopped.
#[cfg(unix)]
#[test]
fn a_build_that_exceeds_its_limit_is_stopped_with_everything_it_started() {
    let dir = scratch("build-limit");
    let report = dir.join("grandchild.pid");
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!("sleep 60 & echo $! > '{}'; wait", report.display()));
    let started = Instant::now();
    let err = run_cargo_with_progress_interval(
        &mut cmd,
        false,
        Duration::from_secs(60),
        Some(Duration::from_millis(300)),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(
        build_timed_out(&err),
        Some(BuildTimedOut(Duration::from_millis(300)))
    );
    assert!(!crate::interrupt::is_interrupted_err(&err));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "stopped at the limit, not at the end of the command"
    );
    let grandchild: i32 = fs::read_to_string(&report).unwrap().trim().parse().unwrap();
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    let gone = Instant::now();
    // SAFETY: signal 0 only asks whether the process is there.
    while unsafe { kill(grandchild, 0) } == 0 && gone.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(
        unsafe { kill(grandchild, 0) },
        0,
        "what the build started outlived it"
    );

    // Within its limit a build is what it was without one.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo done"]);
    let output = run_cargo_with_progress_interval(
        &mut cmd,
        false,
        Duration::from_secs(60),
        Some(Duration::from_secs(60)),
        |_| {},
    )
    .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"done\n");
    assert!(build_timed_out(&anyhow!("another error")).is_none());
    let _ = fs::remove_dir_all(&dir);
}

/// A file that two detectors name (changed before and after the run read the changes,
/// and led to by nothing) is one change not evaluated, named and counted once.
#[test]
fn a_change_named_by_two_detectors_is_one_change_not_evaluated() {
    let change = |path: &str, why: &str| UnevaluatedChange {
        path: path.to_string(),
        why: why.to_string(),
    };
    let changes = distinct_changes(vec![
        change("src/orphan.rs", "no module declaration leads to it"),
        change("src/other.rs", "no module declaration leads to it"),
        change("src/orphan.rs", "edited after the run read what changed"),
    ]);
    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["src/orphan.rs", "src/other.rs"]);
    assert_eq!(changes[0].why, "no module declaration leads to it");
}

/// Rows generated by
/// `pict formal/pict/mutated-trace.pict /o:3 /e:formal/pict/mutated-trace.seed.tsv`.
#[test]
fn a_mutated_trace_is_compared_only_when_it_was_read_whole() {
    let table = include_str!("../../tests/data/mutated-trace.pict.tsv");
    // The baseline saw `t` run site 3; a trace of the mutant that has lost that line
    // would say that `t` no longer runs it.
    let baseline = Trace::parse("R\t3\tt\t1\nR\t4\tt\t1\n");
    assert!(!crate::propagation::changes(&baseline, &Trace::default(), None, 9).is_empty());
    let mut rows = 0;
    for line in table.lines().skip(1) {
        let [read, content, outcome] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("bad row: {line}");
        };
        let text = match content {
            "valid" => "R\t3\tt\t1\nR\t4\tt\t1\n",
            "empty" => "",
            "truncated_last_line" => "R\t3\tt\t1\nR\t4\tt",
            // `R 4 t 12` cut after its `1`: what is left parses.
            "unterminated_last_line" => "R\t3\tt\t1\nR\t4\tt\t1",
            "malformed_middle" => "R\t3\tt\t1\nR\tx\n",
            _ => panic!("{line}"),
        };
        let read_back = match read {
            "ok" => Ok(text.to_owned()),
            "not_found" => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            "unreadable" => Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            _ => panic!("{line}"),
        };
        let outcome = match outcome {
            "pass" => Outcome::Pass,
            "fail" => Outcome::Fail,
            "timeout" => Outcome::Timeout,
            "unable" => Outcome::Unable,
            _ => panic!("{line}"),
        };
        let compared = session::mutated_effects(outcome, read_back);
        let whole = read == "ok" && content == "valid";
        // How the run ended explains the trace, not the other way round.
        let missing = match outcome {
            Outcome::Fail => Some(report::EffectsMissing::TestFailed),
            Outcome::Timeout => Some(report::EffectsMissing::Timeout),
            Outcome::Unable | Outcome::ExternalKill => Some(report::EffectsMissing::Unable),
            Outcome::Pass => (!whole).then_some(report::EffectsMissing::IncompleteTrace),
        };
        assert_eq!(compared.as_ref().err(), missing.as_ref(), "{line}");
        if let Ok(mutated) = compared {
            assert!(
                crate::propagation::changes(&baseline, &mutated, None, 9).is_empty(),
                "{line}"
            );
        }
        rows += 1;
    }
    assert_eq!(rows, 60);
}

/// Rows generated by
/// `pict formal/pict/readonly-source.pict /o:3 /e:formal/pict/readonly-source.seed.tsv`.
#[cfg(unix)]
#[test]
fn a_read_only_source_is_instrumented_restored_and_touched_in_the_copy() {
    use std::os::unix::fs::PermissionsExt;
    let table = include_str!("../../tests/data/readonly-source.pict.tsv");
    let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let mut rows = 0;
    for (index, line) in table.lines().skip(1).enumerate() {
        let [mode, history, action] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("bad row: {line}");
        };
        let mode = u32::from_str_radix(mode, 8).unwrap();
        let dir = scratch(&format!("readonly-source-{index}"));
        let (workspace, work) = (dir.join("ws"), dir.join("work"));
        let root = work.join("src");
        let (user, copied) = (workspace.join("src/a.rs"), root.join("src/a.rs"));
        fs::write(&user, "user\n").unwrap();
        fs::set_permissions(&user, fs::Permissions::from_mode(mode)).unwrap();
        fs::create_dir_all(copied.parent().unwrap()).unwrap();
        match history {
            "fresh" => {}
            "kept" => {
                fs::write(&copied, "user\n").unwrap();
                fs::set_permissions(&copied, fs::Permissions::from_mode(mode)).unwrap();
            }
            "logged" => {
                fs::write(&copied, "instrumented\n").unwrap();
                fs::set_permissions(&copied, fs::Permissions::from_mode(mode)).unwrap();
                fs::write(work.join(WRITTEN_LOG), "src/a.rs\n").unwrap();
            }
            _ => panic!("{line}"),
        }
        let state = WorkCopy::open(&work, &root);
        sync_file(&user, &copied, &state).unwrap();
        match action {
            "instrument" => {
                state.write(&copied, "instrumented again\n").unwrap();
                assert_eq!(
                    fs::read_to_string(&copied).unwrap(),
                    "instrumented again\n",
                    "{line}"
                );
            }
            "restore" => {
                state.settle(&workspace).unwrap();
                assert_eq!(fs::read_to_string(&copied).unwrap(), "user\n", "{line}");
            }
            "touch" => {
                let floor = std::time::SystemTime::now() + Duration::from_secs(60);
                advance_past(&OnDisk { copy: &root }, &copied, floor).unwrap();
                assert!(fs::metadata(&copied).unwrap().modified().unwrap() > floor);
            }
            _ => panic!("{line}"),
        }
        // The copy has the user's permissions (a test may look at them), and the write
        // bit for its owner where the run wrote it.
        let expected = if action == "instrument" {
            mode | 0o200
        } else {
            mode
        };
        assert_eq!(mode_of(&copied), expected, "{line}");
        state.write(&copied, "written later\n").unwrap();
        // The user's file is left as it was.
        assert_eq!(mode_of(&user), mode, "{line}");
        assert_eq!(fs::read_to_string(&user).unwrap(), "user\n", "{line}");
        fs::set_permissions(&user, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        rows += 1;
    }
    assert_eq!(rows, 27);
}

#[test]
fn a_command_in_the_copy_runs_without_the_users_values_of_protocol_variables() {
    let names = [
        "TMT_TRACE",
        "TMT_MUTANT",
        "SHLVL",
        "PATH",
        "TMT_LEAVE_PROCESSES",
    ];
    let mut command = Command::new("cargo");
    command.env("TMT_MUTANT", "3:x");
    workcopy::remove_protocol(&mut command, names.map(std::ffi::OsString::from));
    let envs: BTreeMap<_, _> = command
        .get_envs()
        .map(|(name, value)| {
            (
                name.to_str().unwrap().to_owned(),
                value.map(|v| v.to_owned()),
            )
        })
        .collect();
    assert_eq!(envs.get("TMT_TRACE"), Some(&None));
    // Given to the command by cargo-tmt itself: kept.
    assert_eq!(envs.get("TMT_MUTANT"), Some(&Some("3:x".into())));
    // The user's variables are left as the user has them.
    assert_eq!(envs.get("SHLVL"), None);
    assert_eq!(envs.get("PATH"), None);
    assert_eq!(envs.get("TMT_LEAVE_PROCESSES"), None);
}

/// A copy that is another name of the user's file (a hard link, as a cache restored with
/// links leaves it) is never written through.
#[cfg(unix)]
#[test]
fn a_hard_link_to_the_users_file_is_replaced_before_the_copy_is_written() {
    use std::os::unix::fs::PermissionsExt;
    for earlier in [false, true] {
        let dir = scratch(&format!("hard-linked-copy-{earlier}"));
        let (workspace, work) = (dir.join("ws"), dir.join("work"));
        let root = work.join("src");
        let (user, copied) = (workspace.join("src/a.rs"), root.join("src/a.rs"));
        fs::write(&user, "user\n").unwrap();
        fs::set_permissions(&user, fs::Permissions::from_mode(0o444)).unwrap();
        fs::create_dir_all(copied.parent().unwrap()).unwrap();
        fs::hard_link(&user, &copied).unwrap();
        if earlier {
            fs::write(work.join(WRITTEN_LOG), "src/a.rs\n").unwrap();
        }
        let state = WorkCopy::open(&work, &root);
        sync_file(&user, &copied, &state).unwrap();
        state.write(&copied, "instrumented\n").unwrap();
        assert_eq!(fs::read_to_string(&copied).unwrap(), "instrumented\n");
        assert_eq!(
            fs::read_to_string(&user).unwrap(),
            "user\n",
            "earlier={earlier}"
        );
        assert_eq!(
            fs::metadata(&user).unwrap().permissions().mode() & 0o777,
            0o444,
            "earlier={earlier}"
        );
        fs::set_permissions(&user, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_component_of_a_compound_mutant_that_times_out_alone_is_found_out() {
    // What the suite made of one component alone (`None`: it did not build).
    let cases = [
        (Some(Outcome::Fail), Component::FoundOut),
        (Some(Outcome::Timeout), Component::FoundOut),
        (Some(Outcome::Unable), Component::Unable(Outcome::Unable)),
        (
            Some(Outcome::ExternalKill),
            Component::Unable(Outcome::ExternalKill),
        ),
        (Some(Outcome::Pass), Component::SurvivesAlone),
        (None, Component::SurvivesAlone),
    ];
    for (outcome, expected) in cases {
        assert_eq!(compound_component(outcome), expected, "{outcome:?}");
    }
}

/// A refusal that rests only on errors without a rustc code (what a proc macro reports
/// through `compile_error!`, a failure of a database it reaches included) is taken only
/// when the code without the change builds and the change is refused the same way once
/// more. Over the pairwise table PICT generated (formal/pict/refusal_confirm.pict).
/// A macro that fails for its environment may leave errors with a code behind it (a name
/// it did not define): one error without a code among those at the workspace's code is
/// enough for the refusal to be confirmed, and it is what the confirmation goes by.
#[cfg(unix)]
#[test]
fn a_refusal_with_one_error_without_a_code_is_still_confirmed() {
    let error = |code: Option<&str>, message: &str| {
        serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error",
                "code": code.map(|code| serde_json::json!({"code": code, "explanation": null})),
                "message": message,
                "rendered": format!("error: {message}"),
                "spans": [{"file_name": "src/lib.rs", "byte_start": 4, "line_start": 1, "is_primary": true, "expansion": null}],
                "children": [],
            }
        })
        .to_string()
    };
    let outage = error(None, "error communicating with database");
    let follows = error(Some("E0425"), "cannot find value `row` in this scope");
    let key = |message: &str| ("src/lib.rs".to_string(), message.to_string());
    assert_eq!(
        uncoded_refusal(&build_output(101, format!("{outage}\n{follows}")), None),
        Some(BTreeSet::from([key("error communicating with database")]))
    );
    assert_eq!(
        uncoded_refusal(&build_output(101, outage), None),
        Some(BTreeSet::from([key("error communicating with database")]))
    );
    assert_eq!(uncoded_refusal(&build_output(101, follows), None), None);
    assert_eq!(uncoded_refusal(&build_output(0, String::new()), None), None);
}

/// A macro that could not reach what it needs says so (an error of the system), and the
/// code that wanted what it did not generate is refused with an ordinary code: the
/// build failed for the machine, and the mutant is not one the compiler refused.
#[cfg(unix)]
#[test]
fn a_failure_of_the_machine_among_the_errors_is_no_refusal() {
    let error = |code: Option<&str>, message: &str| {
        serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error",
                "code": code.map(|code| serde_json::json!({"code": code, "explanation": null})),
                "message": message,
                "rendered": format!("error: {message}"),
                "spans": [{"file_name": "src/lib.rs", "byte_start": 4, "line_start": 1, "is_primary": true, "expansion": null}],
                "children": [],
            }
        })
        .to_string()
    };
    let outage = error(None, "Connection refused (os error 111)");
    let follows = error(
        Some("E0277"),
        "the trait bound `Row: FromRow` is not satisfied",
    );
    assert_ne!(
        source_build(&build_output(101, format!("{outage}\n{follows}")), None),
        SourceBuild::Refused
    );
    assert_eq!(
        uncoded_refusal(&build_output(101, format!("{outage}\n{follows}")), None),
        None
    );
    assert_eq!(
        source_build(&build_output(101, follows), None),
        SourceBuild::Refused
    );
}

#[cfg(unix)]
#[test]
fn a_refusal_without_a_code_counts_only_when_the_code_without_the_change_builds() {
    // An error at `src/lib.rs`, with a code or none, from a macro's expansion or not.
    let refused = |code: Option<&str>, message: &str, origin: &str| {
        let expansion = match origin {
            "proc_macro_call_site" => serde_json::json!({"macro_decl_name": "db::query!"}),
            "macro_rules" => serde_json::json!({"macro_decl_name": "check!"}),
            _ => serde_json::Value::Null,
        };
        let stdout = serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "level": "error",
                "code": code.map(|code| serde_json::json!({"code": code, "explanation": null})),
                "message": message,
                "rendered": format!("error: {message}"),
                "spans": [{"file_name": "src/lib.rs", "byte_start": 4, "line_start": 1, "is_primary": true, "expansion": expansion}],
                "children": [],
            }
        })
        .to_string();
        build_output(101, stdout)
    };
    let built = || build_output(0, String::new());
    let killed = || {
        use std::os::unix::process::ExitStatusExt as _;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(9),
            stdout: Vec::new(),
            stderr: b"killed".to_vec(),
        }
    };
    let said = "error communicating with database: too many clients";
    let disk = SimulatedDisk::new(Duration::from_secs(1));
    // Runs one judgement over the builds in turn; says what it came to, how many builds
    // it ran, and how often it wrote the code without the change and with it.
    let judge = |changed: &ChangedSources<'_>, builds: Vec<std::process::Output>| {
        let mut builds = builds.into_iter();
        let mut ran = 0;
        let (mut without, mut with) = (0, 0);
        let (judged, _) = changed
            .build_confirming(
                true,
                |_| {
                    ran += 1;
                    Ok(builds.next().expect("no more builds than were given"))
                },
                &mut || {
                    without += 1;
                    Ok(())
                },
                &mut || {
                    with += 1;
                    Ok(())
                },
                &mut None,
            )
            .unwrap();
        (judged, ran, without, with)
    };
    let mut rows = include_str!("../../tests/data/refusal_confirm.pict.tsv").lines();
    assert_eq!(rows.next(), Some("Code\tOrigin\tUnchanged\tAgain\tCache"));
    let mut count = 0;
    for row in rows {
        count += 1;
        let [code, origin, unchanged, again, cache]: [&str; 5] =
            row.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let code = (code == "coded").then_some("E0308");
        let changed = ChangedSources::new(&disk).within(Path::new("/work/src"));
        // What an earlier confirmation of the same error established.
        match cache {
            "change" => {
                let earlier = judge(
                    &changed,
                    vec![
                        refused(None, said, origin),
                        built(),
                        refused(None, said, origin),
                    ],
                );
                assert_eq!(earlier.0, SourceBuild::Refused, "{row}");
            }
            "environment" => {
                let earlier = judge(
                    &changed,
                    vec![refused(None, said, origin), refused(None, said, origin)],
                );
                assert!(matches!(earlier.0, SourceBuild::Failed(_)), "{row}");
            }
            _ => {}
        }
        let unchanged_build = match unchanged {
            "built" => built(),
            "same_error" => refused(None, said, origin),
            _ => killed(),
        };
        let again_build = match again {
            "same_refusal" => refused(code, said, origin),
            "built" => built(),
            "other_uncoded_refusal" => refused(None, "expected `;`", origin),
            "coded_refusal" => refused(Some("E0308"), "mismatched types", origin),
            _ => killed(),
        };
        let (judged, ran, without, with) = judge(
            &changed,
            vec![refused(code, said, origin), unchanged_build, again_build],
        );
        // What the rule says.
        let (expected, builds) = match (code, cache, unchanged, again) {
            (Some(_), ..) => ("refused", 1),
            // An error once confirmed to be the change's is confirmed again: a failure
            // outside the build with the same words must not ride on it.
            (None, "environment", ..) => ("failed", 1),
            (None, _, "built", "same_refusal" | "coded_refusal") => ("refused", 3),
            (None, _, "built", "built") => ("built", 3),
            (None, _, "built", _) => ("failed", 3),
            (None, ..) => ("failed", 2),
        };
        let what = match &judged {
            SourceBuild::Built => "built",
            SourceBuild::Refused => "refused",
            SourceBuild::Failed(_) => "failed",
        };
        assert_eq!((what, ran), (expected, builds), "{row}: {judged:?}");
        assert_eq!(without, usize::from(builds > 1), "{row}");
        assert_eq!(with, usize::from(builds > 2), "{row}");
        if let SourceBuild::Failed(why) = &judged
            && builds == 2
            && unchanged == "same_error"
        {
            assert!(why.contains(said), "{row}: {why}");
        }
        // The same error again is not confirmed again once the code without the change
        // gave it: it is what the build depends on. Anything else teaches nothing.
        let known = match (cache, code, unchanged) {
            ("environment", ..) | (_, None, "same_error") => Some("failed"),
            _ => None,
        };
        let next = judge(
            &changed,
            vec![
                refused(None, said, origin),
                built(),
                refused(None, said, origin),
            ],
        );
        match known {
            Some(_) => assert!(
                matches!(next.0, SourceBuild::Failed(_)) && next.1 == 1,
                "{row}"
            ),
            None => assert_eq!((next.0, next.1), (SourceBuild::Refused, 3), "{row}"),
        }
    }
    assert!(count >= 15, "{count} rows");
}

#[test]
fn the_check_of_the_tests_as_they_were_says_why_it_skips_the_weakened_test_checks() {
    use report::WeakenedSkipReason as Skip;
    let failed = || EarlierPrecheck::BuildFailed("killed".to_string());
    // (what the check came to, production code changed, the reason, the start of the note)
    let cases = [
        (
            failed(),
            true,
            Some(Skip::PreviousTestsUnable),
            "no binary of the tests as they were",
        ),
        (
            failed(),
            false,
            Some(Skip::PreviousTestsUnable),
            "no binary of the tests as they were",
        ),
        (
            EarlierPrecheck::Refused,
            true,
            Some(Skip::IncompatiblePreviousTests),
            "the tests as they were do not build",
        ),
        (
            EarlierPrecheck::Refused,
            false,
            Some(Skip::PreviousTestsFailed),
            "the tests as they were do not build",
        ),
        (
            EarlierPrecheck::NoneSelected,
            true,
            Some(Skip::NoMatchingPreviousTests),
            "no earlier tests matched",
        ),
        (
            EarlierPrecheck::NoneSelected,
            false,
            Some(Skip::NoMatchingPreviousTests),
            "no earlier tests matched",
        ),
        (
            EarlierPrecheck::Ran(Outcome::Fail),
            true,
            Some(Skip::IncompatiblePreviousTests),
            "the tests as they were fail",
        ),
        (
            EarlierPrecheck::Ran(Outcome::Fail),
            false,
            Some(Skip::PreviousTestsFailed),
            "the tests as they were fail",
        ),
        (
            EarlierPrecheck::Ran(Outcome::Timeout),
            true,
            Some(Skip::PreviousTestsTimedOut),
            "the tests as they were fail",
        ),
        (
            EarlierPrecheck::Ran(Outcome::Timeout),
            false,
            Some(Skip::PreviousTestsTimedOut),
            "the tests as they were fail",
        ),
        (
            EarlierPrecheck::Ran(Outcome::Unable),
            true,
            Some(Skip::PreviousTestsUnable),
            "the tests as they were fail",
        ),
        (
            EarlierPrecheck::Ran(Outcome::Unable),
            false,
            Some(Skip::PreviousTestsUnable),
            "the tests as they were fail",
        ),
        (
            EarlierPrecheck::Ran(Outcome::ExternalKill),
            true,
            Some(Skip::PreviousTestsUnable),
            "the tests as they were fail",
        ),
        (EarlierPrecheck::Ran(Outcome::Pass), true, None, ""),
        (EarlierPrecheck::Ran(Outcome::Pass), false, None, ""),
    ];
    for (precheck, production, reason, note) in cases {
        let skipped = earlier_skip(&precheck, production);
        assert_eq!(
            skipped.as_ref().map(|(reason, _)| *reason),
            reason,
            "{precheck:?} {production}"
        );
        if let Some((_, said)) = &skipped {
            assert!(said.starts_with(note), "{precheck:?}: {said}");
            assert!(
                said.ends_with("skipping weakened-test checks") || said.ends_with(": killed"),
                "{said}"
            );
        }
    }
}

#[test]
fn review_explicit_package_name_overrides_directory() {
    let id = "path+file:///w/core#client@0.1.0";
    assert!(!is_package(id, "core"));
    assert!(is_package(id, "client"));
    let line = format!(
        r#"{{"reason":"compiler-artifact","package_id":"{id}","target":{{"name":"demo","kind":["test"]}},"profile":{{"test":true}},"executable":"/w/demo"}}"#
    );
    for packages in [["core", "client"], ["client", "core"]] {
        assert_eq!(
            parse_build_output(&line, &packages).test_binaries[0].2,
            "client"
        );
    }
}

#[test]
fn concurrent_baselines_budget_for_both_phases() {
    for row in include_str!("../../tests/data/thread-budget.pict.tsv")
        .lines()
        .skip(1)
    {
        let [cores, baseline, mutants]: [usize; 3] = row
            .split('\t')
            .map(|v| v.parse().unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let expected = if baseline == 1 {
            None
        } else {
            Some(test_threads(cores, baseline).min(test_threads(cores, mutants)))
        };
        assert_eq!(
            baseline_thread_count(cores, baseline, mutants),
            expected,
            "{row}"
        );
    }
    assert_eq!(baseline_thread_count(16, 1, 8), None);
    assert_eq!(baseline_thread_count(16, 2, 8), Some(2));
    assert_eq!(baseline_thread_count(16, 4, 2), Some(4));
    assert_eq!(baseline_thread_count(16, 2, 2), Some(8));
    assert_eq!(baseline_thread_count(1, 2, 1), Some(2));
}

#[test]
fn checkpoint_inputs_include_effective_edition_and_features() {
    let parse = |edition: &str, feature: &str| {
        let msg = serde_json::json!({
            "reason": "compiler-artifact", "filenames": ["/out/libhelper.rlib"],
            "target": {"name": "helper", "kind": ["lib"], "src_path": "/external/lib.rs", "edition": edition},
            "features": [feature]
        });
        parse_build_output(&msg.to_string(), &[]).compile_settings
    };
    let base = parse("2018", "default");
    assert_ne!(base, parse("2021", "default"));
    assert_ne!(base, parse("2018", "strict"));
}

#[test]
fn skipped_match_probes_name_their_edits() {
    let src = "fn f(value:Option<u8>, flag:bool) -> bool { match value { Some(n) if flag || n != 0 => true, _ => false } }";
    let found = instrument::discover(src, 0).unwrap();
    let mut saw_guard = false;
    for site in found.sites {
        let detail = skipped_probe_diagnostic(&site, Some("error[E0308]")).unwrap();
        assert!(detail.contains("error[E0308]"));
        if matches!(site.kind, SiteKind::Guard { .. }) {
            saw_guard = true;
            assert!(detail.contains("guard -> `true`"), "{detail}");
        }
        if matches!(site.kind, SiteKind::Arm { .. }) {
            assert!(
                if matches!(
                    site.kind,
                    SiteKind::Arm {
                        guard: instrument::ArmGuard::Existing(..),
                        ..
                    }
                ) {
                    detail.contains("guard -> `false`")
                } else {
                    detail.contains("remove arm")
                },
                "{detail}"
            );
        }
    }
    assert!(saw_guard);
}

fn packages_of(json: serde_json::Value) -> Vec<Package> {
    serde_json::from_value(json).unwrap()
}

fn named_package(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name, "version": "1.2.0", "features": {},
        "manifest_path": format!("/w/{name}/Cargo.toml"), "targets": [],
    })
}

#[test]
fn a_package_that_is_not_there_is_answered_with_the_nearest_names() {
    let packages = packages_of(serde_json::json!([
        named_package("percent-encoding"),
        named_package("url"),
        named_package("url_debug_tests"),
        named_package("form_urlencoded"),
        named_package("data-url"),
        named_package("data-uri"),
    ]));
    for (spec, hint) in [
        ("percent_encoding", "did you mean `percent-encoding`?"),
        ("Percent-Encoding", "did you mean `percent-encoding`?"),
        ("percent_encoding@1.2.0", "did you mean `percent-encoding`?"),
        ("url@3.0.0", "did you mean `url@1.2.0`?"),
        ("ulr_debug_tests", "did you mean `url_debug_tests`?"),
        ("form-urlencode", "did you mean `form_urlencoded`?"),
        ("data-urx", "did you mean `data-url` or `data-uri`?"),
        (
            "idna",
            "the packages of the workspace: percent-encoding, url, ",
        ),
        // One edit is as much as so short a name bears.
        ("uri", "did you mean `url`?"),
        ("uxx", "the packages of the workspace: "),
    ] {
        let said = no_such_package(&packages, spec);
        assert!(
            said.starts_with(&format!("no package `{spec}` in the workspace (")),
            "{said}"
        );
        assert!(said.contains(hint), "{spec}: {said}");
    }
    assert!(!no_such_package(&packages, "a\u{1b}[31m\nb").contains(['\u{1b}', '\n']));
}

#[test]
fn a_long_list_of_names_is_cut() {
    let names: Vec<String> = (0..22).map(|n| format!("m{n}")).collect();
    let of = |count: usize| listed(names[..count].iter().map(String::as_str));
    assert_eq!(of(2), "m0, m1");
    assert!(of(20).ends_with(", m19"));
    assert!(of(21).ends_with(", m19 and 1 more"));
    assert!(of(22).ends_with(", m19 and 2 more"));
}

#[test]
fn only_ways_that_would_run_tests_are_offered() {
    let target = |kind: &str, test: bool, doctest: bool| {
        serde_json::json!({
            "name": "t", "kind": [kind], "src_path": "/w/x.rs", "test": test, "doctest": doctest,
        })
    };
    let member = |name: &str, targets: serde_json::Value, needs: &[&str]| {
        let mut package = named_package(name);
        package["targets"] = targets;
        package["dependencies"] = needs
            .iter()
            .map(|n| serde_json::json!({ "name": n, "path": format!("/w/{n}") }))
            .collect();
        package
    };
    let packages = packages_of(serde_json::json!([
        member(
            "documented",
            serde_json::json!([target("lib", false, true)]),
            &[]
        ),
        member(
            "program",
            serde_json::json!([target("bin", false, false)]),
            &[]
        ),
        member(
            "user",
            serde_json::json!([target("lib", true, true)]),
            &["documented"]
        ),
        member(
            "untested",
            serde_json::json!([target("lib", false, false)]),
            &["program"]
        ),
    ]));
    let said = |index: usize, doc, dependents| {
        no_test_binaries(&packages[index], &packages, doc, dependents)
    };
    let both = said(0, false, false);
    assert!(
        both.contains("`--doc`") && both.contains("`--dependents`"),
        "{both}"
    );
    assert!(
        both.starts_with("`documented` has no test binaries; pass "),
        "{both}"
    );
    assert!(both.ends_with("(user)"), "{both}");
    assert!(!said(0, true, false).contains("`--doc`"));
    assert!(!said(0, false, true).contains("`--dependents`"));
    assert_eq!(said(0, true, true), "`documented` has no test binaries");
    // No documentation tests, and what depends on it has no tests either.
    assert_eq!(said(1, false, false), "`program` has no test binaries");
}

#[test]
fn flags_that_decide_about_debug_assertions_are_seen() {
    for flags in [
        "-C debug-assertions=off",
        "-Cdebug-assertions",
        "--cfg debug_assertions",
        "-Copt-level=3",
        "-O",
        "-C\u{1f}opt-level=1",
    ] {
        assert!(names_debug_assertions(flags), "{flags}");
    }
    for flags in [
        "",
        "-D warnings",
        "-C target-cpu=native",
        "--cfg tokio_unstable",
    ] {
        assert!(!names_debug_assertions(flags), "{flags}");
    }
    let dir = scratch("config-assertions");
    let home = dir.join("home");
    fs::create_dir_all(&home).unwrap();
    for (config, expected) in [
        ("[build]\nrustflags = [\"-Cdebug-assertions=no\"]\n", true),
        // The profile, which cargo reports.
        (
            "[profile.dev]\ndebug-assertions = false\nopt-level = 1\n",
            false,
        ),
        ("[build]\nrustflags = [\"-Dwarnings\"]\n", false),
        (
            "[build]\nrustflags = [\"-Cdebug-\\u0061ssertions=no\"]\n",
            true,
        ),
    ] {
        fs::write(home.join("config.toml"), config).unwrap();
        assert_eq!(
            configured_flags_name(&dir, Some(home.clone()), names_debug_assertions),
            expected,
            "{config}"
        );
    }
}

#[test]
fn flags_that_add_to_the_target_are_seen() {
    for flags in [
        "--cfg target_os=\"other\"",
        "--cfg\u{1f}windows",
        "--cfg=unix",
        "--cfg target_env=\"x\" -Aexplicit_builtin_cfgs_in_flags",
    ] {
        assert!(adds_target_cfg(flags), "{flags}");
    }
    for flags in [
        "",
        "-C target-feature=+avx2",
        "--cfg tokio_unstable -C target-cpu=native",
    ] {
        assert!(!adds_target_cfg(flags), "{flags}");
    }
}

/// Only artifacts directly under the profile's directory are of a build for the host.
#[test]
fn the_target_is_described_only_for_a_build_without_one() {
    let dir = scratch("target-cfg");
    let of = |files: &[&str]| {
        let files = files.iter().map(|f| dir.join("target").join(f)).collect();
        target_of_build(
            &[(dir.join("src/lib.rs"), files)],
            &dir.join("target"),
            &dir,
            &dir,
        )
    };
    assert!(of(&["debug/deps/a.d"]).is_some());
    assert!(of(&["wasm32-unknown-unknown/debug/deps/a.d"]).is_none());
    assert!(of(&["debug/deps/a.d", "wasm32-unknown-unknown/debug/deps/a.d"]).is_none());
    assert!(of(&["../elsewhere/a.d"]).is_none());
}

#[cfg(unix)]
#[test]
fn hanging_subset_retries_all_and_skips_known_bad_filter() {
    let dir = scratch("hanging-subset");
    let mut bin = script_binary(
        &dir,
        r#"
        if [ "$3" = B ]; then
            echo subset >> attempts
            exec sleep 2
        fi
        echo all >> attempts
    "#,
    );
    bin.tests = BTreeSet::from(["A".into(), "B".into()]);
    bin.timeout = Some(Duration::from_millis(250));
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let jobs = [1, 2].map(|site| Job {
        site,
        mutation: Mutation::Const(true),
        tests: vec![(0, Some(vec!["B".into()]))],
    });
    let results = session.run_jobs(&jobs, 1, "hang", None).unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.survived == Some(vec![all_tests_of("runner")]))
    );
    let _ = session.trace_job(&jobs[0], &dir, 1, &|_| true).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("work/src/attempts")).unwrap(),
        "subset\nsubset\nall\nall\nall\n"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn subset_cache_uses_effective_threads() {
    let dir = scratch("subset-threads");
    let mut bin = script_binary(&dir, "echo check >> checks");
    bin.tests = BTreeSet::from(["A".into(), "B".into()]);
    for (threads, sharing) in [(1, 1), (1, 2), (2, 2)] {
        bin.baseline_threads = Some(threads);
        assert!(
            bin.check_filter(Some(&["A".into()]), sharing)
                .unwrap()
                .is_some()
        );
    }
    assert_eq!(
        fs::read_to_string(dir.join("work/src/checks")).unwrap(),
        "check\ncheck\n"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn interrupted_subset_is_not_cached() {
    const CHILD: &str = "TMT_TEST_INTERRUPTED_SUBSET";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("interrupted_subset_is_not_cached")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    let dir = scratch("subset-interrupt");
    let mut bin = script_binary(&dir, "exit 0");
    bin.tests = BTreeSet::from(["A".into(), "B".into()]);
    crate::interrupt::install();
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(std::process::id().to_string())
            .status()
            .unwrap()
            .success()
    );
    let err = bin.check_filter(Some(&["A".into()]), 1).unwrap_err();
    assert!(crate::interrupt::is_interrupted_err(&err));
    assert!(bin.filtered_timings.lock().unwrap().is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn trace_limit_covers_serial_time_and_expired_budget_stops_runs() {
    let dir = scratch("trace-limit");
    let mut bin = script_binary(&dir, "touch started");
    bin.traced = Duration::from_secs(2);
    bin.test_times
        .set(BTreeMap::from([
            ("A".into(), bin.traced),
            ("B".into(), bin.traced),
        ]))
        .unwrap();
    let session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let job = Job {
        site: 1,
        mutation: Mutation::Const(true),
        tests: vec![(0, Some(vec!["A".into(), "B".into()]))],
    };
    let runs = effects::effect_runs(&job, &session.binaries);
    assert_eq!(
        runs[0].limit(&session.binaries[0]),
        mutant_timeout(Duration::from_secs(4))
    );
    assert!(matches!(
        session
            .trace_job_until(&job, &dir, 1, &|_| true, Some(Instant::now()))
            .unwrap(),
        Err(report::EffectsMissing::Budget)
    ));
    let mut first = runs[0].clone();
    first.last = false;
    let mut calls = 0;
    let result = effects::first_effects(&[first, runs[0].clone()], |_| {
        calls += 1;
        Ok(Err(report::EffectsMissing::Budget))
    })
    .unwrap();
    assert!(matches!(result, Err(report::EffectsMissing::Budget)));
    assert_eq!(calls, 1);
    assert!(!dir.join("work/src/started").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn source_workers_scale_with_live_candidates() {
    assert_eq!(
        baseline_thread_count(16, 2, source_worker_limit(8)),
        Some(4)
    );
    assert_eq!(
        baseline_thread_count(16, 2, source_worker_limit(2)),
        Some(8)
    );
    for (live, jobs, expected) in [
        (0, 4, 1),
        (15, 4, 1),
        (16, 4, 2),
        (24, 4, 3),
        (32, 8, 4),
        (32, 2, 2),
    ] {
        assert_eq!(source_worker_count(live, jobs), expected);
    }
}

#[test]
fn source_workers_share_relative_vendor_directories() {
    let dir = scratch("worker-vendor");
    for name in ["config", "config.toml"] {
        let src = dir.join(name);
        let dst = dir.join(format!("worker-{name}"));
        fs::create_dir_all(src.join(".cargo")).unwrap();
        fs::create_dir_all(src.join("deps/vendor")).unwrap();
        let config = Path::new(".cargo").join(name);
        let original = "[source.vendored]\ndirectory = './deps/vendor'\n";
        fs::write(src.join(&config), original).unwrap();
        clone_dir_tree(&src, &dst).unwrap();
        assert!(dst.join("deps/vendor").is_dir());
        let doc = fs::read_to_string(dst.join(&config))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["source"]["vendored"]["directory"].as_str(),
            src.join("deps/vendor").to_str()
        );
        assert_eq!(fs::read_to_string(src.join(config)).unwrap(), original);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn external_sigkill_requires_an_uncontended_retry() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch("external-kill");
    let mut bin = quick_binary(Runner::Custom {
        exe: PathBuf::new(),
        wrapper: None,
    });
    bin.cwd = dir.clone();
    bin.marks = dir.clone();
    bin.git_ceiling = dir.clone();
    let mut session = Session {
        rules: Default::default(),
        progress: false,
        serial_timeout_rechecks: true,
        package_dir: dir.clone(),
        binaries: vec![bin],
    };
    let jobs = [Job {
        site: 0,
        mutation: Mutation::Const(true),
        tests: vec![(0, None)],
    }];
    for (index, row) in include_str!("../../tests/data/mutant_exit.pict.tsv")
        .lines()
        .skip(1)
        .enumerate()
    {
        let fields: Vec<_> = row.split('\t').collect();
        let [exit, kind, sharing, recheck] = fields.as_slice() else {
            panic!("{row}")
        };
        let sharing = sharing.parse().unwrap();
        let attempt = if *kind == "first" {
            Attempt::first(sharing)
        } else {
            Attempt::confirming(sharing)
        };
        let command = match *exit {
            "pass" => "exit 0",
            "fail" => "exit 1",
            "kill" => "kill -9 $$",
            "timeout" => "exec sleep 10",
            _ => panic!("{row}"),
        };
        let exe = dir.join(format!("exit-{index}.sh"));
        fs::write(&exe, format!("#!/bin/sh\n{command}\n")).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        session.binaries[0].runner = Runner::Custom { exe, wrapper: None };
        session.binaries[0].timeout = Some(if *exit == "timeout" {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(10)
        });
        session.serial_timeout_rechecks = *recheck == "yes";
        let result = session.job_runner(&jobs)(0, attempt).unwrap();
        assert_eq!(result.timed_out, *exit == "timeout", "{row}");
        assert_eq!(result.external_kill, *exit == "kill", "{row}");
        assert_eq!(result.unable, *exit == "kill", "{row}");
        assert_eq!(result.survived.is_some(), *exit == "pass", "{row}");
        if *exit == "kill" {
            assert!(!result.spent, "{row}");
        }

        // Replay the measured result through the scheduler. Seed a CPU-bound
        // timeout for confirmation rows so a pair can run on larger machines.
        let workers = if attempt.confirming {
            (sharing * 2).max(2)
        } else {
            sharing
        };
        let paired = attempt.confirming && sharing > 1 && recheck_workers(workers) > 1;
        let width = if paired { recheck_workers(workers) } else { 1 };
        let calls = std::sync::Mutex::new(Vec::new());
        let checkpoint = Checkpoint::open(&dir.join(format!("checkpoint-{index}"))).unwrap();
        checkpoint.start("campaign", serde_json::json!({})).unwrap();
        let phase = checkpoint
            .begin(
                "mutants",
                "jobs",
                (0..workers).map(|i| i.to_string()).collect(),
            )
            .unwrap();
        let results = evaluate_jobs(
            workers,
            workers,
            session.serial_timeout_rechecks,
            false,
            "test",
            Some(&phase),
            &|i, step| {
                if i == 0 {
                    calls.lock().unwrap().push(step);
                }
                if attempt.confirming && !step.confirming {
                    return Ok(JobResult {
                        unable: false,
                        timed_out: true,
                        spent: paired,
                        ..JobResult::not_evaluated()
                    });
                }
                if paired && step.sharing == 1 {
                    return Ok(JobResult {
                        unable: false,
                        survived: Some(vec![]),
                        ..JobResult::not_evaluated()
                    });
                }
                Ok(result.clone())
            },
        )
        .unwrap();
        let mut history = vec![Attempt::first(workers)];
        let fallback = paired && (result.external_kill || (result.timed_out && !result.spent));
        if attempt.confirming
            || (sharing > 1 && *recheck == "yes" && (result.timed_out || result.external_kill))
        {
            history.push(Attempt::confirming(width));
        }
        if fallback {
            history.push(Attempt::confirming(1));
        }
        assert_eq!(calls.into_inner().unwrap(), history, "{row}");
        let verdict = &results[0];
        assert_eq!(
            verdict.external_kill,
            result.external_kill && !fallback,
            "{row}"
        );
        assert_eq!(verdict.timed_out, result.timed_out && !fallback, "{row}");
        assert_eq!(
            verdict.survived.is_some(),
            result.survived.is_some() || fallback,
            "{row}"
        );
        assert_eq!(
            phase.get::<JobResult>(0).unwrap().as_ref(),
            (!verdict.unable).then_some(verdict),
            "{row}"
        );
        let mut counts = report::TimeoutRechecks::default();
        counts.include(verdict);
        let first = attempt.confirming || (sharing > 1 && result.timed_out);
        let unconfirmed = first && (*recheck == "no" || verdict.external_kill);
        let confirmed = first && !unconfirmed && verdict.timed_out;
        assert_eq!(
            (
                counts.first_pass,
                counts.confirmed,
                counts.recovered,
                counts.unconfirmed
            ),
            (
                usize::from(first),
                usize::from(confirmed),
                usize::from(first && !unconfirmed && !confirmed),
                usize::from(unconfirmed)
            ),
            "{row}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn waiting_names_limit_only_long_lists() {
    let names = ["a", "b", "c", "d", "e", "f"].map(String::from);
    assert_eq!(waiting_names(&names[..5]), "a, b, c, d, e");
    assert_eq!(waiting_names(&names), "a, b, c, d, e ... (+1 more)");
}

#[test]
fn source_results_follow_catalogue_order_even_when_drained() {
    let (tx, rx) = std::sync::mpsc::channel();
    for i in [2, 0, 1] {
        tx.send((i, Ok(i))).unwrap();
    }
    drop(tx);
    let mut recorded = vec![];
    let results = ordered_source_results(rx, 3, |position, result| {
        recorded.push((position, *result));
        Ok(())
    })
    .unwrap();
    assert_eq!(recorded, [(2, 2), (0, 0), (1, 1)]);
    assert_eq!(results, [Some(0), Some(1), Some(2)]);
}

#[cfg(unix)]
#[test]
fn interrupted_source_results_keep_completed_slots_on_worker_error() {
    const CHILD: &str = "TMT_TEST_SOURCE_WORKER_INTERRUPT";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("interrupted_source_results_keep_completed_slots_on_worker_error")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    crate::interrupt::install();
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send((1, Ok(42))).unwrap();
    tx.send((0, Err(anyhow::anyhow!("worker stopped"))))
        .unwrap();
    drop(tx);
    let results = ordered_source_results(rx, 2, |_, _| {
        assert!(
            Command::new("kill")
                .arg("-TERM")
                .arg(std::process::id().to_string())
                .status()?
                .success()
        );
        // The sender can exit before another thread runs the signal handler.
        let start = Instant::now();
        while !crate::interrupt::is_interrupted() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "SIGTERM was not delivered"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(results, [None, Some(42)]);
}

#[test]
fn cargo_spec_encodes_copy_paths() {
    assert_eq!(
        cargo_path_url("/a b/%#?日本", false),
        "path+file:///a%20b/%25%23%3F%E6%97%A5%E6%9C%AC"
    );
    assert_eq!(
        cargo_path_url(r"/tmp/ci[1]/a^b|c\d", false),
        "path+file:///tmp/ci[1]/a^b|c%5Cd"
    );
    assert_eq!(
        cargo_path_url(r"\\?\C:\my repo\a%", true),
        "path+file:///C:/my%20repo/a%25"
    );
    assert_eq!(cargo_path_url(r"\\?\C:\", true), "path+file:///C:/");
    assert_eq!(
        cargo_path_url(r"\\?\UNC\SERVER\share\my repo\pkg", true),
        "path+file://server/share/my%20repo/pkg"
    );
    assert_eq!(
        cargo_path_url(r"\\SERVER\share\pkg", true),
        "path+file://server/share/pkg"
    );
    let package: Package = serde_json::from_str(
        r#"{"name":"pkg","manifest_path":"Cargo.toml","features":{},"targets":[]}"#,
    )
    .unwrap();
    let spec = package.cargo_spec("member".into());
    assert_eq!(
        spec.at(Path::new("/worker")),
        "path+file:///worker/member#pkg"
    );
}
