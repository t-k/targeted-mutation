//! Durable outcomes for one campaign, under the caller's work-directory lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

const VERSION: u32 = 1;
const HEADER: &[u8] = b"{\"event\":\"format\",\"version\":1}\n";

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Format {
        version: u32,
    },
    CampaignStarted {
        context: String,
        metadata: Value,
    },
    PhaseStarted {
        phase: String,
        context: String,
        candidates: Vec<String>,
    },
    PhaseResumed {
        phase: String,
        reused: usize,
        pending: usize,
    },
    Outcome {
        phase: String,
        candidate: usize,
        key: String,
        outcome: Value,
    },
    PhaseCompleted {
        phase: String,
    },
    CampaignCompleted,
}

#[derive(Default)]
struct State {
    campaign: Option<String>,
    /// What the campaign started last was started with.
    metadata: Value,
    epoch: usize,
    active: BTreeSet<String>,
    complete: bool,
    phases: BTreeMap<String, PhaseState>,
}

struct PhaseState {
    campaign: String,
    context: String,
    keys: Vec<String>,
    outcomes: Vec<Option<Value>>,
    complete: bool,
}

impl PhaseState {
    fn pending(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.is_none())
            .count()
    }

    fn key(&self, index: usize) -> Result<&str> {
        self.keys
            .get(index)
            .map(String::as_str)
            .with_context(|| format!("checkpoint has no candidate {index}"))
    }
}

impl State {
    fn running(&self) -> Result<&str> {
        ensure!(!self.complete, "checkpoint campaign has already completed");
        self.campaign
            .as_deref()
            .context("checkpoint campaign has not started")
    }

    fn phase(&self, name: &str) -> Result<&PhaseState> {
        ensure!(
            self.active.contains(name),
            "checkpoint phase {name:?} has not started"
        );
        Ok(&self.phases[name])
    }

    fn phase_mut(&mut self, name: &str) -> Result<&mut PhaseState> {
        // tmt:ignore refused below as well: before a campaign starts no phase is active, and a completed campaign has only completed phases; this names the campaign as the cause
        self.running()?;
        ensure!(
            self.active.contains(name),
            "checkpoint phase {name:?} has not started"
        );
        let phase = self
            .phases
            .get_mut(name)
            .expect("active phase was recorded");
        ensure!(
            !phase.complete,
            "checkpoint phase {name:?} has already completed"
        );
        Ok(phase)
    }

    fn apply(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Format { .. } => bail!("duplicate checkpoint format record"),
            Event::CampaignStarted { context, metadata } => {
                self.campaign = Some(context);
                self.metadata = metadata;
                self.epoch += 1;
                self.active.clear();
                self.complete = false;
            }
            Event::PhaseStarted {
                phase,
                context,
                candidates,
            } => {
                let campaign = self.running()?.to_owned();
                ensure!(
                    !self.active.contains(&phase),
                    "duplicate checkpoint phase {phase:?}"
                );
                self.active.insert(phase.clone());
                self.phases.insert(
                    phase,
                    PhaseState {
                        campaign,
                        context,
                        outcomes: vec![None; candidates.len()],
                        keys: candidates,
                        complete: false,
                    },
                );
            }
            Event::PhaseResumed {
                phase,
                reused,
                pending,
            } => {
                let campaign = self.running()?.to_owned();
                ensure!(
                    !self.active.contains(&phase),
                    "duplicate checkpoint phase {phase:?}"
                );
                let previous = self
                    .phases
                    .get_mut(&phase)
                    .with_context(|| format!("checkpoint cannot resume unknown phase {phase:?}"))?;
                ensure!(
                    previous.campaign == campaign
                        && previous.pending() == pending
                        && previous.keys.len() - pending == reused,
                    "checkpoint resume does not match phase {phase:?}"
                );
                previous.complete = false;
                self.active.insert(phase);
            }
            Event::Outcome {
                phase,
                candidate,
                key,
                outcome,
            } => {
                let phase = self.phase_mut(&phase)?;
                ensure!(
                    phase.key(candidate)? == key,
                    "checkpoint candidate key does not match"
                );
                ensure!(
                    phase.outcomes[candidate].is_none(),
                    "duplicate checkpoint outcome"
                );
                phase.outcomes[candidate] = Some(outcome);
            }
            Event::PhaseCompleted { phase } => {
                let phase = self.phase_mut(&phase)?;
                ensure!(
                    phase.pending() == 0,
                    "checkpoint phase still has pending candidates"
                );
                phase.complete = true;
            }
            Event::CampaignCompleted => {
                self.running()?;
                ensure!(
                    self.active.iter().all(|name| self.phases[name].complete),
                    "checkpoint campaign still has unfinished phases"
                );
                self.complete = true;
            }
        }
        Ok(())
    }
}

impl State {
    /// The records that replay to what a later run can use of this state: the last
    /// record of every phase (a phase begun anew replaced the one before it), each under
    /// a start of its campaign, then the campaign started last, the phases it began and
    /// whether it completed. `None` before any campaign started.
    ///
    /// Phases of earlier campaigns are kept: a later run that starts one of them again
    /// resumes them. The log then holds at most one record per phase and candidate.
    fn compacted(&self) -> Option<Vec<Event>> {
        let campaign = self.campaign.as_ref()?;
        let mut groups: BTreeMap<(u8, &str), Vec<(&String, &PhaseState)>> = BTreeMap::new();
        for (name, phase) in &self.phases {
            // Earlier campaigns first, then the last one's phases it has not begun, then
            // the ones it has.
            let order = if &phase.campaign != campaign {
                0
            } else if self.active.contains(name) {
                2
            } else {
                1
            };
            groups
                .entry((order, phase.campaign.as_str()))
                .or_default()
                .push((name, phase));
        }
        groups.entry((2, campaign.as_str())).or_default();
        let mut events = vec![];
        for ((_, owner), phases) in groups {
            events.push(Event::CampaignStarted {
                context: owner.to_owned(),
                // What an earlier campaign was started with is not kept: nothing reads it.
                metadata: if owner == campaign {
                    self.metadata.clone()
                } else {
                    Value::Null
                },
            });
            for (name, phase) in phases {
                events.push(Event::PhaseStarted {
                    phase: name.clone(),
                    context: phase.context.clone(),
                    candidates: phase.keys.clone(),
                });
                for (candidate, outcome) in phase.outcomes.iter().enumerate() {
                    if let Some(outcome) = outcome {
                        events.push(Event::Outcome {
                            phase: name.clone(),
                            candidate,
                            key: phase.keys[candidate].clone(),
                            outcome: outcome.clone(),
                        });
                    }
                }
                if phase.complete {
                    events.push(Event::PhaseCompleted {
                        phase: name.clone(),
                    });
                }
            }
        }
        if self.complete {
            events.push(Event::CampaignCompleted);
        }
        Some(events)
    }
}

struct Log {
    state: State,
    file: File,
    write_failed: bool,
}

impl Log {
    fn append(&mut self, event: Event) -> Result<()> {
        ensure!(!self.write_failed, "a previous checkpoint write failed");
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        self.state.apply(event)?;
        let written = self
            .file
            .write_all(&line)
            .and_then(|()| self.file.sync_data());
        self.write_failed = written.is_err();
        written.context("persisting checkpoint record")
    }
}

/// Serializes progress from all worker threads. The caller holds the work-directory
/// lock for this file's entire lifetime, including recovery on open.
pub(crate) struct Checkpoint {
    log: Mutex<Log>,
    applied: AtomicUsize,
}

pub(crate) struct Phase<'a> {
    checkpoint: &'a Checkpoint,
    phase: String,
    epoch: usize,
    reused: usize,
    pending: usize,
}

impl Checkpoint {
    /// Opens the log at `path`, creating it if need be, and compacts it to what a later
    /// run can use ([`State::compacted`]), so that it does not grow with every campaign.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let load = || -> Result<Self> {
            remove_staged_leftovers(path);
            match fs::symlink_metadata(path) {
                Ok(metadata) => check_file(&metadata)?,
                // tmt:ignore whatever else keeps the path from being inspected keeps it from being opened below
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            // tmt:ignore the check before the open refuses the same file; this one closes the race with a replacement of the path, which a test cannot provoke
            check_file(&file.metadata()?)?;
            // tmt:ignore as above: differs from the first check only if the path is replaced while it is opened
            check_file(&fs::symlink_metadata(path)?)?;
            let state = recover(&file)?;
            let (file, state) = match compact(path, &state, file.metadata()?.len())? {
                Some(compacted) => {
                    check_file(&compacted.metadata()?)?;
                    let state = recover(&compacted)?;
                    (compacted, state)
                }
                None => (file, state),
            };
            Ok(Self {
                log: Mutex::new(Log {
                    state,
                    file,
                    write_failed: false,
                }),
                applied: AtomicUsize::new(0),
            })
        };
        load().with_context(|| format!("opening checkpoint {}", path.display()))
    }

    pub(crate) fn applied(&self) -> usize {
        self.applied.load(Ordering::Relaxed)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Log>> {
        let log = self
            .log
            .lock()
            .map_err(|_| anyhow::anyhow!("checkpoint writer panicked"))?;
        ensure!(!log.write_failed, "a previous checkpoint write failed");
        Ok(log)
    }

    pub(crate) fn start(&self, context: &str, metadata: Value) -> Result<()> {
        self.lock()?.append(Event::CampaignStarted {
            context: context.to_owned(),
            metadata,
        })
    }

    pub(crate) fn begin(&self, phase: &str, context: &str, keys: Vec<String>) -> Result<Phase<'_>> {
        let mut log = self.lock()?;
        let campaign = log.state.running()?;
        let previous = log.state.phases.get(phase).filter(|previous| {
            previous.campaign == campaign && previous.context == context && previous.keys == keys
        });
        let (event, reused, pending) = if let Some(previous) = previous {
            let pending = previous.pending();
            let reused = keys.len() - pending;
            (
                Event::PhaseResumed {
                    phase: phase.to_owned(),
                    reused,
                    pending,
                },
                reused,
                pending,
            )
        } else {
            let pending = keys.len();
            (
                Event::PhaseStarted {
                    phase: phase.to_owned(),
                    context: context.to_owned(),
                    candidates: keys,
                },
                0,
                pending,
            )
        };
        log.append(event)?;
        Ok(Phase {
            checkpoint: self,
            phase: phase.to_owned(),
            epoch: log.state.epoch,
            reused,
            pending,
        })
    }

    pub(crate) fn finish(&self) -> Result<()> {
        self.lock()?.append(Event::CampaignCompleted)
    }

    pub(crate) fn finish_if_complete(&self) -> Result<bool> {
        let mut log = self.lock()?;
        log.state.running()?;
        if !log
            .state
            .active
            .iter()
            .all(|name| log.state.phases[name].complete)
        {
            return Ok(false);
        }
        log.append(Event::CampaignCompleted)?;
        Ok(true)
    }
}

impl Phase<'_> {
    pub(crate) fn reused(&self) -> usize {
        self.reused
    }

    pub(crate) fn pending(&self) -> usize {
        self.pending
    }

    pub(crate) fn mark_reused(&self) {
        self.checkpoint.applied.fetch_add(1, Ordering::Relaxed);
    }

    fn lock(&self) -> Result<MutexGuard<'_, Log>> {
        let log = self.checkpoint.lock()?;
        ensure!(
            log.state.epoch == self.epoch,
            "checkpoint phase belongs to a previous campaign"
        );
        Ok(log)
    }

    pub(crate) fn get<T: DeserializeOwned>(&self, index: usize) -> Result<Option<T>> {
        let log = self.lock()?;
        let phase = log.state.phase(&self.phase)?;
        phase.key(index)?;
        phase.outcomes[index]
            .as_ref()
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .with_context(|| format!("decoding checkpoint outcome for candidate {index}"))
    }

    pub(crate) fn record(&self, index: usize, outcome: &impl Serialize) -> Result<()> {
        let mut log = self.lock()?;
        let key = log.state.phase(&self.phase)?.key(index)?.to_owned();
        log.append(Event::Outcome {
            phase: self.phase.clone(),
            candidate: index,
            key,
            outcome: serde_json::to_value(outcome)?,
        })
    }

    #[cfg(test)]
    pub(crate) fn finish(&self) -> Result<()> {
        self.lock()?.append(Event::PhaseCompleted {
            phase: self.phase.clone(),
        })
    }

    pub(crate) fn finish_if_complete(&self) -> Result<bool> {
        let mut log = self.lock()?;
        if log.state.phase(&self.phase)?.pending() > 0 {
            return Ok(false);
        }
        log.append(Event::PhaseCompleted {
            phase: self.phase.clone(),
        })?;
        Ok(true)
    }
}

/// The name a compaction stages the log at `path` under starts with this, followed by
/// `<pid>-<nanoseconds>`.
fn staged_prefix(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!(".{name}.tmt-compacting-")
}

fn staged_path(path: &Path) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    path.with_file_name(format!(
        "{}{}-{nanos}",
        staged_prefix(path),
        std::process::id()
    ))
}

/// Removes what a compaction cut short left beside the log: regular files named as
/// [`staged_path`] names them, nothing else.
fn remove_staged_leftovers(path: &Path) {
    let prefix = staged_prefix(path);
    let Ok(entries) = fs::read_dir(log_directory(path)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        let staged_name = rest.split_once('-').is_some_and(|(pid, nanos)| {
            [pid, nanos]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        });
        if staged_name && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn log_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// Replaces the log at `path`, `length` bytes long and recovered into `state`, by the
/// records [`State::compacted`] gives where they are shorter, and returns the new log,
/// opened at its start: `None` where the log is left as it is. The compacted log is on
/// disk, with the log's permissions, under another name before it replaces the log by a
/// rename, so a crash leaves one or the other whole. Compacting is best effort: where the
/// new log cannot be written, the old one is kept.
fn compact(path: &Path, state: &State, length: u64) -> Result<Option<File>> {
    let Some(events) = state.compacted() else {
        return Ok(None);
    };
    let mut records = HEADER.to_vec();
    for event in events {
        records.extend(serde_json::to_vec(&event)?);
        records.push(b'\n');
    }
    if records.len() as u64 >= length {
        return Ok(None);
    }
    let permissions = fs::metadata(path)?.permissions();
    let staged = staged_path(path);
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    // Readable by its owner alone until it has the log's permissions.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&staged).and_then(|mut file| {
        file.write_all(&records)?;
        file.set_permissions(permissions)?;
        // tmt:ignore durability across a power loss, which a test cannot observe
        file.sync_all()?;
        // tmt:ignore a rename that fails yet is done (NFS after a server restart), which a test cannot provoke
        if let Err(err) = fs::rename(&staged, path)
            && !names_file(path, &file)
        {
            return Err(err);
        }
        Ok(file)
    });
    let mut file = match written {
        Ok(file) => file,
        // tmt:ignore a disk that refuses the compacted log, which a test cannot provoke
        Err(_) => {
            let _ = fs::remove_file(&staged);
            return Ok(None);
        }
    };
    crate::baseline::sync_directory(log_directory(path));
    file.seek(SeekFrom::Start(0))?;
    Ok(Some(file))
}

/// Whether `path` names the file `file` has open.
fn names_file(path: &Path, file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        match (fs::symlink_metadata(path), file.metadata()) {
            (Ok(at), Ok(open)) => at.dev() == open.dev() && at.ino() == open.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, file);
        false
    }
}

fn check_file(metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_file(),
        "checkpoint must be a regular file, not a symbolic link"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(metadata.nlink() == 1, "checkpoint must not have hard links");
    }
    Ok(())
}

/// Reads a file that was just opened, so reading starts at its beginning.
fn recover(mut file: &File) -> Result<State> {
    let mut state = State::default();
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut offset = 0;
    let mut row = 1;
    loop {
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        if bytes == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            ensure!(
                offset > 0 || HEADER.starts_with(&line),
                "file is not a TMT checkpoint"
            );
            file.set_len(offset)?;
            // tmt:ignore durability across a power loss, which a test cannot observe
            file.sync_data()?;
            break;
        }
        let event = serde_json::from_slice(&line)
            .with_context(|| format!("reading checkpoint record {row}"))?;
        if offset == 0 {
            ensure!(
                matches!(event, Event::Format { version: VERSION }),
                "unsupported TMT checkpoint format"
            );
        } else {
            state
                .apply(event)
                .with_context(|| format!("replaying checkpoint record {row}"))?;
        }
        offset += bytes as u64;
        row += 1;
    }
    file.seek(SeekFrom::End(0))?;
    if offset == 0 {
        file.write_all(HEADER)?;
        // tmt:ignore durability across a power loss, which a test cannot observe
        file.sync_data()?;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("tmt-checkpoint-test-{}-{n}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("checkpoint.jsonl")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn keys(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn events(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn checkpoint_reuses_only_the_identical_ordered_campaign() {
        // The generated strength-three matrix includes the mandatory seed rows.
        const CASES: &[(&str, &str, &str)] = &[
            ("Empty", "Exact", "Serial"),
            ("Torn", "Exact", "Parallel"),
            ("Complete", "Inventory", "Parallel"),
            ("Complete", "Phase", "Parallel"),
            ("Partial", "Campaign", "Serial"),
            ("Partial", "Phase", "Serial"),
            ("Complete", "Exact", "Parallel"),
            ("Partial", "Exact", "Serial"),
            ("Torn", "Phase", "Parallel"),
            ("Partial", "Inventory", "Parallel"),
            ("Torn", "Exact", "Serial"),
            ("Empty", "Exact", "Parallel"),
            ("Torn", "Campaign", "Parallel"),
            ("Partial", "Inventory", "Serial"),
            ("Partial", "Campaign", "Parallel"),
            ("Complete", "Inventory", "Serial"),
            ("Partial", "Exact", "Parallel"),
            ("Complete", "Exact", "Serial"),
            ("Torn", "Inventory", "Serial"),
            ("Partial", "Phase", "Parallel"),
            ("Torn", "Campaign", "Serial"),
            ("Torn", "Inventory", "Parallel"),
            ("Torn", "Phase", "Serial"),
            ("Complete", "Campaign", "Serial"),
            ("Complete", "Campaign", "Parallel"),
            ("Complete", "Phase", "Serial"),
        ];
        for &(history, identity, workers) in CASES {
            let dir = Scratch::new();
            let path = dir.path();
            if history != "Empty" {
                let log = Checkpoint::open(&path).unwrap();
                log.start("settings", json!({"package":"demo"})).unwrap();
                let phase = log.begin("probe", "trace", keys(&["a", "b", "c"])).unwrap();
                phase.record(0, &1).unwrap();
                if history == "Complete" {
                    phase.record(1, &2).unwrap();
                    phase.record(2, &3).unwrap();
                    phase.finish().unwrap();
                    log.finish().unwrap();
                }
            }
            if history == "Torn" {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap()
                    .write_all(br#"{"event":"outcom"#)
                    .unwrap();
            }
            let log = Checkpoint::open(&path).unwrap();
            let campaign = if identity == "Campaign" {
                "other"
            } else {
                "settings"
            };
            let context = if identity == "Phase" {
                "other"
            } else {
                "trace"
            };
            let candidates = if identity == "Inventory" {
                keys(&["b", "a", "c"])
            } else {
                keys(&["a", "b", "c"])
            };
            log.start(campaign, json!({"package":"demo"})).unwrap();
            let phase = log.begin("probe", context, candidates).unwrap();
            let reused = match (identity, history) {
                ("Exact", "Complete") => 3,
                ("Exact", "Partial" | "Torn") => 1,
                _ => 0,
            };
            assert_eq!(
                phase.get::<usize>(0).unwrap(),
                (reused > 0).then_some(1),
                "{history} {identity}"
            );
            assert_eq!(
                phase.get::<usize>(1).unwrap(),
                (reused == 3).then_some(2),
                "{history} {identity}"
            );
            assert!(
                events(&path).last().unwrap()["event"] != "campaign_completed",
                "{history} {identity}"
            );
            if workers == "Serial" {
                for index in reused..3 {
                    phase.record(index, &(index + 1)).unwrap();
                }
            } else {
                std::thread::scope(|scope| {
                    for index in reused..3 {
                        let phase = &phase;
                        scope.spawn(move || phase.record(index, &(index + 1)).unwrap());
                    }
                });
            }
            let outcomes: Vec<_> = (0..3).map(|i| phase.get::<usize>(i).unwrap()).collect();
            assert_eq!(outcomes, [Some(1), Some(2), Some(3)]);
            assert!(log.finish().is_err());
            phase.finish().unwrap();
            log.finish().unwrap();
            assert_eq!(events(&path).last().unwrap()["event"], "campaign_completed");
        }
    }

    #[test]
    fn checkpoint_rejects_invalid_transitions_without_losing_valid_results() {
        let dir = Scratch::new();
        let path = dir.path();
        let log = Checkpoint::open(&path).unwrap();
        assert!(log.begin("probe", "trace", keys(&["a"])).is_err());
        log.start("settings", Value::Null).unwrap();
        let phase = log.begin("probe", "trace", keys(&["a"])).unwrap();
        assert!(phase.finish().is_err());
        assert!(phase.record(1, &1).is_err());
        phase.record(0, &17).unwrap();
        assert!(phase.record(0, &3).is_err());
        assert_eq!(phase.get::<u8>(0).unwrap(), Some(17));
        assert!(log.begin("probe", "trace", keys(&["a"])).is_err());
        phase.finish().unwrap();
        assert!(phase.record(0, &3).is_err());
        log.finish().unwrap();

        log.start("settings", Value::Null).unwrap();
        let new_phase = log.begin("probe", "trace", keys(&["a"])).unwrap();
        assert!(phase.get::<u8>(0).is_err());
        assert_eq!(new_phase.get::<u8>(0).unwrap(), Some(17));
    }

    #[test]
    fn checkpoint_reports_the_later_phase_pending_after_resuming() {
        let dir = Scratch::new();
        let path = dir.path();
        let candidates = || keys(&["a", "b"]);
        {
            let log = Checkpoint::open(&path).unwrap();
            log.start("settings", Value::Null).unwrap();
            let probe = log.begin("probe", "build", candidates()).unwrap();
            probe.record(0, &10).unwrap();
            probe.record(1, &11).unwrap();
            probe.finish().unwrap();
            let source = log.begin("source", "build", candidates()).unwrap();
            source.record(1, &21).unwrap();
        }
        let log = Checkpoint::open(&path).unwrap();
        log.start("settings", Value::Null).unwrap();
        let probe = log.begin("probe", "build", candidates()).unwrap();
        probe.finish().unwrap();
        let source = log.begin("source", "build", candidates()).unwrap();
        assert_eq!(probe.get::<u8>(0).unwrap(), Some(10));
        assert_eq!(probe.get::<u8>(1).unwrap(), Some(11));
        assert_eq!(source.get::<u8>(0).unwrap(), None);
        assert_eq!(source.get::<u8>(1).unwrap(), Some(21));
        assert_eq!(
            events(&path).last().unwrap(),
            &json!({"event":"phase_resumed", "phase":"source", "reused":1, "pending":1})
        );
        assert!(log.finish().is_err());
        source.record(0, &20).unwrap();
        source.finish().unwrap();
        log.finish().unwrap();
    }

    #[test]
    fn checkpoint_can_recover_an_interrupted_format_header() {
        let dir = Scratch::new();
        let path = dir.path();
        fs::write(&path, &HEADER[..HEADER.len() - 2]).unwrap();
        let log = Checkpoint::open(&path).unwrap();
        log.start("settings", Value::Null).unwrap();
        assert_eq!(
            events(&path).first().unwrap(),
            &json!({"event":"format", "version":VERSION})
        );
    }

    #[test]
    fn checkpoint_preserves_other_files_and_complete_invalid_rows() {
        let dir = Scratch::new();
        let path = dir.path();
        for invalid in [
            b"unrelated file".as_slice(),
            b"{\"event\":\"format\",\"version\":2}\n",
            b"{\"event\":\"format\",\"version\":1}\ninvalid\n",
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(Checkpoint::open(&path).is_err());
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
    }

    #[test]
    #[cfg(unix)]
    fn checkpoint_rejects_symbolic_and_hard_links() {
        let dir = Scratch::new();
        let path = dir.path();
        let outside = dir.0.join("keep");
        fs::write(&outside, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(Checkpoint::open(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&outside, &path).unwrap();
        assert!(Checkpoint::open(&path).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"unchanged");
    }

    #[test]
    #[cfg(unix)]
    fn checkpoint_rejects_links_to_a_file_that_would_open_as_a_checkpoint() {
        let dir = Scratch::new();
        let path = dir.path();
        let outside = dir.0.join("other.jsonl");
        // The other file is a checkpoint of its own: only the link is wrong.
        Checkpoint::open(&outside)
            .unwrap()
            .start("settings", Value::Null)
            .unwrap();
        let before = fs::read(&outside).unwrap();
        let refused = |reason: &str| {
            let error = Checkpoint::open(&path).err().expect("opened a link");
            assert!(format!("{error:#}").contains(reason), "{error:#}");
            assert_eq!(fs::read(&outside).unwrap(), before);
        };

        std::os::unix::fs::symlink(&outside, &path).unwrap();
        refused("not a symbolic link");
        fs::remove_file(&path).unwrap();

        fs::hard_link(&outside, &path).unwrap();
        refused("must not have hard links");
        fs::remove_file(&path).unwrap();

        // A link to nothing must not create the file it names.
        let missing = dir.0.join("missing.jsonl");
        std::os::unix::fs::symlink(&missing, &path).unwrap();
        refused("not a symbolic link");
        assert!(fs::symlink_metadata(&missing).is_err());
        fs::remove_file(&path).unwrap();

        fs::create_dir(&path).unwrap();
        refused("must be a regular file");
        assert!(path.is_dir());
    }

    #[test]
    fn checkpoint_completes_only_a_running_campaign_and_only_once() {
        let dir = Scratch::new();
        let path = dir.path();
        let log = Checkpoint::open(&path).unwrap();
        assert!(log.finish().is_err());
        assert_eq!(events(&path).len(), 1, "only the format record");

        log.start("settings", Value::Null).unwrap();
        log.finish().unwrap();
        assert!(log.finish().is_err());
        // A completed campaign takes no further phase, in this run or the next.
        assert!(log.begin("probe", "trace", keys(&["a"])).is_err());
        drop(log);
        let log = Checkpoint::open(&path).unwrap();
        assert!(log.begin("probe", "trace", keys(&["a"])).is_err());
        assert!(log.finish().is_err());
        let recorded: Vec<_> = events(&path)
            .iter()
            .map(|event| event["event"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            recorded,
            ["format", "campaign_started", "campaign_completed"]
        );
    }

    #[test]
    fn checkpoint_reports_a_candidate_it_does_not_have() {
        let dir = Scratch::new();
        let log = Checkpoint::open(&dir.path()).unwrap();
        log.start("settings", Value::Null).unwrap();
        let phase = log.begin("probe", "trace", keys(&["a"])).unwrap();
        phase.record(0, &7).unwrap();
        let error = phase.get::<u8>(1).unwrap_err();
        assert!(error.to_string().contains("no candidate 1"), "{error:#}");
        assert_eq!(phase.get::<u8>(0).unwrap(), Some(7));
    }

    #[test]
    fn checkpoint_is_unusable_after_a_record_could_not_be_written() {
        let dir = Scratch::new();
        let path = dir.path();
        let log = Checkpoint::open(&path).unwrap();
        log.start("settings", Value::Null).unwrap();
        let phase = log.begin("probe", "trace", keys(&["a", "b"])).unwrap();
        phase.record(0, &1).unwrap();
        let persisted = fs::read(&path).unwrap();

        // A handle that cannot write stands in for a full disk.
        log.log.lock().unwrap().file = File::open(&path).unwrap();
        let error = phase.record(1, &2).unwrap_err();
        assert!(
            error.to_string().contains("persisting checkpoint record"),
            "{error:#}"
        );
        // The outcome that is not on disk must not be handed out as recorded.
        for error in [
            phase.get::<u8>(1).map(drop).unwrap_err(),
            phase.get::<u8>(0).map(drop).unwrap_err(),
            phase.finish().unwrap_err(),
            log.finish().unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("previous checkpoint write failed"),
                "{error:#}"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), persisted);
    }

    #[test]
    fn checkpoint_names_the_record_that_cannot_be_read_or_replayed() {
        let dir = Scratch::new();
        let path = dir.path();
        let started = r#"{"event":"campaign_started","context":"settings","metadata":null}"#;
        let completed = r#"{"event":"campaign_completed"}"#;
        let header = std::str::from_utf8(HEADER).unwrap();
        for (rows, expected) in [
            (format!("{header}invalid\n"), "reading checkpoint record 2"),
            (
                format!("{header}{started}\ninvalid\n"),
                "reading checkpoint record 3",
            ),
            (
                format!("{header}{started}\n{started}\n{header}"),
                "replaying checkpoint record 4",
            ),
            (
                format!("{header}{completed}\n"),
                "replaying checkpoint record 2",
            ),
        ] {
            fs::write(&path, &rows).unwrap();
            let error = Checkpoint::open(&path).err().expect("opened invalid rows");
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert_eq!(fs::read_to_string(&path).unwrap(), rows);
        }
    }

    #[test]
    fn partial_phase_leaves_checkpoint_resumable_until_all_candidates_finish() {
        let dir = Scratch::new();
        let path = dir.path();
        let keys = || vec!["a".to_string(), "b".to_string()];

        // First run records candidate 0 and leaves candidate 1 unrecorded (e.g. Outcome::Unable).
        let log = Checkpoint::open(&path).unwrap();
        log.start("ctx", json!({})).unwrap();
        let phase = log.begin("source", "phase-ctx", keys()).unwrap();
        phase.record(0, &1u8).unwrap();
        assert!(!phase.finish_if_complete().unwrap());
        assert!(!log.finish_if_complete().unwrap());
        drop(phase);
        drop(log);

        // Reopening resumes candidate 0 and lets candidate 1 complete the phase and campaign.
        let log = Checkpoint::open(&path).unwrap();
        log.start("ctx", json!({})).unwrap();
        let phase = log.begin("source", "phase-ctx", keys()).unwrap();
        assert_eq!(phase.get::<u8>(0).unwrap(), Some(1));
        assert_eq!(phase.get::<u8>(1).unwrap(), None);
        phase.record(1, &2u8).unwrap();
        assert!(phase.finish_if_complete().unwrap());
        assert!(log.finish_if_complete().unwrap());
    }

    /// What a later run can see of a recovered log: the campaign started last, whether it
    /// completed, its active phases, and every phase recorded (with its campaign).
    #[allow(clippy::type_complexity)]
    fn seen(
        state: &State,
    ) -> (
        Option<String>,
        bool,
        BTreeSet<String>,
        BTreeMap<String, (String, String, Vec<String>, Vec<Option<Value>>, bool)>,
    ) {
        let phases = state
            .phases
            .iter()
            .map(|(name, phase)| {
                (
                    name.clone(),
                    (
                        phase.campaign.clone(),
                        phase.context.clone(),
                        phase.keys.clone(),
                        phase.outcomes.clone(),
                        phase.complete,
                    ),
                )
            })
            .collect();
        (
            state.campaign.clone(),
            state.complete,
            state.active.clone(),
            phases,
        )
    }

    fn replay(bytes: &[u8]) -> State {
        let dir = Scratch::new();
        let copy = dir.0.join("copy.jsonl");
        fs::write(&copy, bytes).unwrap();
        recover(&File::options().read(true).write(true).open(&copy).unwrap()).unwrap()
    }

    /// One run: the campaign it starts, the phases it begins with how many of their
    /// three candidates it records, and whether it completes the campaign if it can.
    type Run = (&'static str, &'static [(&'static str, usize)], bool);

    fn play(path: &Path, runs: &[Run]) {
        for &(campaign, phases, finish) in runs {
            let log = Checkpoint::open(path).unwrap();
            log.start(campaign, json!({"campaign": campaign})).unwrap();
            for &(name, recorded) in phases {
                let phase = log.begin(name, "ctx", keys(&["a", "b", "c"])).unwrap();
                for index in 0..recorded {
                    if phase.get::<usize>(index).unwrap().is_none() {
                        phase.record(index, &index).unwrap();
                    }
                }
                phase.finish_if_complete().unwrap();
            }
            if finish {
                log.finish_if_complete().unwrap();
            }
        }
    }

    /// Histories of every kind the log can have: phases of earlier campaigns, a campaign
    /// started twice, phases completed and not, a completed campaign.
    const HISTORIES: &[(&str, &[Run])] = &[
        (
            "one campaign",
            &[("one", &[("probe", 3), ("source", 1)], false)],
        ),
        (
            "an earlier campaign",
            &[
                ("one", &[("probe", 3), ("source", 2), ("witness", 1)], true),
                ("two", &[("probe", 1)], false),
            ],
        ),
        (
            "the same campaign twice",
            &[
                ("one", &[("probe", 3), ("source", 1)], false),
                ("one", &[("probe", 3)], false),
            ],
        ),
        (
            "back to an earlier campaign",
            &[
                ("one", &[("probe", 2), ("source", 2)], false),
                ("two", &[("probe", 3)], true),
                ("one", &[("source", 3)], true),
            ],
        ),
        (
            "a completed campaign",
            &[("one", &[("probe", 3), ("source", 3)], true)],
        ),
    ];

    /// Opening a log keeps what a later run can use: the last record of every phase, the
    /// campaign started last and what of it is active and complete.
    #[test]
    fn opening_a_checkpoint_compacts_it_to_what_a_later_run_can_use() {
        for torn in [false, true] {
            let dir = Scratch::new();
            for &(name, history) in HISTORIES {
                let path = dir.path();
                let _ = fs::remove_file(&path);
                play(&path, history);
                if torn {
                    fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .unwrap()
                        .write_all(br#"{"event":"outc"#)
                        .unwrap();
                }
                let before = fs::read(&path).unwrap();
                let expected = seen(&replay(&before));
                let log = Checkpoint::open(&path).unwrap();
                assert_eq!(seen(&log.log.lock().unwrap().state), expected, "{name}");
                drop(log);
                let after = fs::read(&path).unwrap();
                assert!(after.len() <= before.len(), "{name}");
                assert_eq!(seen(&replay(&after)), expected, "{name}");
                // A campaign is started again only for a phase recorded under it, and the
                // last one with what it was started with.
                let current = expected.0.clone().unwrap();
                let owners: BTreeSet<&str> =
                    expected.3.values().map(|phase| phase.0.as_str()).collect();
                let started: Vec<_> = events(&path)
                    .into_iter()
                    .filter(|event| event["event"] == "campaign_started")
                    .collect();
                assert_eq!(
                    started.last().unwrap()["context"],
                    current.as_str(),
                    "{name}"
                );
                assert_eq!(
                    started.last().unwrap()["metadata"],
                    json!({"campaign": current}),
                    "{name}"
                );
                for event in &started {
                    let context = event["context"].as_str().unwrap();
                    assert!(context == current || owners.contains(context), "{name}");
                }
                // A log that is compact already is left alone, not written anew.
                #[cfg(unix)]
                let inode = |path: &Path| {
                    use std::os::unix::fs::MetadataExt as _;
                    fs::metadata(path).unwrap().ino()
                };
                #[cfg(unix)]
                let before_reopen = inode(&path);
                Checkpoint::open(&path).unwrap();
                assert_eq!(fs::read(&path).unwrap(), after, "{name}");
                #[cfg(unix)]
                assert_eq!(inode(&path), before_reopen, "{name}");
                let left: Vec<_> = fs::read_dir(&dir.0)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .filter(|file| file != "checkpoint.jsonl")
                    .collect();
                assert!(left.is_empty(), "{name}: {left:?}");
            }
        }
    }

    /// Runs that change the campaign each time do not make the log grow.
    #[test]
    fn a_checkpoint_does_not_grow_with_the_campaigns_it_has_seen() {
        let dir = Scratch::new();
        let path = dir.path();
        let mut sizes = vec![];
        for round in 0..8 {
            let log = Checkpoint::open(&path).unwrap();
            sizes.push(fs::metadata(&path).unwrap().len());
            let campaign = format!("campaign-{round}");
            log.start(&campaign, Value::Null).unwrap();
            let phase = log.begin("probe", "ctx", keys(&["a", "b"])).unwrap();
            phase.record(0, &round).unwrap();
            phase.record(1, &round).unwrap();
            phase.finish().unwrap();
            log.finish().unwrap();
        }
        assert!(sizes[2..].iter().all(|size| *size == sizes[2]), "{sizes:?}");
    }

    /// A crash while the compacted log is staged leaves the log as it was; the staged
    /// file left behind is removed by the next open, which compacts again.
    #[test]
    fn a_compaction_cut_short_leaves_the_log_and_its_leftover_is_removed() {
        let dir = Scratch::new();
        let path = dir.path();
        {
            let log = Checkpoint::open(&path).unwrap();
            log.start("one", Value::Null).unwrap();
            let phase = log.begin("probe", "ctx", keys(&["a"])).unwrap();
            phase.record(0, &1).unwrap();
            log.start("two", Value::Null).unwrap();
            let phase = log.begin("probe", "ctx", keys(&["a", "b"])).unwrap();
            phase.record(1, &2).unwrap();
        }
        let staged = dir.0.join(".checkpoint.jsonl.tmt-compacting-123-456");
        fs::write(&staged, br#"{"event":"format","ver"#).unwrap();
        // Files that are not what a compaction stages are not touched.
        let others = [
            "checkpoint.jsonl.compacting",
            ".checkpoint.jsonl.tmt-compacting-",
            ".checkpoint.jsonl.tmt-compacting-1-x",
            ".other.jsonl.tmt-compacting-1-2",
        ];
        for other in others {
            fs::write(dir.0.join(other), "mine").unwrap();
        }
        let log = Checkpoint::open(&path).unwrap();
        assert!(!staged.exists());
        for other in others {
            assert_eq!(fs::read_to_string(dir.0.join(other)).unwrap(), "mine");
        }
        log.start("two", Value::Null).unwrap();
        let phase = log.begin("probe", "ctx", keys(&["a", "b"])).unwrap();
        assert_eq!(phase.reused(), 1);
        assert_eq!(phase.get::<u8>(1).unwrap(), Some(2));
        assert!(!fs::read_to_string(&path).unwrap().contains("\"one\""));
    }

    /// A run of another campaign that begins no phase (a scope with nothing to evaluate)
    /// does not take from the next run the phases it can resume.
    #[test]
    fn a_campaign_without_phases_leaves_the_others_resumable() {
        let dir = Scratch::new();
        let path = dir.path();
        play(&path, &[("one", &[("probe", 3), ("source", 1)], false)]);
        play(&path, &[("two", &[], true)]);
        let log = Checkpoint::open(&path).unwrap();
        log.start("one", Value::Null).unwrap();
        let probe = log.begin("probe", "ctx", keys(&["a", "b", "c"])).unwrap();
        assert_eq!(probe.reused(), 3);
        let source = log.begin("source", "ctx", keys(&["a", "b", "c"])).unwrap();
        assert_eq!(source.reused(), 1);
    }

    /// Compacting keeps the log's permissions.
    #[cfg(unix)]
    #[test]
    fn compacting_a_checkpoint_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = Scratch::new();
        let path = dir.path();
        play(
            &path,
            &[
                ("one", &[("probe", 3)], true),
                ("two", &[("probe", 3)], true),
            ],
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let before = fs::read(&path).unwrap();
        let log = Checkpoint::open(&path).unwrap();
        assert!(fs::read(&path).unwrap().len() < before.len());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The log opened is the one at the path.
        log.start("two", Value::Null).unwrap();
        assert_eq!(events(&path).last().unwrap()["event"], "campaign_started");
    }
}
