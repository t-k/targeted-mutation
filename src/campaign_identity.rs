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

/// How cargo-tmt talks to the instrumented code: set anew, or removed, for every test
/// process (`driver::runner`) and removed for every other command run in the working copy
/// (`driver::workcopy::isolate_copy_command`), so never taken from the user's
/// environment, and left out of a campaign's identity. Every other variable stays in it:
/// a build script, a test or a wrapper may read any of them (`env!("SHLVL")`, a fixture
/// named after `GITHUB_RUN_ATTEMPT`), and removing them from the user's environment
/// would change the program under test. `TMT_LEAVE_PROCESSES` and
/// `TMT_KEEP_PROPTEST_PERSISTENCE` change what a run does and stay in it too.
pub(crate) const PROTOCOL_ENV: [&str; 6] = [
    "TMT_TRACE",
    "TMT_DRIVER",
    "TMT_MUTANT",
    "TMT_TEST",
    "TMT_UNABLE",
    "TMT_WITNESS_OUTPUT",
];

/// Whether the environment variable `name` is one that results cannot depend on.
pub(crate) fn is_protocol(name: &std::ffi::OsStr) -> bool {
    PROTOCOL_ENV.iter().any(|protocol| name == *protocol)
}

/// What a campaign's checkpoint is of: `digest` names it, and `parts` record, without the
/// values themselves, what went into it, so that the next run can say what changed.
pub(crate) struct Identity {
    pub(crate) digest: String,
    parts: Parts,
    /// The environment that went into it, sorted, for the digests of single variables.
    /// Never written anywhere as it is.
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

/// The digests of what an identity is made of.
///
/// Of the environment, each variable has a digest of 16 bits keyed with a random key
/// that is kept beside the checkpoint, not in it (`key_of`): from these digests, a
/// checkpoint passed on alone (a CI artifact) tells nothing of a value, not even of a
/// short secret such as a PIN, whose values could otherwise be tried one by one. The
/// digest of the whole environment has no key: it gives a value away only to someone who
/// knows every other variable of the run exactly and can try the missing one. 16 bits tell that a variable
/// changed; one change in 65536 goes unnamed and is reported as a change of the
/// environment.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug, Default)]
struct Parts {
    settings: String,
    environment: String,
    #[serde(default)]
    variables: BTreeMap<String, String>,
    tools: String,
    executable: String,
    working_copy: String,
    inputs: String,
}

/// The key of the parts in the metadata of a checkpoint's campaign record.
const PARTS_KEY: &str = "identity";

/// The length of the key of the digests of single variables.
const KEY_LEN: usize = 32;

fn finish(hash: Sha256) -> String {
    format!("{:x}", hash.finalize())
}

/// The environment that goes into an identity, sorted.
fn environment(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env: Vec<_> = vars
        .into_iter()
        .filter(|(name, _)| !is_protocol(name))
        .collect();
    env.sort();
    env
}

/// The keyed short digest of each variable.
fn variables(
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    key: &[u8; KEY_LEN],
) -> BTreeMap<String, String> {
    env.iter()
        .map(|(name, value)| {
            let mut one = Sha256::new();
            frame(&mut one, key);
            frame(&mut one, name.as_encoded_bytes());
            frame(&mut one, value.as_encoded_bytes());
            (
                name.to_string_lossy().into_owned(),
                finish(one)[..4].to_owned(),
            )
        })
        .collect()
}

/// The file that keeps the key of the digests of single variables, beside `checkpoint`.
/// Beside a file that the user named, the whole name goes before `.key`: `server.pem`
/// must not lead to `server.key`.
pub(crate) fn key_path(checkpoint: &Path) -> PathBuf {
    if checkpoint
        .file_name()
        .is_some_and(|name| name == "checkpoint.jsonl")
    {
        return checkpoint.with_extension("key");
    }
    let mut name = checkpoint.file_name().unwrap_or_default().to_os_string();
    name.push(".key");
    checkpoint.with_file_name(name)
}

fn key_shape(regular: bool, bytes: u64) -> bool {
    regular && bytes == KEY_LEN as u64
}

#[cfg(unix)]
fn private_to(metadata: &fs::Metadata, user: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    metadata.uid() == user && metadata.nlink() == 1 && metadata.mode() & 0o077 == 0
}

/// Use the same checks before the run and on the file opened for reading.
fn key_file(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    if !private_to(metadata, crate::open_flags::effective_uid()) {
        return false;
    }
    key_shape(metadata.is_file(), metadata.len())
}

/// Whether there is room for a key at `path`, or a file suitable for use as one.
pub(crate) fn may_be_key(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => key_file(&metadata),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

/// The analysis as a part of an identity: where the results are kept is no part of what
/// they are of.
pub(crate) fn settings_of(analysis: &impl serde::Serialize) -> Result<serde_json::Value> {
    let mut settings = serde_json::to_value(analysis)?;
    if let Some(settings) = settings.as_object_mut() {
        settings.remove("checkpoint");
    }
    Ok(settings)
}

/// The key of the digests of single variables for `checkpoint`, made (readable by its
/// owner only) if `create` and there is none. `None` where there is none to be had: the
/// record then names no variables.
fn key_of(checkpoint: &Path, create: bool) -> Option<[u8; KEY_LEN]> {
    let path = key_path(checkpoint);
    if let Some(key) = read_key(&path) {
        return Some(key);
    }
    if !create {
        return None;
    }
    let key = random_key()?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // A file in the way that is not a key (`read_key` refused it) is left alone.
    let mut file = options.open(&path).ok()?;
    use std::io::Write as _;
    let written = file.write_all(&key).and_then(|()| file.sync_all());
    whole_or_removed(&path, &file, written).then_some(key)
}

/// The key in the file at `path`, if that is a regular file of its size. Not through a
/// link (the key is this checkpoint's own), and a pipe is not waited for: what was opened
/// is looked at, not what the name led to before.
fn read_key(path: &Path) -> Option<[u8; KEY_LEN]> {
    let file = crate::checkpoint::open_plainly(fs::OpenOptions::new().read(true), path).ok()?;
    if !key_file(&file.metadata().ok()?) {
        return None;
    }
    let mut key = vec![];
    file.take(KEY_LEN as u64 + 1).read_to_end(&mut key).ok()?;
    key.try_into().ok()
}

/// Whether the key this run made at `path` was `written`. Part of one is removed: it is no
/// key to a later run, which would refuse the checkpoint for the file in the way.
fn whole_or_removed(path: &Path, file: &fs::File, written: std::io::Result<()>) -> bool {
    if written.is_err() && (!cfg!(unix) || crate::checkpoint::names_file(path, file)) {
        let _ = fs::remove_file(path);
    }
    written.is_ok()
}

#[cfg(unix)]
fn random_key() -> Option<[u8; KEY_LEN]> {
    let mut key = [0; KEY_LEN];
    fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut key))
        .ok()?;
    Some(key)
}

#[cfg(not(unix))]
fn random_key() -> Option<[u8; KEY_LEN]> {
    None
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
    let env = environment(std::env::vars_os());
    let mut hash = Sha256::new();
    for (name, value) in &env {
        frame(&mut hash, name.as_encoded_bytes());
        frame(&mut hash, value.as_encoded_bytes());
    }
    let environment = finish(hash);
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
    Ok(Identity::of(
        Parts {
            settings,
            environment,
            variables: BTreeMap::new(),
            tools,
            executable,
            working_copy,
            inputs,
        },
        env,
    ))
}

impl Identity {
    fn of(parts: Parts, env: Vec<(std::ffi::OsString, std::ffi::OsString)>) -> Self {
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
            env,
        }
    }

    /// `metadata` for the campaign record of the checkpoint at `checkpoint`, with what
    /// the identity is made of.
    pub(crate) fn recorded(
        &self,
        checkpoint: &Path,
        mut metadata: serde_json::Value,
    ) -> serde_json::Value {
        let parts = Parts {
            variables: key_of(checkpoint, true)
                .map(|key| variables(&self.env, &key))
                .unwrap_or_default(),
            ..self.parts.clone_digests()
        };
        if let Some(object) = metadata.as_object_mut() {
            object.insert(
                PARTS_KEY.to_owned(),
                serde_json::to_value(&parts).expect("digests serialize"),
            );
        }
        metadata
    }

    /// Why the last campaign that the checkpoint at `path` records is not this one, if
    /// it is not: what changed, naming the environment variables. `None` if it records
    /// none, or this one. Only results of the same campaign are reused (of a campaign
    /// recorded before the last one too, if it is this one).
    pub(crate) fn change_since(&self, path: &Path, package: &str) -> Option<String> {
        let text = crate::checkpoint::read_log(path)?;
        let (context, metadata) = text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["event"] == "campaign_started")
            // One file can keep the campaigns of several packages.
            .filter(|record| {
                record["metadata"]["package"].is_null()
                    || record["metadata"]["package"].as_str() == Some(package)
            })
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
        let variables = key_of(path, false)
            .map(|key| variables(&self.env, &key))
            .unwrap_or_default();
        Some(self.describe_change(&metadata, &variables))
    }

    fn describe_change(
        &self,
        metadata: &serde_json::Value,
        variables: &BTreeMap<String, String>,
    ) -> String {
        let lead = "the last run it records was of other inputs, whose results are not reused";
        let Some(before) = metadata
            .get(PARTS_KEY)
            .and_then(|parts| serde_json::from_value::<Parts>(parts.clone()).ok())
        else {
            return format!("{lead} (it was of an earlier version)");
        };
        let now = &self.parts;
        let mut changed = Vec::new();
        if before.environment != now.environment {
            let names = if before.variables.is_empty() || variables.is_empty() {
                String::new()
            } else {
                changed_variables(&before.variables, variables)
            };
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
            return format!("{lead} (it was of an earlier version)");
        }
        format!("{lead} (changed: {})", changed.join(", "))
    }
}

impl Parts {
    fn clone_digests(&self) -> Parts {
        Parts {
            settings: self.settings.clone(),
            environment: self.environment.clone(),
            variables: BTreeMap::new(),
            tools: self.tools.clone(),
            executable: self.executable.clone(),
            working_copy: self.working_copy.clone(),
            inputs: self.inputs.clone(),
        }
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

    fn identity(pairs: &[(&str, &str)]) -> Identity {
        let env = environment(
            pairs
                .iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let mut hash = Sha256::new();
        for (name, value) in &env {
            frame(&mut hash, name.as_encoded_bytes());
            frame(&mut hash, value.as_encoded_bytes());
        }
        let parts = Parts {
            settings: "s".into(),
            environment: finish(hash),
            variables: BTreeMap::new(),
            tools: "t".into(),
            executable: "e".into(),
            working_copy: "w".into(),
            inputs: "i".into(),
        };
        Identity::of(parts, env)
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tmt-identity-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn every_variable_but_the_protocol_ones_changes_the_identity() {
        let base = [("PATH", "/bin"), ("SEED", "1"), ("SHLVL", "1")];
        let digest = |pairs: &[(&str, &str)]| identity(pairs).digest;
        let same = digest(&base);
        let with = |name: &str, value: &str| -> Vec<(String, String)> {
            base.iter()
                .filter(|(n, _)| *n != name)
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .chain([(name.to_string(), value.to_string())])
                .collect()
        };
        let changed = |name: &str, value: &str| {
            let pairs = with(name, value);
            let pairs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect();
            digest(&pairs)
        };
        // What cargo-tmt sets or removes for every command in the copy.
        for name in PROTOCOL_ENV {
            assert_eq!(changed(name, "x"), same, "{name}");
            assert!(is_protocol(std::ffi::OsStr::new(name)));
        }
        // Anything else may be read by a build script, a test or a wrapper, a new
        // shell's or terminal's variables included.
        for (name, value) in [
            ("SEED", "2"),
            ("SHLVL", "2"),
            ("TERM_SESSION_ID", "w0t1p0"),
            ("GITHUB_RUN_ATTEMPT", "2"),
            ("TMT_LEAVE_PROCESSES", "1"),
            ("TMT_KEEP_PROPTEST_PERSISTENCE", "1"),
        ] {
            assert_ne!(changed(name, value), same, "{name}");
        }
    }

    #[test]
    fn a_variable_is_recorded_by_its_name_and_a_short_digest_keyed_outside_the_checkpoint() {
        let dir = Dir::new("keyed");
        let checkpoint = dir.0.join("checkpoint.jsonl");
        let pin = identity(&[("FIXTURE_PIN", "1234")]);
        let recorded = pin.recorded(&checkpoint, serde_json::json!({"package": "p"}));
        let text = recorded.to_string();
        assert!(!text.contains("1234"), "{text}");
        assert_eq!(recorded["package"], "p");
        let digest = recorded[PARTS_KEY]["variables"]["FIXTURE_PIN"]
            .as_str()
            .unwrap();
        assert_eq!(digest.len(), 4);
        // Without the key, trying every PIN against the checkpoint finds nothing: the
        // digest is not the unkeyed one of the value.
        // (Two keys give the same 16 bits once in 65 536 times: what is checked is that
        // the digest is the one under the stored key.)
        let stored: [u8; KEY_LEN] = fs::read(key_path(&checkpoint)).unwrap().try_into().unwrap();
        assert_ne!(stored, [0; KEY_LEN]);
        assert_eq!(variables(&pin.env, &stored)["FIXTURE_PIN"], digest);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key = fs::metadata(key_path(&checkpoint)).unwrap();
            assert_eq!(key.permissions().mode() & 0o777, 0o600);
            assert_eq!(key.len(), KEY_LEN as u64);
        }
        // The same key next time: the same digest of the same value.
        let again = pin.recorded(&checkpoint, serde_json::json!({}));
        assert_eq!(again[PARTS_KEY]["variables"]["FIXTURE_PIN"], digest);
    }

    #[test]
    fn a_checkpoint_of_other_inputs_says_which_variables_and_parts_changed() {
        let dir = Dir::new("describe");
        let path = dir.0.join("checkpoint.jsonl");
        let record = |identity: &Identity| {
            serde_json::json!({
                "event": "campaign_started",
                "context": identity.digest,
                "metadata": identity.recorded(&path, serde_json::json!({})),
            })
            .to_string()
        };
        let before = identity(&[("SEED", "1"), ("KEEP", "k"), ("GONE", "g"), ("SHLVL", "1")]);
        let now = identity(&[("SEED", "2"), ("KEEP", "k"), ("NEW", "n"), ("SHLVL", "2")]);
        assert_eq!(now.change_since(&path, "p"), None, "no checkpoint");
        fs::write(&path, "{\"event\":\"format\",\"version\":1}\n").unwrap();
        assert_eq!(now.change_since(&path, "p"), None, "no campaign");
        // The last campaign counts, a record cut short is not one.
        fs::write(
            &path,
            format!("{}\n{}\n{{\"event\":\"campa", record(&now), record(&before)),
        )
        .unwrap();
        let lead = "the last run it records was of other inputs, whose results are not reused";
        assert_eq!(
            now.change_since(&path, "p").unwrap(),
            format!("{lead} (changed: the environment variables GONE, NEW, SEED, SHLVL)")
        );
        fs::write(&path, format!("{}\n{}\n", record(&before), record(&now))).unwrap();
        assert_eq!(now.change_since(&path, "p"), None, "the same campaign");

        let mut sources = identity(&[("SEED", "1")]);
        sources.parts.working_copy = "w2".into();
        sources.parts.tools = "t2".into();
        let metadata = identity(&[("SEED", "1")]).recorded(&path, serde_json::json!({}));
        assert_eq!(
            sources.describe_change(&metadata, &BTreeMap::new()),
            format!("{lead} (changed: the cargo or rustc version, the sources)")
        );
        // No key, or a record of an earlier version: what can be said.
        assert_eq!(
            now.describe_change(
                &before.recorded(&path, serde_json::json!({})),
                &BTreeMap::new()
            ),
            format!("{lead} (changed: the environment)")
        );
        assert_eq!(
            now.describe_change(&serde_json::json!({}), &BTreeMap::new()),
            format!("{lead} (it was of an earlier version)")
        );
        let many: Vec<(String, String)> =
            (0..12).map(|i| (format!("V{i:02}"), "x".into())).collect();
        let many: Vec<(&str, &str)> = many.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        let many = identity(&many);
        let key = key_of(&path, false).unwrap();
        assert!(
            many.describe_change(
                &identity(&[("V00", "y")]).recorded(&path, serde_json::json!({})),
                &variables(&many.env, &key)
            )
            .ends_with("V09 and 2 more)")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_that_is_a_link_is_not_used() {
        let dir = Dir::new("linked-key");
        let checkpoint = dir.0.join("checkpoint.jsonl");
        let elsewhere = dir.0.join("elsewhere");
        fs::write(&elsewhere, [7; KEY_LEN]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, key_path(&checkpoint)).unwrap();
        let recorded = identity(&[("A", "1")]).recorded(&checkpoint, serde_json::json!({}));
        assert!(
            recorded[PARTS_KEY]["variables"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read(&elsewhere).unwrap(), [7; KEY_LEN]);
    }

    /// The key is opened without waiting for the other end of a pipe, and what is there
    /// that is no key is left as it is.
    #[cfg(unix)]
    #[test]
    fn what_is_no_key_is_neither_read_nor_written() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Dir::new("no-key");
        let checkpoint = dir.0.join("results");
        let path = key_path(&checkpoint);
        let made = Command::new("mkfifo").arg(&path).status().unwrap();
        assert!(made.success());
        let (done, wait) = std::sync::mpsc::channel();
        let asked = checkpoint.clone();
        std::thread::spawn(move || done.send(key_of(&asked, true)));
        let key = wait.recv_timeout(std::time::Duration::from_secs(60));
        assert_eq!(key, Ok(None), "a pipe is not waited for");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(key_of(&checkpoint, true), None);
        fs::remove_dir(&path).unwrap();
        for len in [0, KEY_LEN - 1, KEY_LEN + 1] {
            fs::write(&path, vec![7; len]).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(key_of(&checkpoint, true), None, "{len}");
            assert_eq!(fs::read(&path).unwrap(), vec![7; len]);
            assert!(!may_be_key(&path), "{len}");
        }
        fs::remove_file(&path).unwrap();
        let key = key_of(&checkpoint, true).expect("a new key");
        assert_eq!(key_of(&checkpoint, false), Some(key));
        assert!(!may_be_key(&path.join("not-a-directory")));
        assert!(!key_shape(false, KEY_LEN as u64));
    }

    #[cfg(unix)]
    #[test]
    fn a_checkpoint_key_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Dir::new("private-key");
        let checkpoint = dir.0.join("results");
        let path = key_path(&checkpoint);
        fs::write(&path, [7; KEY_LEN]).unwrap();
        for mode in [0o644, 0o620, 0o602, 0o600] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let private = mode == 0o600;
            assert_eq!(
                crate::checkpoint::check_named(&checkpoint).is_ok(),
                private,
                "{mode:o}"
            );
            assert_eq!(key_of(&checkpoint, true), private.then_some([7; KEY_LEN]));
            assert_eq!(fs::read(&path).unwrap(), [7; KEY_LEN]);
        }
        let owner = crate::open_flags::effective_uid();
        assert!(!private_to(
            &fs::metadata(&path).unwrap(),
            owner.wrapping_add(1)
        ));
        fs::hard_link(&path, dir.0.join("other")).unwrap();
        assert!(!may_be_key(&path));
        assert!(read_key(&path).is_none());
    }

    #[test]
    fn a_key_that_could_not_be_written_whole_does_not_stay() {
        let dir = Dir::new("part-of-a-key");
        let path = dir.0.join("results.key");
        fs::write(&path, [7; 5]).unwrap();
        let partial = fs::File::open(&path).unwrap();
        assert!(!whole_or_removed(
            &path,
            &partial,
            Err(std::io::ErrorKind::StorageFull.into())
        ));
        assert!(!path.exists() && may_be_key(&path));
        fs::write(&path, [7; KEY_LEN]).unwrap();
        #[cfg(unix)]
        {
            assert!(!whole_or_removed(
                &path,
                &partial,
                Err(std::io::ErrorKind::StorageFull.into())
            ));
            assert_eq!(fs::read(&path).unwrap(), [7; KEY_LEN]);
        }
        assert!(whole_or_removed(
            &path,
            &fs::File::open(&path).unwrap(),
            Ok(())
        ));
        assert!(path.exists());
    }

    /// One file for three packages, compacted between the runs: each is compared with the
    /// last campaign of its own.
    #[test]
    fn a_package_is_compared_with_its_own_last_campaign_after_a_compaction() {
        let dir = Dir::new("packages");
        let path = dir.0.join("results");
        let earlier = identity(&[("A", "0")]);
        let last = identity(&[("A", "1")]);
        let run = |identity: &Identity, package: &str, phase: &str| {
            let log = crate::checkpoint::Checkpoint::open_named(&path).unwrap();
            let digest = format!("{}{package}", identity.digest);
            let metadata = serde_json::json!({ "package": package });
            log.start(&digest, identity.recorded(&path, metadata))
                .unwrap();
            let phase = log
                .begin(&format!("{package}: {phase}"), "ctx", vec!["m".into()])
                .unwrap();
            if phase.reused() == 0 {
                phase.record(0, &"survived").unwrap();
            }
            phase.finish().unwrap();
            log.finish().unwrap();
        };
        for package in ["one", "two", "three"] {
            run(&earlier, package, "probes");
            run(&last, package, "source");
        }
        let changed = identity(&[("A", "2")]);
        for _ in 0..2 {
            // Opening is what compacts.
            drop(crate::checkpoint::Checkpoint::open_named(&path).unwrap());
            for package in ["one", "two", "three"] {
                let why = changed.change_since(&path, package).expect("another run");
                assert!(
                    why.ends_with("(changed: the environment variables A)"),
                    "{why}"
                );
                let before = Identity {
                    digest: format!("{}{package}", last.digest),
                    ..identity(&[("A", "1")])
                };
                assert_eq!(before.change_since(&path, package), None, "{package}");
            }
            assert_eq!(changed.change_since(&path, "four"), None);
        }
    }
}
