//! Durable outcomes for one campaign, under the caller's work-directory lock, or under a
//! lock of its own where the user names the file ([`Checkpoint::open_named`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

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
    /// When each campaign was started last (by `epoch`), and what with.
    started: BTreeMap<String, (usize, Value)>,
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
                self.epoch += 1;
                self.started.insert(context.clone(), (self.epoch, metadata));
                self.campaign = Some(context);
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

/// Where a campaign comes in a compacted log: by what it has, when it was started last,
/// and its digest.
type Place<'a> = (u8, usize, &'a str);

impl State {
    /// The records that replay to what a later run can use of this state: the last
    /// record of every phase (a phase begun anew replaced the one before it), each under
    /// a start of its campaign, then the campaign started last, the phases it began and
    /// whether it completed. `None` before any campaign started.
    ///
    /// Phases of earlier campaigns are kept: a later run that starts one of them again
    /// resumes them. The log then holds at most one record per phase and candidate. Their
    /// campaigns keep their order and what they were started with: in a file for several
    /// packages a run looks for the last one of its own package, to say what changed since.
    /// That one is kept for every package, also where it began no phase.
    fn compacted(&self) -> Option<Vec<Event>> {
        let campaign = self.campaign.as_ref()?;
        let started = |owner: &str| self.started.get(owner).map_or(0, |(epoch, _)| *epoch);
        let mut groups: BTreeMap<Place<'_>, Vec<(&String, &PhaseState)>> = BTreeMap::new();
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
                .entry((order, started(&phase.campaign), phase.campaign.as_str()))
                .or_default()
                .push((name, phase));
        }
        let mut last_of: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
        for (owner, (epoch, metadata)) in &self.started {
            if let Some(package) = metadata["package"].as_str() {
                let last = last_of.entry(package).or_default();
                *last = (*last).max((*epoch, owner));
            }
        }
        for (epoch, owner) in last_of.into_values() {
            if owner != campaign {
                groups.entry((0, epoch, owner)).or_default();
            }
        }
        groups
            .entry((2, started(campaign), campaign.as_str()))
            .or_default();
        let mut events = vec![];
        for ((_, _, owner), phases) in groups {
            events.push(Event::CampaignStarted {
                context: owner.to_owned(),
                metadata: (self.started.get(owner))
                    .map_or(Value::Null, |(_, metadata)| metadata.clone()),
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
    file: Arc<File>,
    queued: Vec<u8>,
    syncing: bool,
    committed: u64,
    write_failed: bool,
}

impl Drop for Log {
    fn drop(&mut self) {
        crate::work_lock::unlock_open_file(&self.file);
    }
}

impl Log {
    fn append(&mut self, event: Event) -> Result<()> {
        ensure!(!self.write_failed, "a previous checkpoint write failed");
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        self.state.apply(event)?;
        let written = (&*self.file)
            .write_all(&line)
            .and_then(|()| self.file.sync_data());
        self.write_failed = written.is_err();
        written.context("persisting checkpoint record")
    }
}

/// The files that belong to the checkpoint at `path`, itself included: none of them is
/// part of the program under test.
pub fn files_of(path: &Path) -> Vec<PathBuf> {
    vec![path.to_path_buf(), crate::campaign_identity::key_path(path)]
}

/// Whether `candidate` is the checkpoint at `path` or one of the files beside it.
pub(crate) fn is_file_of(path: &Path, candidate: &Path) -> bool {
    candidate.parent() == path.parent()
        && (files_of(path).iter().any(|file| file == candidate)
            || candidate
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&staged_prefix(path))))
}

/// A path for a message, whole, without anything that a terminal would act on.
fn shown_path(path: &Path) -> String {
    crate::report::code_span(&crate::report::sanitize_inline(&path.display().to_string()))
}

/// Checks the FILE of `--checkpoint FILE` before anything is built: it is a regular file,
/// or there is none yet and a directory to make it in. Nothing is opened, so a pipe
/// cannot block here, and no link is followed.
pub fn check_named(path: &Path) -> Result<()> {
    let shown = shown_path(path);
    if path.as_os_str().is_empty() {
        bail!("--checkpoint: the file name must not be empty");
    }
    // Such a file is deleted as what an interrupted run of another checkpoint left.
    ensure!(
        !has_staged_name(path),
        "--checkpoint {shown}: names with `{STAGED_MARK}` are those of the tool's temporary files; choose another name"
    );
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => bail!(
            "--checkpoint {shown} is a directory; the value after --checkpoint is the file to keep results in (give the directory to analyse before it, or with --dir)"
        ),
        Ok(metadata) => {
            check_file(&metadata).with_context(|| format!("--checkpoint {shown}"))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && path.file_name().is_some() => {}
        Err(err) => return Err(err).with_context(|| format!("--checkpoint {shown}")),
    }
    let parent = log_directory(path);
    ensure!(
        fs::metadata(parent).is_ok_and(|metadata| metadata.is_dir()),
        "--checkpoint {shown}: {} is not a directory",
        shown_path(parent)
    );
    // Taking the lock of a work directory writes there, before the directory is known to
    // be that of this run.
    let directory = fs::canonicalize(parent)?;
    ensure!(
        directory.file_name() != Some(crate::work_lock::LOCK_DIRECTORY.as_ref()),
        "--checkpoint {shown} is inside the work directory, whose files are the tool's own; keep it elsewhere"
    );
    // Raw keys have no header. Check the file before excluding it from the working copy.
    let key = crate::campaign_identity::key_path(path);
    ensure!(
        crate::campaign_identity::may_be_key(&key),
        "--checkpoint {shown}: {} is in the way, where the 32-byte key of the checkpoint goes (on Unix it must be yours, private and without hard links); choose another name, or delete it if it is what an interrupted run left there",
        shown_path(&key)
    );
    Ok(())
}

/// Opens the log at `path` for reading and appending, and creates it if need be. Neither
/// a link nor the other end of a pipe is waited for or followed.
fn open_log(path: &Path) -> Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    Ok(open_plainly(&mut options, path)?)
}

/// The text of the log at `path` as it is now, if that is still a regular file.
pub(crate) fn read_log(path: &Path) -> Option<String> {
    let file = open_plainly(File::options().read(true), path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    std::io::read_to_string(file).ok()
}

/// Opens `path` without following a link or waiting for the other end of a pipe.
pub(crate) fn open_plainly(options: &mut fs::OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use crate::open_flags::{O_NOFOLLOW, O_NONBLOCK};
        use std::os::unix::fs::OpenOptionsExt;
        let flags = O_NOFOLLOW | O_NONBLOCK;
        if flags != 0 {
            options.custom_flags(flags);
        }
    }
    options.open(path)
}

/// Takes the lock on an opened log, which is this process's until the file is closed.
/// `Ok(false)` where a run that had it has replaced the file meanwhile (it was compacted):
/// what is open then is no longer the log.
///
/// `needed` is false for the log in a work directory, whose lock the caller has: there
/// this one keeps out a run that names the log, as far as the file system has locks.
fn lock_log(path: &Path, file: &File, needed: bool) -> Result<bool> {
    match crate::work_lock::lock_open_file(file) {
        Ok(()) => {}
        Err(err) if crate::work_lock::contended(&err) => {
            bail!("another tmt run is using this checkpoint")
        }
        Err(err) if needed => return Err(err).context("locking the checkpoint"),
        Err(_) => return Ok(true),
    }
    Ok(!cfg!(unix) || names_file(path, file))
}

/// How often a log that was replaced between the open and the lock is opened again. One
/// more time is enough unless another run ends just then; a file system that gives one
/// file another number each time it is asked would never have done.
const LOCK_ATTEMPTS: usize = 64;

/// Calls `attempt` until it gives something, at most [`LOCK_ATTEMPTS`] times.
fn within_attempts<T>(mut attempt: impl FnMut() -> Result<Option<T>>) -> Result<Option<T>> {
    for _ in 0..LOCK_ATTEMPTS {
        if let Some(done) = attempt()? {
            return Ok(Some(done));
        }
    }
    Ok(None)
}

/// Opens the log at `path` and takes its lock (see [`lock_log`]).
fn open_locked(path: &Path, needed: bool) -> Result<File> {
    let locked = within_attempts(|| {
        let file = open_log(path)?;
        Ok(lock_log(path, &file, needed)?.then_some(file))
    })?;
    match locked {
        Some(file) => Ok(file),
        // tmt:ignore a file system whose files have no fixed number, which a test cannot provoke; the lock of the work directory is what counts here
        None if !needed => open_log(path),
        None => bail!(
            "the file is another one each time it is opened ({LOCK_ATTEMPTS} times): it is being replaced, or its file system does not number files reliably; keep the checkpoint on a local disk"
        ),
    }
}

/// Serializes progress from all worker threads. The lock on the file is held for its entire
/// lifetime, including recovery on open; for the log in a work directory the caller holds
/// that directory's lock as well.
pub(crate) struct Checkpoint {
    log: Mutex<Log>,
    flushed: Condvar,
    applied: AtomicUsize,
}

struct FlushGuard<'a> {
    checkpoint: &'a Checkpoint,
    armed: bool,
}

impl Drop for FlushGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut log = self
                .checkpoint
                .log
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            log.syncing = false;
            log.write_failed = true;
            self.checkpoint.flushed.notify_all();
        }
    }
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
        Self::open_with(path, false)
    }

    /// The same for a file that the user names. No work directory's lock covers it: two
    /// runs with work directories of their own can name one file, so a run that cannot
    /// lock the file itself does not go on.
    pub(crate) fn open_named(path: &Path) -> Result<Self> {
        check_named(path)?;
        Self::open_with(path, true)
    }

    fn open_with(path: &Path, named: bool) -> Result<Self> {
        let load = || -> Result<Self> {
            match fs::symlink_metadata(path) {
                Ok(metadata) => check_file(&metadata)?,
                // tmt:ignore whatever else keeps the path from being inspected keeps it from being opened below
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            let file = open_locked(path, named)?;
            // tmt:ignore the check before the open refuses the same file; this one closes the race with a replacement of the path, which a test cannot provoke
            check_file(&file.metadata()?)?;
            // tmt:ignore as above: differs from the first check only if the path is replaced while it is opened
            check_file(&fs::symlink_metadata(path)?)?;
            let state = recover(&file)?;
            // Only beside what is a checkpoint, and with its lock.
            remove_staged_leftovers(path);
            let (file, state) = match compact(path, &state, file.metadata()?.len(), named)? {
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
                    file: Arc::new(file),
                    queued: Vec::new(),
                    syncing: false,
                    committed: 0,
                    write_failed: false,
                }),
                flushed: Condvar::new(),
                applied: AtomicUsize::new(0),
            })
        };
        load().with_context(|| format!("opening checkpoint {}", path.display()))
    }

    pub(crate) fn applied(&self) -> usize {
        self.applied.load(Ordering::Relaxed)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Log>> {
        // State includes queued outcomes. Readers and transitions must see only durable ones.
        let log = self
            .flushed
            .wait_while(self.writer()?, |log| {
                !log.write_failed && (log.syncing || !log.queued.is_empty())
            })
            .map_err(|_| anyhow::anyhow!("checkpoint writer panicked"))?;
        ensure!(!log.write_failed, "a previous checkpoint write failed");
        Ok(log)
    }

    fn writer(&self) -> Result<MutexGuard<'_, Log>> {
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
        let outcome = serde_json::to_value(outcome)?;
        let mut log = self.checkpoint.writer()?;
        ensure!(
            log.state.epoch == self.epoch,
            "checkpoint phase belongs to a previous campaign"
        );
        let event = Event::Outcome {
            phase: self.phase.clone(),
            candidate: index,
            key: log.state.phase(&self.phase)?.key(index)?.to_owned(),
            outcome,
        };
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        log.state.apply(event)?;
        log.queued.extend_from_slice(&line);

        // An in-flight batch is already sealed. One waiter takes over as leader
        // after each sync, so a busy queue cannot hold the first caller forever.
        let target = log.committed + 1 + u64::from(log.syncing);
        let flushed = &self.checkpoint.flushed;
        while log.committed < target {
            ensure!(!log.write_failed, "a previous checkpoint write failed");
            if log.syncing {
                log = flushed
                    .wait(log)
                    .map_err(|_| anyhow::anyhow!("checkpoint writer panicked"))?;
                continue;
            }
            log.syncing = true;
            let batch = std::mem::take(&mut log.queued);
            let file = Arc::clone(&log.file);
            drop(log);
            let mut guard = FlushGuard {
                checkpoint: self.checkpoint,
                armed: true,
            };
            (&*file)
                .write_all(&batch)
                .and_then(|()| file.sync_data())
                .context("persisting checkpoint record")?;
            // Drop this lock before the guard if publishing the batch panics.
            let mut completed = self.checkpoint.writer()?;
            completed.committed += 1;
            completed.syncing = false;
            flushed.notify_all();
            guard.armed = false;
            log = completed;
        }
        Ok(())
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

/// What the names of staged logs have in them, and no checkpoint may have
/// ([`check_named`]): what is deleted as a leftover is then never another run's log.
const STAGED_MARK: &str = ".tmt-compacting-";

/// Whether the name of `path` is of the kind that is kept for staged logs, on a file
/// system that does not tell upper from lower case too.
fn has_staged_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy().to_ascii_lowercase();
        name.contains(STAGED_MARK)
    })
}

/// The name a compaction stages the log at `path` under starts with this, followed by
/// `<pid>-<nanoseconds>`.
fn staged_prefix(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!(".{name}{STAGED_MARK}")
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

/// Whether a file with the name of a staged log is one: empty, or begun like a log (it may
/// be cut anywhere).
fn is_staged_log(path: &Path) -> bool {
    const BEGIN: &[u8] = b"{\"event\":\"format\"";
    let mut begin = vec![];
    open_plainly(File::options().read(true), path)
        .and_then(|file| file.take(BEGIN.len() as u64).read_to_end(&mut begin))
        .is_ok_and(|_| BEGIN.starts_with(&begin))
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
        if staged_name
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            && is_staged_log(&entry.path())
        {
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
fn compact(path: &Path, state: &State, length: u64, named: bool) -> Result<Option<File>> {
    compact_through(&staged_path(path), path, state, length, named)
}

/// [`compact`] with the name to stage the new log under.
fn compact_through(
    staged: &Path,
    path: &Path,
    state: &State,
    length: u64,
    named: bool,
) -> Result<Option<File>> {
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
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    // Readable by its owner alone until it has the log's permissions.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // What has the name already, if anything, is not this run's to remove.
    let Ok(mut file) = options.open(staged) else {
        return Ok(None);
    };
    let written = (|| {
        // Before it has the log's name: whoever opens that finds it taken.
        let locked = crate::work_lock::lock_open_file(&file);
        if named {
            locked?;
        }
        file.write_all(&records)?;
        file.set_permissions(permissions)?;
        // tmt:ignore durability across a power loss, which a test cannot observe
        file.sync_all()?;
        // tmt:ignore a rename that fails yet is done (NFS after a server restart), which a test cannot provoke
        if let Err(err) = fs::rename(staged, path)
            && !names_file(path, &file)
        {
            return Err(err);
        }
        Ok(())
    })();
    // tmt:ignore a disk that refuses the compacted log, which a test cannot provoke
    if written.is_err() {
        if !cfg!(unix) || names_file(staged, &file) {
            let _ = fs::remove_file(staged);
        }
        return Ok(None);
    }
    crate::baseline::sync_directory(log_directory(path));
    file.seek(SeekFrom::Start(0))?;
    Ok(Some(file))
}

/// Whether `path` names the file `file` has open.
pub(crate) fn names_file(path: &Path, file: &File) -> bool {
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
    fn abandoned_flush_marks_the_log_failed() {
        let dir = Scratch::new();
        let checkpoint = Checkpoint::open(&dir.path()).unwrap();
        checkpoint.writer().unwrap().syncing = true;
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = FlushGuard {
                    checkpoint: &checkpoint,
                    armed: true,
                };
                panic!("interrupted flush");
            })
            .is_err()
        );
        let log = checkpoint.log.lock().unwrap();
        assert!(!log.syncing);
        assert!(log.write_failed);
    }

    #[test]
    fn queued_records_wait_for_their_own_batch_and_share_its_result() {
        for fail in [false, true] {
            let dir = Scratch::new();
            let path = dir.path();
            let log = Checkpoint::open(&path).unwrap();
            log.start("run", Value::Null).unwrap();
            let phase = log.begin("source", "ctx", keys(&["a", "b"])).unwrap();
            // Hold a simulated first sync until both callers have queued their lines.
            log.writer().unwrap().syncing = true;
            std::thread::scope(|scope| {
                let a = scope.spawn(|| phase.record(0, &1));
                let b = scope.spawn(|| phase.record(1, &2));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let mut writer = log.writer().unwrap();
                    if writer.state.phase("source").unwrap().pending() == 0 {
                        assert!(!a.is_finished() && !b.is_finished());
                        if fail {
                            writer.file = Arc::new(File::open(&path).unwrap());
                        }
                        writer.committed += 1;
                        writer.syncing = false;
                        log.flushed.notify_all();
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        writer.write_failed = true;
                        log.flushed.notify_all();
                        panic!("records did not enter the queue");
                    }
                    drop(writer);
                    std::thread::yield_now();
                }
                assert_eq!(a.join().unwrap().is_err(), fail);
                assert_eq!(b.join().unwrap().is_err(), fail);
            });
            assert_eq!(log.log.lock().unwrap().committed, if fail { 1 } else { 2 });
            assert_eq!(events(&path).len(), if fail { 3 } else { 5 });
        }
    }

    #[test]
    fn concurrent_records_survive_reopening() {
        let dir = Scratch::new();
        let path = dir.path();
        let keys = || (0..400).map(|i| i.to_string()).collect();
        {
            let log = Checkpoint::open(&path).unwrap();
            log.start("run", Value::Null).unwrap();
            let phase = log.begin("source", "ctx", keys()).unwrap();
            let barrier = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for worker in 0..8 {
                    let (phase, barrier) = (&phase, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        for i in worker * 50..worker * 50 + 50 {
                            phase.record(i, &i).unwrap();
                        }
                    });
                }
            });
        }
        assert_eq!(events(&path).len(), 403);
        let log = Checkpoint::open(&path).unwrap();
        log.start("run", Value::Null).unwrap();
        let phase = log.begin("source", "ctx", keys()).unwrap();
        assert_eq!(phase.reused(), 400);
        for i in 0..400 {
            assert_eq!(phase.get::<usize>(i).unwrap(), Some(i));
        }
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
        log.log.lock().unwrap().file = Arc::new(File::open(&path).unwrap());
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
                    assert_eq!(event["metadata"], json!({"campaign": context}), "{name}");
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

    /// Campaigns stay in the order they were started in, whatever their digests: the last
    /// one of a package is the one it is compared with.
    #[test]
    fn a_compacted_log_has_the_campaigns_in_the_order_they_were_started() {
        let dir = Scratch::new();
        let path = dir.path();
        play(
            &path,
            &[
                ("c", &[("a: probe", 3)], true),
                ("a", &[("b: probe", 3)], true),
                ("b", &[("a: source", 3)], true),
                ("c", &[("a: probe", 3)], true),
                ("0", &[("c: probe", 3)], true),
            ],
        );
        let before = fs::metadata(&path).unwrap().len();
        for _ in 0..2 {
            drop(Checkpoint::open(&path).unwrap());
            assert!(fs::metadata(&path).unwrap().len() < before);
            let started: Vec<_> = events(&path)
                .into_iter()
                .filter(|event| event["event"] == "campaign_started")
                .map(|event| event["context"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(started, ["a", "b", "c", "0"]);
        }
    }

    /// A run is told what changed since the last one of its package, which may have had
    /// nothing to evaluate.
    #[test]
    fn a_compacted_log_has_the_last_campaign_of_every_package() {
        let dir = Scratch::new();
        let path = dir.path();
        let run = |campaign: &str, package: &str, phase: Option<&str>| {
            let log = Checkpoint::open(&path).unwrap();
            let metadata = json!({"package": package, "campaign": campaign});
            log.start(campaign, metadata).unwrap();
            if let Some(name) = phase {
                let phase = log.begin(name, "ctx", keys(&["a"])).unwrap();
                if phase.pending() > 0 {
                    phase.record(0, &1).unwrap();
                }
                phase.finish().unwrap();
            }
            log.finish().unwrap();
        };
        let started = || -> Vec<(String, Value)> {
            drop(Checkpoint::open(&path).unwrap());
            (events(&path).into_iter())
                .filter(|event| event["event"] == "campaign_started")
                .map(|event| {
                    let context = event["context"].as_str().unwrap().to_owned();
                    (context, event["metadata"].clone())
                })
                .collect()
        };
        run("z", "one", Some("one: probe"));
        run("y", "one", None);
        run("x", "one", None);
        run("w", "two", Some("two: probe"));
        let expected = [("z", "one"), ("x", "one"), ("w", "two")]
            .map(|(name, package)| {
                let metadata = json!({"package": package, "campaign": name});
                (name.to_owned(), metadata)
            })
            .to_vec();
        for _ in 0..2 {
            assert_eq!(started(), expected);
        }
        // One for a package, however often it had nothing to evaluate.
        for round in 0..5 {
            run(&format!("later-{round}"), "one", None);
        }
        run("w", "two", Some("two: probe"));
        let names: Vec<String> = started().into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["z", "later-4", "w"]);
    }

    #[test]
    fn a_lock_is_not_tried_for_ever() {
        let mut tried = 0;
        let never = within_attempts(|| -> Result<Option<()>> {
            tried += 1;
            Ok(None)
        });
        assert_eq!((never.unwrap(), tried), (None, LOCK_ATTEMPTS));
        let mut tried = 0;
        let third = within_attempts(|| {
            tried += 1;
            Ok((tried == 3).then_some(tried))
        });
        assert_eq!(third.unwrap(), Some(3));
        assert!(within_attempts(|| -> Result<Option<()>> { bail!("refused") }).is_err());
    }

    /// The names of staged logs are kept for them: a log with one would be deleted beside
    /// the checkpoint it seems to be of.
    #[test]
    fn a_checkpoint_cannot_have_the_name_of_a_staged_log() {
        let dir = Scratch::new();
        let path = dir.0.join("results");
        for name in [
            staged_path(&path).file_name().unwrap().to_str().unwrap(),
            ".results.tmt-compacting-1-2",
            ".Results.TMT-Compacting-1-2",
            ".results.tmt-compacting-1-2.key",
        ] {
            let staged = dir.0.join(name);
            let err = format!("{:#}", check_named(&staged).unwrap_err());
            assert!(err.contains("temporary files"), "{name}: {err}");
            assert!(Checkpoint::open_named(&staged).is_err(), "{name}");
            assert!(!staged.exists(), "{name}");
        }
        check_named(&dir.0.join("tmt-compacting")).unwrap();
    }

    /// A file that has the name of the staged log already is not written, and not deleted.
    #[test]
    fn a_compaction_leaves_a_file_that_is_in_its_way() {
        let dir = Scratch::new();
        let path = dir.path();
        play(
            &path,
            &[
                ("one", &[("probe", 3)], true),
                ("two", &[("probe", 3)], true),
            ],
        );
        let log = fs::read(&path).unwrap();
        let state = replay(&log);
        let staged = dir.0.join("in-the-way");
        fs::write(&staged, "of another run").unwrap();
        let through =
            |staged: &Path| compact_through(staged, &path, &state, log.len() as u64, true).unwrap();
        assert!(through(&staged).is_none());
        assert_eq!(fs::read_to_string(&staged).unwrap(), "of another run");
        assert_eq!(fs::read(&path).unwrap(), log);
        assert!(through(&dir.0.join("free")).is_some());
        assert!(fs::read(&path).unwrap().len() < log.len());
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

    #[test]
    fn a_named_file_is_a_regular_file_or_one_that_can_be_made() {
        let dir = Scratch::new();
        let message = |path: &Path| format!("{:#}", check_named(path).unwrap_err());
        assert!(message(Path::new("")).contains("must not be empty"));
        assert!(message(&dir.0).contains("is a directory"));
        assert!(message(&dir.0.join("missing/file")).contains("is not a directory"));
        // Through a file, and a name that is none.
        fs::write(dir.0.join("file"), "").unwrap();
        assert!(check_named(&dir.0.join("file/under")).is_err());
        assert!(check_named(&dir.0.join("missing/..")).is_err());

        fs::create_dir(dir.0.join(".tmt-lock")).unwrap();
        let held = message(&dir.0.join(".tmt-lock/pid"));
        assert!(held.contains("inside the work directory"), "{held}");

        check_named(&dir.0.join("new")).unwrap();
        assert!(!dir.0.join("new").exists(), "a check makes nothing");
        check_named(&dir.0.join("file")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_named_file_that_is_no_regular_file_is_refused_without_waiting() {
        let dir = Scratch::new();
        let target = dir.0.join("target");
        fs::write(&target, "text of someone else\n").unwrap();
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let dangling = dir.0.join("dangling");
        std::os::unix::fs::symlink(dir.0.join("nowhere"), &dangling).unwrap();
        let hard = dir.0.join("hard");
        fs::hard_link(&target, &hard).unwrap();
        let fifo = dir.0.join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        for path in [&link, &dangling, &hard, &fifo] {
            assert!(check_named(path).is_err(), "{}", path.display());
            // The open that follows does not rely on the check.
            assert!(Checkpoint::open(path).is_err(), "{}", path.display());
            assert!(Checkpoint::open_named(path).is_err(), "{}", path.display());
        }
        assert!(open_log(&link).is_err() && open_log(&dangling).is_err());
        assert!(!dir.0.join("nowhere").exists());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "text of someone else\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_named_file_is_locked_while_it_is_open_also_after_it_was_compacted() {
        let dir = Scratch::new();
        let path = dir.path();
        let first = Checkpoint::open_named(&path).unwrap();
        let refused = |path: &Path| match Checkpoint::open_named(path) {
            Ok(_) => panic!("two runs have one checkpoint"),
            Err(err) => assert!(format!("{err:#}").contains("another tmt run"), "{err:#}"),
        };
        refused(&path);
        drop(first);
        play(
            &path,
            &[
                ("one", &[("probe", 3)], true),
                ("two", &[("probe", 3)], true),
            ],
        );
        let before = fs::metadata(&path).unwrap().len();
        let compacted = Checkpoint::open_named(&path).unwrap();
        assert!(fs::metadata(&path).unwrap().len() < before);
        refused(&path);
        drop(compacted);
        drop(Checkpoint::open_named(&path).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_file_that_lost_its_name_is_no_lock_on_the_checkpoint() {
        let dir = Scratch::new();
        let path = dir.path();
        let old = open_log(&path).unwrap();
        fs::rename(&path, dir.0.join("elsewhere")).unwrap();
        fs::write(&path, "").unwrap();
        assert!(!lock_log(&path, &old, true).unwrap());
        let new = open_log(&path).unwrap();
        assert!(lock_log(&path, &new, true).unwrap());
    }

    #[test]
    fn a_file_that_is_no_checkpoint_is_not_written_to() {
        let dir = Scratch::new();
        let path = dir.0.join("notes.txt");
        let text = "remember the milk\nand the bread\n";
        fs::write(&path, text).unwrap();
        assert!(Checkpoint::open_named(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn the_files_of_a_checkpoint_are_told_from_their_neighbours() {
        let named = Path::new("/w/results");
        assert_eq!(
            files_of(named),
            [PathBuf::from("/w/results"), PathBuf::from("/w/results.key")]
        );
        assert!(is_file_of(named, &staged_path(named)));
        for (candidate, expected) in [
            ("/w/results", true),
            ("/w/results.key", true),
            ("/w/results.rs", false),
            ("/w/other", false),
            ("/v/results", false),
        ] {
            assert_eq!(
                is_file_of(named, Path::new(candidate)),
                expected,
                "{candidate}"
            );
        }
        assert_eq!(
            files_of(Path::new("/w/checkpoint.jsonl"))[1],
            Path::new("/w/checkpoint.key")
        );
    }
}
