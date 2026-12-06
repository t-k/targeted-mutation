//! Fingerprint the effective inputs before cached outcomes are considered.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, ensure};
use sha2::{Digest, Sha256};

fn frame(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn hash_path(hash: &mut Sha256, path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    frame(hash, path.as_os_str().as_encoded_bytes());
    if metadata.is_symlink() {
        frame(hash, b"link");
        frame(hash, fs::read_link(path)?.as_os_str().as_encoded_bytes());
    } else if metadata.is_file() {
        frame(hash, b"file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            hash.update(metadata.permissions().mode().to_le_bytes());
        }
        let mut file = fs::File::open(path)?;
        hash.update(metadata.len().to_le_bytes());
        let mut left = metadata.len();
        let mut buffer = [0_u8; 64 * 1024];
        while left > 0 {
            let size = left.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..size])?;
            hash.update(&buffer[..size]);
            left -= size as u64;
        }
        ensure!(
            file.read(&mut buffer[..1])? == 0,
            "{} changed during fingerprinting",
            path.display()
        );
    } else if metadata.is_dir() {
        frame(hash, b"directory");
        let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            hash_path(hash, &entry.path())?;
        }
        frame(hash, b"end");
    } else {
        anyhow::bail!("cannot fingerprint {}", path.display());
    }
    Ok(())
}

/// Environment variables that a campaign's results do not depend on, left out of its
/// identity so that a checkpoint survives them changing. Each is one that changes from
/// one shell, terminal or CI attempt to the next, and is taken away from every command
/// run in the working copy (`driver::workcopy::isolate_copy_command`): the builds, the
/// tests and a test wrapper never see it, so no result can depend on it. Nothing in
/// cargo-tmt reads any of them.
pub(crate) const VOLATILE_ENV: [&str; 12] = [
    // Where the shell was and how deep: set by every shell anew.
    "_",
    "OLDPWD",
    "SHLVL",
    // Which terminal window, tab or pane.
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "SECURITYSESSIONID",
    "WINDOWID",
    "KITTY_WINDOW_ID",
    "WEZTERM_PANE",
    "WT_SESSION",
    "TMUX_PANE",
    // Which attempt of the same GitHub Actions run this is.
    "GITHUB_RUN_ATTEMPT",
];

/// How cargo-tmt talks to the instrumented code: set anew, or removed, for every test
/// process (`driver::runner`) and removed for every other command in the working copy,
/// so never taken from the user's environment. Other `TMT_*` variables are the user's
/// (`TMT_LEAVE_PROCESSES` and `TMT_KEEP_PROPTEST_PERSISTENCE` change what a run does)
/// and stay in the identity.
pub(crate) const PROTOCOL_ENV: [&str; 5] = [
    "TMT_TRACE",
    "TMT_MUTANT",
    "TMT_TEST",
    "TMT_UNABLE",
    "TMT_WITNESS_OUTPUT",
];

/// Whether the environment variable `name` is one that results cannot depend on.
pub(crate) fn is_volatile(name: &std::ffi::OsStr) -> bool {
    VOLATILE_ENV
        .iter()
        .chain(&PROTOCOL_ENV)
        .any(|volatile| name == *volatile)
}

/// What a campaign's checkpoint is of: `digest` names it, and `parts` record, without the
/// values themselves, what went into it, so that the next run can say what changed.
pub(crate) struct Identity {
    pub(crate) digest: String,
    parts: Parts,
}

/// The digests of what an identity is made of. Of the environment, each variable has a
/// digest of 16 bits only: enough to tell that a variable changed (one change in 65536
/// goes unnamed, and is then reported as a change of the environment), too little to
/// find out the value of a short secret from the checkpoint.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug, Default)]
struct Parts {
    settings: String,
    environment: String,
    variables: BTreeMap<String, String>,
    tools: String,
    executable: String,
    working_copy: String,
    inputs: String,
}

/// The key of the parts in the metadata of a checkpoint's campaign record.
const PARTS_KEY: &str = "identity";

fn finish(hash: Sha256) -> String {
    format!("{:x}", hash.finalize())
}

/// The environment's part of an identity, and the short digest of each variable.
fn environment(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> (String, BTreeMap<String, String>) {
    let mut env: Vec<_> = vars
        .into_iter()
        .filter(|(name, _)| !is_volatile(name))
        .collect();
    env.sort();
    let mut hash = Sha256::new();
    let mut variables = BTreeMap::new();
    for (name, value) in env {
        frame(&mut hash, name.as_encoded_bytes());
        frame(&mut hash, value.as_encoded_bytes());
        let mut one = Sha256::new();
        frame(&mut one, name.as_encoded_bytes());
        frame(&mut one, value.as_encoded_bytes());
        let short = finish(one)[..4].to_owned();
        variables.insert(name.to_string_lossy().into_owned(), short);
    }
    (finish(hash), variables)
}

pub(crate) fn compute(
    copy: &Path,
    settings: &serde_json::Value,
    inputs: impl IntoIterator<Item = PathBuf>,
    nextest: bool,
) -> Result<Identity> {
    let mut hash = Sha256::new();
    frame(&mut hash, &serde_json::to_vec(settings)?);
    let settings = finish(hash);
    let (environment, variables) = environment(std::env::vars_os());
    let mut hash = Sha256::new();
    for (tool, flags) in [
        ("cargo", &["--version", "--verbose"][..]),
        ("rustc", &["--version", "--verbose"][..]),
        ("cargo", &["nextest", "--version"][..]),
    ]
    .into_iter()
    .take(if nextest { 3 } else { 2 })
    {
        let output = Command::new(tool)
            .args(flags)
            .current_dir(copy)
            .output()
            .with_context(|| format!("identifying {tool} for the checkpoint"))?;
        ensure!(
            output.status.success(),
            "cannot identify {tool} for the checkpoint"
        );
        frame(&mut hash, &output.stdout);
    }
    let tools = finish(hash);
    let mut hash = Sha256::new();
    let exe = std::env::current_exe()?;
    hash_path(&mut hash, &exe)?;
    if fs::symlink_metadata(&exe)?.is_symlink() {
        hash_path(&mut hash, &exe.canonicalize()?)?;
    }
    let executable = finish(hash);
    let mut hash = Sha256::new();
    hash_path(&mut hash, copy).context("fingerprinting the working copy")?;
    let working_copy = finish(hash);
    let mut hash = Sha256::new();
    for path in inputs {
        // Cargo's JSON can also list informational outputs absent on this host.
        if path.exists() {
            hash_path(&mut hash, &path)
                .with_context(|| format!("fingerprinting {}", path.display()))?;
            if fs::symlink_metadata(&path)?.is_symlink() {
                hash_path(&mut hash, &path.canonicalize()?)?;
            }
        }
    }
    let inputs = finish(hash);
    Ok(Identity::of(Parts {
        settings,
        environment,
        variables,
        tools,
        executable,
        working_copy,
        inputs,
    }))
}

impl Identity {
    fn of(parts: Parts) -> Self {
        let mut hash = Sha256::new();
        frame(&mut hash, b"tmt-campaign-v2");
        for part in [
            &parts.settings,
            &parts.environment,
            &parts.tools,
            &parts.executable,
            &parts.working_copy,
            &parts.inputs,
        ] {
            frame(&mut hash, part.as_bytes());
        }
        Identity {
            digest: finish(hash),
            parts,
        }
    }

    /// `metadata` for the checkpoint's campaign record, with what the identity is made of.
    pub(crate) fn recorded(&self, mut metadata: serde_json::Value) -> serde_json::Value {
        if let Some(object) = metadata.as_object_mut() {
            object.insert(
                PARTS_KEY.to_owned(),
                serde_json::to_value(&self.parts).expect("digests serialize"),
            );
        }
        metadata
    }

    /// Why the results in the checkpoint at `path` are not this campaign's, if the last
    /// campaign it records is another one: what changed, naming the environment
    /// variables. `None` if it records none, or this one.
    pub(crate) fn change_since(&self, path: &Path) -> Option<String> {
        let text = fs::read_to_string(path).ok()?;
        let (context, metadata) = text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["event"] == "campaign_started")
            .map(|record| {
                (
                    record["context"].as_str().map(str::to_owned),
                    record["metadata"].clone(),
                )
            })
            .next()?;
        if context.as_deref() == Some(self.digest.as_str()) {
            return None;
        }
        Some(self.describe_change(&metadata))
    }

    fn describe_change(&self, metadata: &serde_json::Value) -> String {
        let lead = "not reusing the results of the previous run";
        let Some(before) = metadata
            .get(PARTS_KEY)
            .and_then(|parts| serde_json::from_value::<Parts>(parts.clone()).ok())
        else {
            return format!("{lead}: it was of an earlier version or of other inputs");
        };
        let now = &self.parts;
        let mut changed = Vec::new();
        if before.environment != now.environment {
            let names = changed_variables(&before.variables, &now.variables);
            changed.push(if names.is_empty() {
                "the environment".to_owned()
            } else {
                format!("the environment variables {names}")
            });
        }
        for (was, is, what) in [
            (&before.settings, &now.settings, "the settings"),
            (&before.tools, &now.tools, "the cargo or rustc version"),
            (
                &before.executable,
                &now.executable,
                "the cargo-tmt executable",
            ),
            (&before.working_copy, &now.working_copy, "the sources"),
            (
                &before.inputs,
                &now.inputs,
                "build inputs outside the workspace",
            ),
        ] {
            if was != is {
                changed.push(what.to_owned());
            }
        }
        if changed.is_empty() {
            return format!("{lead}: it was of an earlier version");
        }
        format!("{lead}: changed since: {}", changed.join(", "))
    }
}

/// The names of the variables set, unset or changed between two environments, at most
/// ten of them.
fn changed_variables(before: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> String {
    const SHOWN: usize = 10;
    let names: Vec<&str> = before
        .keys()
        .chain(now.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|name| before.get(*name) != now.get(*name))
        .map(String::as_str)
        .collect();
    let mut text = names
        .iter()
        .take(SHOWN)
        .map(|name| crate::report::sanitize_inline(name))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        text.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    fn parts(variables: &[(&str, &str)]) -> Parts {
        let (environment, variables) = environment(vars(variables));
        Parts {
            settings: "s".into(),
            environment,
            variables,
            tools: "t".into(),
            executable: "e".into(),
            working_copy: "w".into(),
            inputs: "i".into(),
        }
    }

    #[test]
    fn a_variable_that_can_change_results_changes_the_identity_and_a_volatile_one_does_not() {
        let base = [("PATH", "/bin"), ("SEED", "1"), ("SHLVL", "1")];
        let digest = |pairs: &[(&str, &str)]| Identity::of(parts(pairs)).digest;
        let same = digest(&base);
        // Another shell, terminal, CI attempt, or what cargo-tmt sets for its tests.
        for (name, value) in [
            ("SHLVL", "2"),
            ("TERM_SESSION_ID", "w0t1p0"),
            ("GITHUB_RUN_ATTEMPT", "2"),
            ("_", "/usr/bin/cargo"),
            ("TMT_MUTANT", "3:x"),
            ("TMT_TRACE", "/tmp/t"),
        ] {
            let mut changed: Vec<_> = base.iter().filter(|(n, _)| *n != name).copied().collect();
            changed.push((name, value));
            assert_eq!(digest(&changed), same, "{name}");
        }
        // Anything else may be read by a build script or a test.
        for (name, value) in [
            ("SEED", "2"),
            ("PATH", "/usr/bin"),
            ("TMT_LEAVE_PROCESSES", "1"),
            ("TMT_KEEP_PROPTEST_PERSISTENCE", "1"),
            ("RUSTFLAGS", "-Copt-level=1"),
        ] {
            let mut changed: Vec<_> = base.iter().filter(|(n, _)| *n != name).copied().collect();
            changed.push((name, value));
            assert_ne!(digest(&changed), same, "{name}");
        }
        for name in VOLATILE_ENV.iter().chain(&PROTOCOL_ENV) {
            assert!(is_volatile(std::ffi::OsStr::new(name)), "{name}");
        }
        assert!(!is_volatile(std::ffi::OsStr::new("TMT_DEBUG")));
    }

    #[test]
    fn a_variable_is_recorded_by_its_name_and_a_short_digest_only() {
        let recorded = Identity::of(parts(&[("API_TOKEN", "hunter2")]))
            .recorded(serde_json::json!({"package": "p"}));
        let text = recorded.to_string();
        assert!(!text.contains("hunter2"), "{text}");
        let digest = recorded[PARTS_KEY]["variables"]["API_TOKEN"]
            .as_str()
            .unwrap();
        assert_eq!(digest.len(), 4);
        assert_eq!(recorded["package"], "p");
    }

    #[test]
    fn a_checkpoint_not_reused_says_which_variables_and_parts_changed() {
        let before = Identity::of(parts(&[("SEED", "1"), ("KEEP", "k"), ("GONE", "g")]));
        let metadata = before.recorded(serde_json::json!({}));
        let now = Identity::of(parts(&[("SEED", "2"), ("KEEP", "k"), ("NEW", "n")]));
        assert_eq!(
            now.describe_change(&metadata),
            "not reusing the results of the previous run: changed since: the environment variables GONE, NEW, SEED"
        );
        let mut sources = parts(&[("SEED", "1"), ("KEEP", "k"), ("GONE", "g")]);
        sources.working_copy = "w2".into();
        sources.tools = "t2".into();
        assert_eq!(
            Identity::of(sources).describe_change(&metadata),
            "not reusing the results of the previous run: changed since: the cargo or rustc version, the sources"
        );
        assert_eq!(
            now.describe_change(&serde_json::json!({})),
            "not reusing the results of the previous run: it was of an earlier version or of other inputs"
        );
        let many: Vec<(String, String)> =
            (0..12).map(|i| (format!("V{i:02}"), "x".into())).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert!(
            Identity::of(parts(&many))
                .describe_change(&parts_metadata(&[]))
                .ends_with("V09 and 2 more")
        );
    }

    fn parts_metadata(pairs: &[(&str, &str)]) -> serde_json::Value {
        Identity::of(parts(pairs)).recorded(serde_json::json!({}))
    }

    #[test]
    fn only_the_last_campaign_of_a_checkpoint_is_compared() {
        let dir = std::env::temp_dir().join(format!("tmt-identity-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("checkpoint.jsonl");
        let old = Identity::of(parts(&[("SEED", "1")]));
        let now = Identity::of(parts(&[("SEED", "2")]));
        let record = |identity: &Identity| {
            serde_json::json!({
                "event": "campaign_started",
                "context": identity.digest,
                "metadata": identity.recorded(serde_json::json!({})),
            })
            .to_string()
        };
        assert_eq!(now.change_since(&path), None, "no checkpoint");
        fs::write(&path, "{\"event\":\"format\",\"version\":1}\n").unwrap();
        assert_eq!(now.change_since(&path), None, "no campaign");
        fs::write(
            &path,
            format!("{}\n{}\n{{\"event\":\"campa", record(&now), record(&old)),
        )
        .unwrap();
        assert!(now.change_since(&path).unwrap().ends_with("variables SEED"));
        fs::write(&path, format!("{}\n{}\n", record(&old), record(&now))).unwrap();
        assert_eq!(now.change_since(&path), None, "the same campaign");
        fs::remove_dir_all(&dir).unwrap();
    }
}
