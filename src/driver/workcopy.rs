//! Isolated working copy synchronization, fixture confinement, module graph, and mark files.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::git_index;

use super::*;

pub(super) fn copy_preserving_time(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to)?;
    set_copy_modified(to, fs::metadata(from)?.modified()?)
}

fn set_copy_modified(to: &Path, time: std::time::SystemTime) -> Result<()> {
    #[cfg(not(unix))]
    let permissions = fs::metadata(to)?.permissions();
    #[cfg(not(unix))]
    owner_writable(to)?;
    let result = OnDisk { copy: to }.set_modified(to, time);
    #[cfg(not(unix))]
    fs::set_permissions(to, permissions)?;
    result?;
    Ok(())
}

#[derive(Default)]
struct WorkerSources {
    config: Option<(PathBuf, String)>,
}

fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

impl WorkerSources {
    fn read(root: &Path, canonical: &Path) -> Result<Self> {
        let mut sources = Self::default();
        let cargo = root.join(".cargo");
        if !cargo.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Ok(sources);
        }
        // Cargo prefers the extensionless file when both are present.
        let Some(path) = ["config", "config.toml"]
            .into_iter()
            .map(|name| cargo.join(name))
            .find(|path| path.symlink_metadata().is_ok_and(|m| m.is_file()))
        else {
            return Ok(sources);
        };
        let config_path = path
            .canonicalize()
            .ok()
            .and_then(|c| c.strip_prefix(canonical).ok().map(|rel| root.join(rel)))
            .unwrap_or_else(|| path.clone());
        let mut doc = fs::read_to_string(&path)?.parse::<toml_edit::DocumentMut>()?;
        let mut changed = false;
        if let Some(table) = doc
            .get_mut("source")
            .and_then(|item| item.as_table_like_mut())
        {
            for (_, source) in table.iter_mut() {
                let Some(directory) = source.get_mut("directory") else {
                    continue;
                };
                let Some(relative) = directory.as_str().filter(|s| Path::new(s).is_relative())
                else {
                    continue;
                };
                let Ok(full) = root.join(relative).canonicalize() else {
                    continue;
                };
                if let Ok(local) = full.strip_prefix(canonical)
                    && !local.as_os_str().is_empty()
                    && full.is_dir()
                {
                    let clean = strip_verbatim(&full);
                    if let Some(absolute) = clean.to_str() {
                        *directory = toml_edit::value(absolute);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            sources.config = Some((config_path, doc.to_string()));
        }
        Ok(sources)
    }
}

/// Copies a stable worker template into a new directory. Never follow links
/// in the template. The caller owns any partial destination on failure.
pub(super) fn clone_dir_tree(src: &Path, dst: &Path) -> Result<()> {
    fn copy_entries(
        src: &Path,
        dst: &Path,
        original: &Path,
        root: &Path,
        sources: &WorkerSources,
    ) -> Result<()> {
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let from = entry.path();
            let to = dst.join(entry.file_name());
            if let Some((path, contents)) = &sources.config
                && path == &from
            {
                fs::write(&to, contents)?;
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                fs::create_dir(&to).with_context(|| format!("creating {}", to.display()))?;
                copy_entries(&from, &to, original, root, sources)?;
            } else if kind.is_file() {
                if entry.file_name() == "Cargo.toml" {
                    let text = fs::read_to_string(&from)?;
                    let (manifest, _) =
                        absolutize_path_dependencies_with_externals(&text, src, original, root)?;
                    if let Some(updated) = manifest
                        && updated != text
                    {
                        fs::write(&to, updated)?;
                        continue;
                    }
                }
                copy_preserving_time(&from, &to)
                    .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
            } else {
                bail!("cannot clone symlink or special file {}", from.display());
            }
        }
        Ok(())
    }

    if !fs::symlink_metadata(src)
        .with_context(|| format!("inspecting {}", src.display()))?
        .is_dir()
    {
        bail!("expected a real directory at {}", src.display());
    }
    let source = src.canonicalize()?;
    fs::create_dir(dst).with_context(|| format!("creating {}", dst.display()))?;
    if dst.canonicalize()?.starts_with(&source) {
        fs::remove_dir(dst)?;
        bail!(
            "clone destination {} is inside {}",
            dst.display(),
            src.display()
        );
    }
    copy_entries(src, dst, src, dst, &WorkerSources::read(src, &source)?)
        .with_context(|| format!("cloning {} to {}", src.display(), dst.display()))
}

/// Prepares a command run in the working copy (a build, a listing, a test, a wrapper):
/// git stays inside the copy, and cargo-tmt's own protocol variables
/// (`campaign_identity::PROTOCOL_ENV`) reach it only where it is given them: never with
/// the values of the user's environment, which a campaign's identity leaves out.
pub(super) fn isolate_copy_command(command: &mut Command, work: &Path) {
    git_index::remove_git_overrides(command);
    command.env("GIT_CEILING_DIRECTORIES", work);
    remove_protocol(command, std::env::vars_os().map(|(name, _)| name));
}

/// Removes from `command` those of the variables `present` that are cargo-tmt's protocol
/// variables, except the ones the command is given values of.
pub(super) fn remove_protocol(
    command: &mut Command,
    present: impl IntoIterator<Item = std::ffi::OsString>,
) {
    let given: HashSet<std::ffi::OsString> = command
        .get_envs()
        .filter(|(_, value)| value.is_some())
        .map(|(name, _)| name.to_owned())
        .collect();
    for name in present {
        if crate::campaign_identity::is_protocol(&name) && !given.contains(&name) {
            command.env_remove(name);
        }
    }
}

/// Name of the log of written files, beside the working copy.
pub(super) const WRITTEN_LOG: &str = ".tmt-written";

/// The working copy and what the runs did to it (formal/tla/WorkCopy.tla).
///
/// Most of the copy is plain copies of the user's files. The files a run instruments
/// are rewritten, and the log names them. The next run leaves those alone when it brings
/// the copy up to date, renders them again from the user's files, and writes only what
/// came out different: a file that keeps its modification time is not rebuilt by cargo.
/// What the log names and the run did not write again goes back to a plain copy.
pub(super) struct WorkCopy {
    pub(super) root: PathBuf,
    /// Directory inside `root` that corresponds to the user's `workspace`.
    /// Equal to `root` unless external parent-relative paths are staged above the workspace copy.
    pub(super) copy_root: PathBuf,
    pub(super) log: PathBuf,
    /// Paths of the copy that the current run wants to exist.
    pub(super) kept: RefCell<HashSet<PathBuf>>,
    /// Named by the log when the run started.
    pub(super) earlier: HashSet<PathBuf>,
    /// Those of `earlier` that the user's tree still has.
    pub(super) visited: RefCell<HashSet<PathBuf>>,
    /// The user's text of those of `visited` that were read: read once, and the same for
    /// the whole run (what is checked, analysed, undone and put back), however the user
    /// edits the file meanwhile (formal/tla/SinceDiff.tla).
    read: RefCell<std::collections::HashMap<PathBuf, Vec<u8>>>,
    /// Written by this run.
    pub(super) written: RefCell<HashSet<PathBuf>>,
    /// What the log names now.
    pub(super) logged: RefCell<HashSet<PathBuf>>,
}

impl WorkCopy {
    #[cfg(test)]
    pub(super) fn open(work: &Path, root: &Path) -> WorkCopy {
        Self::open_with_copy_root(work, root, root)
    }

    pub(super) fn open_with_copy_root(work: &Path, root: &Path, copy_root: &Path) -> WorkCopy {
        let log = work.join(WRITTEN_LOG);
        // The log is appended to and replaced: never through a link to somewhere else.
        for file in [log.clone(), log.with_extension("new")] {
            if fs::symlink_metadata(&file).is_ok_and(|found| found.is_symlink()) {
                let _ = fs::remove_file(&file);
            }
        }
        let earlier: HashSet<PathBuf> = fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(Path::new)
            // Nothing but a path below the copy: the entries are deleted and overwritten.
            .filter(|relative| {
                let mut parts = relative.components();
                parts.clone().next().is_some()
                    && parts.all(|part| matches!(part, std::path::Component::Normal(_)))
            })
            .map(|relative| root.join(relative))
            .collect();
        WorkCopy {
            root: root.to_path_buf(),
            copy_root: copy_root.to_path_buf(),
            log,
            kept: RefCell::default(),
            logged: RefCell::new(earlier.clone()),
            earlier,
            visited: RefCell::default(),
            read: RefCell::default(),
            written: RefCell::default(),
        }
    }

    pub(super) fn is_kept(&self, path: &Path) -> bool {
        self.kept.borrow().contains(path) || self.earlier.contains(path)
    }

    /// The text of the user's file that `path` of the copy stands for. `None` for what
    /// only an earlier run left there.
    pub(super) fn original(&self, path: &Path, workspace: &Path) -> Result<Option<String>> {
        let Some((source, bytes)) = self.original_bytes(path, workspace)? else {
            return Ok(None);
        };
        String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("reading {}: it is not UTF-8 text", source.display()))
    }

    /// `original`, for a file that may not be there or may not be text.
    pub(super) fn copied(&self, path: &Path, workspace: &Path) -> Result<Copied> {
        let plain = !self.earlier.contains(path);
        let there = if plain {
            path.is_file()
        } else {
            self.read.borrow().contains_key(path)
                || workspace
                    .join(path.strip_prefix(&self.copy_root).unwrap_or(path))
                    .is_file()
        };
        if !there {
            return Ok(Copied::Missing);
        }
        Ok(match self.original_bytes(path, workspace)? {
            None => Copied::Missing,
            Some((_, bytes)) => match String::from_utf8(bytes) {
                Ok(text) => Copied::Text(text),
                Err(_) => Copied::NotText,
            },
        })
    }

    fn original_bytes(&self, path: &Path, workspace: &Path) -> Result<Option<(PathBuf, Vec<u8>)>> {
        if !self.earlier.contains(path) {
            // A plain copy: nobody but the run writes it.
            let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            return Ok(Some((path.to_path_buf(), bytes)));
        }
        if !self.visited.borrow().contains(path) {
            return Ok(None);
        }
        let source = workspace.join(path.strip_prefix(&self.copy_root).unwrap_or(path));
        if let Some(bytes) = self.read.borrow().get(path) {
            return Ok(Some((source, bytes.clone())));
        }
        let bytes = fs::read(&source).with_context(|| format!("reading {}", source.display()))?;
        self.read
            .borrow_mut()
            .insert(path.to_path_buf(), bytes.clone());
        Ok(Some((source, bytes)))
    }

    /// Writes a file of the working copy. Refuses to write anywhere else, and never
    /// through a symbolic link. The log names the file before it changes.
    pub(super) fn write(&self, path: &Path, content: &str) -> Result<()> {
        // Nor through another name of the same file: a hard link to the user's file
        // (left by a tool that restores a cache with links) would carry the write there.
        // Where the file really is comes first: nothing is removed, either, from a
        // directory that turned into a link out of the working copy.
        let parent = path.parent().and_then(|p| p.canonicalize().ok());
        let inside = match (parent, self.root.canonicalize()) {
            (Some(parent), Ok(root)) => parent.starts_with(root),
            _ => false,
        };
        if !inside {
            bail!(
                "refusing to write outside the working copy: {}",
                path.display()
            );
        }
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink() || linked(&m)) {
            fs::remove_file(path)?;
        }
        self.record(path)?;
        if fs::read_to_string(path).is_ok_and(|existing| existing == content) {
            return Ok(()); // keep the modification time: nothing to rebuild
        }
        // A copy of a read-only file is read-only too; the run writes it all the same.
        if fs::symlink_metadata(path).is_ok() {
            owner_writable(path)?;
        }
        fs::write(path, content).with_context(|| format!("writing {}", path.display()))?;
        // Newer than every build so far, also where timestamps are coarse.
        super::cargo::written_after_builds(path);
        Ok(())
    }

    /// Writes a temporary file inside the working copy (such as a deleted `#[cfg(test)]`
    /// module restored for `<REV>` comparison), creating missing parent directories inside
    /// `self.root` after recording the path in `.tmt-written`.
    pub(super) fn write_creating_dirs(&self, path: &Path, content: &str) -> Result<()> {
        let root_canon = self.root.canonicalize()?;
        let normalized = normalize(path);
        if !normalized.starts_with(&self.root) && !normalized.starts_with(&root_canon) {
            bail!(
                "refusing to write outside the working copy: {}",
                path.display()
            );
        }
        if let Some(parent) = normalized.parent() {
            let mut existing = parent;
            while !existing.exists() {
                let Some(up) = existing.parent() else {
                    bail!(
                        "refusing to write outside the working copy: {}",
                        path.display()
                    );
                };
                existing = up;
            }
            if !existing.canonicalize()?.starts_with(&root_canon) {
                bail!(
                    "refusing to write outside the working copy: {}",
                    path.display()
                );
            }
            self.record(&normalized)?;
            fs::create_dir_all(parent)
                .with_context(|| format!("creating directory {}", parent.display()))?;
        }
        self.write(&normalized, content)
    }

    /// Removes a temporary file inside the working copy if it exists, along with any now-empty
    /// parent directories inside `copy_root` that do not exist in `workspace`.
    pub(super) fn remove_if_exists(&self, path: &Path, workspace: &Path) -> Result<()> {
        let root_canon = self.root.canonicalize()?;
        let normalized = normalize(path);
        if !normalized.starts_with(&self.root) && !normalized.starts_with(&root_canon) {
            bail!(
                "refusing to remove outside the working copy: {}",
                path.display()
            );
        }
        if fs::symlink_metadata(&normalized).is_ok() {
            fs::remove_file(&normalized)
                .with_context(|| format!("removing {}", normalized.display()))?;
        }
        let mut dir_opt = normalized.parent();
        while let Some(dir) = dir_opt {
            if dir == self.copy_root || dir == self.root || !dir.starts_with(&self.copy_root) {
                break;
            }
            let Ok(rel) = dir.strip_prefix(&self.copy_root) else {
                break;
            };
            if workspace.join(rel).is_dir() {
                break;
            }
            if fs::remove_dir(dir).is_err() {
                break;
            }
            dir_opt = dir.parent();
        }
        Ok(())
    }

    pub(super) fn record(&self, path: &Path) -> Result<()> {
        self.written.borrow_mut().insert(path.to_path_buf());
        if self.logged.borrow().contains(path) {
            return Ok(());
        }
        let line = path
            .strip_prefix(&self.root)
            .ok()
            .and_then(Path::to_str)
            .filter(|text| !text.chars().any(char::is_control));
        let Some(line) = line else {
            bail!(
                "cannot instrument {}: its name cannot be written on a line of the log",
                path.display()
            );
        };
        use std::io::Write as _;
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .with_context(|| format!("opening {}", self.log.display()))?;
        writeln!(log, "{line}").with_context(|| format!("writing {}", self.log.display()))?;
        self.logged.borrow_mut().insert(path.to_path_buf());
        Ok(())
    }

    /// Before the build: what earlier runs wrote and this one did not is a plain copy
    /// again (or gone, like its source), and only then leaves the log.
    pub(super) fn settle(&self, workspace: &Path) -> Result<()> {
        let written = self.written.borrow();
        let kept = self.kept.borrow();
        for path in self.earlier.difference(&written) {
            // If a previous run had a different staging layout and this run intentionally
            // placed an external file at `path` outside `copy_root`, keep the new file.
            if !path.starts_with(&self.copy_root) && kept.contains(path) {
                continue;
            }
            if fs::symlink_metadata(path).is_ok() {
                fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
            }
            if self.visited.borrow().contains(path)
                && let Ok(relative) = path.strip_prefix(&self.copy_root)
            {
                // The text the run read of it, if it read one: what it analysed is
                // what is built.
                let read = self.read.borrow().get(path).cloned();
                match read {
                    Some(bytes) => {
                        fs::write(path, bytes)
                            .with_context(|| format!("writing {}", path.display()))?;
                        // A plain copy again, permissions included.
                        if let Ok(user) = fs::metadata(workspace.join(relative)) {
                            fs::set_permissions(path, user.permissions()).with_context(|| {
                                format!("setting the permissions of {}", path.display())
                            })?;
                        }
                        super::cargo::written_after_builds(path);
                    }
                    None => {
                        let source = workspace.join(relative);
                        copy_as_new(&source, path)?;
                        if let Ok(bytes) = fs::read(path) {
                            self.read.borrow_mut().insert(path.to_path_buf(), bytes);
                        }
                    }
                }
            }
        }
        let mut lines: Vec<&str> = written
            .iter()
            .filter_map(|path| path.strip_prefix(&self.root).ok()?.to_str())
            .collect();
        lines.sort_unstable();
        let fresh = self.log.with_extension("new");
        fs::write(
            &fresh,
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )?;
        fs::rename(&fresh, &self.log)?;
        *self.logged.borrow_mut() = written.clone();
        Ok(())
    }
}

/// Makes `dst` a copy of the file `src`, leaving it alone if it already is one. A file
/// that keeps its modification time is not rebuilt by cargo, so a second run only
/// recompiles what changed.
pub(super) fn sync_file(src: &Path, dst: &Path, state: &WorkCopy) -> Result<()> {
    state.kept.borrow_mut().insert(dst.to_path_buf());
    if dst.starts_with(&state.copy_root) && state.earlier.contains(dst) {
        state.visited.borrow_mut().insert(dst.to_path_buf());
        if fs::symlink_metadata(dst).is_ok_and(|m| m.is_file()) {
            // Written by an earlier run: this one decides what becomes of it.
            return Ok(());
        }
    }
    // Times say nothing certain: a file put back from an archive is older than the copy
    // of what it replaces. A copy is what holds the same bytes.
    // A link is not a copy, whatever it points to.
    // Nor is another name of the source (a hard link): what is written to the copy would
    // be written to it.
    let up_to_date = fs::symlink_metadata(dst).is_ok_and(|to| to.is_file() && !linked(&to))
        && same_bytes(src, dst);
    if up_to_date {
        // The same bytes under other permissions (a `chmod` since the copy was made):
        // the copy takes the user's, as a fresh copy would. Its times stay, so nothing
        // is rebuilt for it.
        if let (Ok(from), Ok(to)) = (fs::metadata(src), fs::metadata(dst))
            && from.permissions() != to.permissions()
        {
            let _ = fs::set_permissions(dst, from.permissions());
        }
        return Ok(());
    }
    if let Ok(existing) = fs::symlink_metadata(dst) {
        if existing.is_dir() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }
    copy_as_new(src, dst)
}

/// Whether two files hold the same bytes. One that cannot be read is not the same.
pub(super) fn same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    if let (Ok(la), Ok(lb)) = (a.metadata(), b.metadata())
        && la.is_file()
        && lb.is_file()
        && la.len() != lb.len()
    {
        return false;
    }
    compare_streams(a, b).unwrap_or(false)
}

/// Makes `dir` a directory of the working copy. Whatever else is in the way below the
/// copy's root goes first, a link above all: a link is followed, and what is written
/// "into the copy" would land where it points.
pub(super) fn real_dir(dir: &Path, state: &WorkCopy) -> Result<()> {
    if let Ok(below) = dir.strip_prefix(&state.root) {
        let mut path = state.root.clone();
        for part in below.components() {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(found) if !found.is_dir() => fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?,
                _ => {}
            }
        }
    }
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Copies a file and gives the copy the current time. Some systems copy the modification
/// time along, and a file that changed in the working copy but looks older than the last
/// build would not be rebuilt.
///
/// The copy keeps the permissions of the user's file: a test may look at them. The run
/// makes a copy writable only when it writes it (`WorkCopy::write`).
pub(super) fn copy_as_new(src: &Path, dst: &Path) -> Result<()> {
    fs::copy(src, dst).with_context(|| format!("copying {}", src.display()))?;
    set_copy_modified(dst, std::time::SystemTime::now())
        .with_context(|| format!("touching {}", dst.display()))
}

/// Whether the file has other names than this one (hard links).
fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.is_file() && metadata.nlink() > 1
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// Lets the owner of the file `path` of the working copy write it, keeping the rest of
/// its permissions (an executable stays executable). Never through a link: the copy
/// holds none, and `fs::set_permissions` would follow one.
pub(super) fn owner_writable(path: &Path) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    if !metadata.is_file() {
        return Ok(());
    }
    let mut permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode();
        if mode & 0o200 != 0 {
            return Ok(());
        }
        permissions.set_mode(mode | 0o200);
    }
    #[cfg(not(unix))]
    {
        if !permissions.readonly() {
            return Ok(());
        }
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
    }
    fs::set_permissions(path, permissions)
        .with_context(|| format!("making {} writable", path.display()))
}

/// Removes from the working copy whatever the current run did not put there.
pub(super) fn prune(dir: &Path, state: &WorkCopy) -> Result<bool> {
    let mut empty = true;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let is_dir = fs::symlink_metadata(&path)?.is_dir();
        if is_dir {
            if prune(&path, state)? && !state.is_kept(&path) {
                fs::remove_dir(&path)?;
            } else {
                empty = false;
            }
        } else if state.is_kept(&path) {
            empty = false;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(empty)
}

/// Copies one file, directory or symbolic link into the working copy.
///
/// The copy never contains a symbolic link: instrumented sources are written into it, and
/// a link would send those writes back to the user's files. A link to a file becomes a
/// plain file with the same content. A link to a directory is followed only when the
/// directory lies inside `workspace` and does not contain the link itself.
pub(super) fn copy_entry(
    src: &Path,
    dst: &Path,
    workspace: &Path,
    skip: &dyn Fn(&Path) -> bool,
    state: &WorkCopy,
) -> Result<()> {
    let kind = fs::symlink_metadata(src)?.file_type();
    if kind.is_symlink() {
        let Ok(target) = src.canonicalize() else {
            return Ok(()); // dangling
        };
        // Only check skipped ancestors strictly below `workspace` so a workspace situated
        // under a directory named e.g. `node_modules` does not drop its own symlinks.
        let skipped = if target.starts_with(workspace) {
            target
                .ancestors()
                .take_while(|ancestor| *ancestor != workspace && ancestor.starts_with(workspace))
                .any(&skip)
        } else {
            skip(&target)
        };
        if skipped {
            return Ok(());
        }
        if target.is_dir() {
            let contains_link = src
                .parent()
                .is_some_and(|dir| dir.canonicalize().is_ok_and(|dir| dir.starts_with(&target)));
            if !target.starts_with(workspace) || contains_link {
                return Ok(());
            }
            return copy_tree(&target, dst, workspace, skip, state);
        }
        if target.is_file() {
            sync_file(&target, dst, state)?;
        }
    } else if kind.is_dir() {
        // Build output and other caches (cargo marks its target directories this way).
        if !src.join("CACHEDIR.TAG").exists() {
            copy_tree(src, dst, workspace, skip, state)?;
        }
    } else if kind.is_file() {
        sync_file(src, dst, state)?;
    }
    Ok(())
}

pub(super) fn copy_tree(
    from: &Path,
    to: &Path,
    workspace: &Path,
    skip: &dyn Fn(&Path) -> bool,
    state: &WorkCopy,
) -> Result<()> {
    real_dir(to, state)?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let src = entry?.path();
        if skip(&src) {
            continue;
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        copy_entry(&src, &to.join(name), workspace, skip, state)?;
    }
    Ok(())
}

/// An external file or directory staged relative to the isolated workspace copy,
/// for monorepo packages whose `build.rs` or `include_str!` references parent paths.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct StageExternal {
    /// Source path (workspace-relative or absolute).
    pub from: PathBuf,
    /// Relative destination from the isolated workspace copy (must ascend via `..`).
    pub rel: PathBuf,
}

impl std::str::FromStr for StageExternal {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        if text.bytes().any(|b| b < 0x20 || b == 0x7f) {
            bail!("--stage-external must not contain control characters");
        }
        let (from, rel) = match text.split_once('=') {
            Some((from, rel)) => (from, rel),
            None => (text, text),
        };
        if from.is_empty() {
            bail!("--stage-external source path must not be empty");
        }
        let rel = validate_external_rel(Path::new(rel))?;
        Ok(Self {
            from: PathBuf::from(from),
            rel,
        })
    }
}

/// Validates and normalizes a parent-relative staging target (e.g. `../../proto`).
/// Returns `(normalized_rel, parent_depth)`.
pub(super) fn parse_external_rel(path: &Path) -> Result<(PathBuf, usize)> {
    use std::path::Component;
    let mut parents = 0usize;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if tail.pop().is_none() {
                    parents += 1;
                }
            }
            Component::Normal(name) => tail.push(name.to_os_string()),
            Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "--stage-external destination must be a relative path: {}",
                    path.display()
                );
            }
        }
    }
    if parents == 0 {
        bail!(
            "--stage-external destination must escape the workspace via `..` (use --copy-fixture for paths inside the workspace): {}",
            path.display()
        );
    }
    if tail.is_empty() {
        bail!(
            "--stage-external destination must name a file or directory under a parent, not the parent itself: {}",
            path.display()
        );
    }
    let mut normalized = PathBuf::new();
    for _ in 0..parents {
        normalized.push("..");
    }
    for name in tail {
        normalized.push(name);
    }
    Ok((normalized, parents))
}

fn validate_external_rel(path: &Path) -> Result<PathBuf> {
    parse_external_rel(path).map(|(normalized, _)| normalized)
}

/// Computes the subdirectory inside `<work>/src` where the workspace copy should live
/// so that every `--stage-external` parent-relative target stays confined under `<work>/src`.
pub(super) fn staged_copy_subdir(workspace: &Path, staged: &[StageExternal]) -> Result<PathBuf> {
    if staged.is_empty() {
        return Ok(PathBuf::new());
    }
    let mut max_depth = 0usize;
    for entry in staged {
        let (_, depth) = parse_external_rel(&entry.rel)?;
        max_depth = max_depth.max(depth);
    }
    let repo_prefix = super::repository_prefix(workspace);
    let mut parts: Vec<String> = Path::new(&repo_prefix)
        .components()
        .filter_map(|part| match part {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let mut pad = 0usize;
    while parts.len() < max_depth {
        parts.insert(0, format!("_parent_{pad}"));
        pad += 1;
    }
    Ok(parts.into_iter().collect())
}

/// Case-folded component comparison to prevent collisions on case-insensitive filesystems.
pub(super) fn paths_overlap_case_insensitive(a: &Path, b: &Path) -> bool {
    let fold = |p: &Path| -> Vec<String> {
        p.components()
            .filter_map(|c| match c {
                std::path::Component::Normal(name) => Some(name.to_string_lossy().to_lowercase()),
                _ => None,
            })
            .collect()
    };
    let a = fold(a);
    let b = fold(b);
    let min_len = a.len().min(b.len());
    min_len > 0 && a[..min_len] == b[..min_len]
}

/// Copies an external file or directory into the confined staging area under `<work>/src`.
/// Symlinks inside a staged directory are confined to the canonical root of the staged source.
pub(super) fn copy_external_entry(
    from: &Path,
    to: &Path,
    external_root: Option<&Path>,
    work: &Path,
    forbidden: &dyn Fn(&Path) -> bool,
    state: &WorkCopy,
    visiting: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let resolved = from
        .canonicalize()
        .with_context(|| format!("resolving external path {}", from.display()))?;
    let confined_root = external_root.unwrap_or(&resolved);
    if !resolved.starts_with(confined_root) {
        bail!(
            "--stage-external entry {} escapes its staged root {}",
            from.display(),
            confined_root.display()
        );
    }
    if resolved.starts_with(work)
        || resolved.components().any(|part| part.as_os_str() == ".git")
        || forbidden(&resolved)
    {
        bail!(
            "--stage-external source resolves to a forbidden path: {}",
            resolved.display()
        );
    }
    let kind = fs::metadata(&resolved)?.file_type();
    if let Some(parent) = to.parent() {
        real_dir(parent, state)?;
    }
    if kind.is_file() {
        return sync_file(&resolved, to, state);
    }
    if !kind.is_dir() || !visiting.insert(resolved.clone()) {
        bail!(
            "--stage-external source {} is a cycle or is not a regular file or directory",
            from.display()
        );
    }
    real_dir(to, state)?;
    state.kept.borrow_mut().insert(to.to_path_buf());
    for entry in
        fs::read_dir(&resolved).with_context(|| format!("reading {}", resolved.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path
            .file_name()
            .is_some_and(|n| n == ".git" || n == "node_modules")
            || (path.is_dir() && path.join("CACHEDIR.TAG").exists())
            || forbidden(&path)
        {
            continue;
        }
        copy_external_entry(
            &path,
            &to.join(entry.file_name()),
            Some(confined_root),
            work,
            forbidden,
            state,
            visiting,
        )?;
    }
    visiting.remove(&resolved);
    Ok(())
}

pub(super) fn fixture_relative(path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let relative = path
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect::<PathBuf>();
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!(
            "fixture path must be inside the workspace: {}",
            path.display()
        );
    }
    Ok(relative)
}

pub(super) fn wrapper_relative(path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let raw = path.to_string_lossy();
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!(
            "--test-wrapper must not contain control characters: {}",
            path.display()
        );
    }
    let relative = path
        .components()
        .filter(|part| *part != Component::CurDir)
        .collect::<PathBuf>();
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!(
            "--test-wrapper must be a path inside the workspace: {}",
            path.display()
        );
    }
    Ok(relative)
}

pub(super) fn fixture_exclusions(
    workspace: &Path,
    roots: &[PathBuf],
    excluded: &[PathBuf],
) -> Result<BTreeSet<PathBuf>> {
    excluded
        .iter()
        .map(|path| {
            let relative = fixture_relative(path)?;
            if !roots
                .iter()
                .any(|root| relative != *root && relative.starts_with(root))
            {
                bail!(
                    "--copy-fixture-exclude must name an entry under a --copy-fixture: {}",
                    path.display()
                );
            }
            let path = workspace.join(relative);
            fs::symlink_metadata(&path)
                .with_context(|| format!("excluding fixture {}", path.display()))?;
            confined_fixture_path(workspace, &path)?;
            Ok(path)
        })
        .collect()
}

pub(super) fn confined_fixture_path(workspace: &Path, path: &Path) -> Result<()> {
    use std::collections::VecDeque;
    use std::path::Component;

    let parts = |relative: &Path| {
        relative
            .components()
            .map(|part| part.as_os_str().to_owned())
            .collect::<Vec<_>>()
    };
    let mut pending = VecDeque::from(parts(path.strip_prefix(workspace)?));
    let mut resolved = workspace.to_path_buf();
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        match Path::new(&part).components().next() {
            Some(Component::ParentDir) if resolved != workspace => {
                resolved.pop();
            }
            Some(Component::CurDir) => {}
            Some(Component::Normal(_)) => {
                resolved.push(part);
                match fs::symlink_metadata(&resolved) {
                    Ok(metadata) if metadata.is_symlink() => {
                        hops += 1;
                        if hops > 40 {
                            bail!("fixture {} contains a symbolic link cycle", path.display());
                        }
                        let target = fs::read_link(&resolved)?;
                        resolved.pop();
                        let target = if target.is_absolute() {
                            resolved = workspace.to_path_buf();
                            target.strip_prefix(workspace).with_context(|| {
                                format!("fixture {} points outside the workspace", path.display())
                            })?
                        } else {
                            &target
                        };
                        for component in parts(target).into_iter().rev() {
                            pending.push_front(component);
                        }
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("checking fixture {}", path.display()));
                    }
                }
            }
            _ => bail!("fixture {} points outside the workspace", path.display()),
        }
    }
    Ok(())
}

/// An explicitly selected fixture may include ignored directories. Resolve links to
/// their contents inside the workspace, without following them into a parent cycle.
pub(super) fn copy_fixture_entry(
    from: &Path,
    to: &Path,
    workspace: &Path,
    forbidden: &dyn Fn(&Path) -> bool,
    state: &WorkCopy,
    visiting: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let resolved = from
        .canonicalize()
        .with_context(|| format!("resolving fixture {}", from.display()))?;
    let allowed = |path: &Path| {
        path.starts_with(workspace)
            && path != workspace
            && !path
                .ancestors()
                .take_while(|part| *part != workspace)
                .any(forbidden)
    };
    if !allowed(from) || !allowed(&resolved) {
        bail!(
            "fixture {} resolves to an excluded path: {}",
            from.display(),
            resolved.display()
        );
    }
    let kind = fs::metadata(&resolved)?.file_type();
    real_dir(to.parent().expect("fixture has a parent"), state)?;
    if kind.is_file() {
        return sync_file(&resolved, to, state);
    }
    if !kind.is_dir() || !visiting.insert(resolved.clone()) {
        bail!(
            "fixture {} is a cycle or is not a regular file or directory",
            from.display()
        );
    }
    real_dir(to, state)?;
    state.kept.borrow_mut().insert(to.to_path_buf());
    for entry in fs::read_dir(&resolved)? {
        let entry = entry?;
        let path = entry.path();
        let destination = to.join(entry.file_name());
        let projected = workspace.join(
            destination
                .strip_prefix(&state.root)
                .expect("fixture under copy"),
        );
        if !forbidden(&path) && !forbidden(&projected) {
            copy_fixture_entry(&path, &destination, workspace, forbidden, state, visiting)?;
        }
    }
    visiting.remove(&resolved);
    Ok(())
}

/// The files under `dir` that git tracks or would track (not ignored), relative to `dir`.
/// `None` when `dir` is not in a git work tree, or is itself ignored: then git has nothing
/// to say about which files matter.
pub(super) fn git_visible_files(dir: &Path) -> Result<Option<Vec<PathBuf>>> {
    let git = |args: &[&str]| {
        git_index::user_repository(dir)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
    };
    // No git, not a work tree, or a directory git ignores: nothing to go by.
    let Ok(inside) = git(&["rev-parse", "--is-inside-work-tree"]) else {
        return Ok(None);
    };
    if !inside.status.success() {
        return Ok(None);
    }
    // Exit status 0 means "ignored".
    if git(&["check-ignore", "-q", "."])?.status.success() {
        return Ok(None);
    }
    // From here on a failure must not turn into "copy everything": that would copy the
    // very files the ignore rules keep out.
    let listing = git(&[
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ])?;
    if !listing.status.success() {
        bail!(
            "git could not list the files of {}; pass --all-files to copy everything",
            dir.display()
        );
    }
    Ok(Some(
        listing
            .stdout
            .split(|b| *b == 0)
            .filter(|name| !name.is_empty())
            .filter_map(|name| std::str::from_utf8(name).ok())
            .map(PathBuf::from)
            .collect(),
    ))
}

/// Copies the files of `from` that git does not ignore. A submodule is listed by its
/// parent as one directory and has ignore rules of its own, so it is copied the same way.
pub(super) fn copy_git_visible(
    from: &Path,
    to: &Path,
    files: Vec<PathBuf>,
    workspace: &Path,
    skip_listed: &dyn Fn(&Path) -> bool,
    skip_tree: &dyn Fn(&Path) -> bool,
    state: &WorkCopy,
) -> Result<usize> {
    let mut copied = 0;
    for relative in files {
        let (src, dst) = (from.join(&relative), to.join(&relative));
        if skip_listed(&src)
            || src
                .ancestors()
                .any(|a| a != from && a.starts_with(from) && skip_listed(a))
        {
            continue;
        }
        let Ok(kind) = fs::symlink_metadata(&src).map(|m| m.file_type()) else {
            continue; // deleted in the working tree
        };
        if let Some(parent) = dst.parent() {
            real_dir(parent, state)?;
        }
        if kind.is_dir() {
            match git_visible_files(&src)? {
                Some(inner) => {
                    copied += copy_git_visible(
                        &src,
                        &dst,
                        inner,
                        workspace,
                        skip_listed,
                        skip_tree,
                        state,
                    )?
                }
                None => copy_tree(&src, &dst, workspace, skip_tree, state)?,
            }
        } else {
            copy_entry(&src, &dst, workspace, skip_tree, state)?;
            copied += 1;
        }
    }
    Ok(copied)
}

#[derive(Default)]
pub(super) struct ModuleOwners {
    pub(super) production: BTreeSet<PathBuf>,
    pub(super) non_test: BTreeSet<PathBuf>,
    pub(super) consumers: BTreeSet<PathBuf>,
    pub(super) raw_included: bool,
    pub(super) unresolvable_non_test_include: bool,
    /// Reached as production code, and has an `include!` that cannot be followed and may
    /// be of any source file (`modules::ExternalScan::unresolved_production_include`).
    pub(super) unresolved_production_include: bool,
}

#[cfg(test)]
pub(super) fn source_graph(
    roots: impl IntoIterator<Item = (PathBuf, bool)>,
    copy: &Path,
    original: impl FnMut(&Path) -> Result<Option<String>>,
) -> Result<BTreeMap<PathBuf, ModuleOwners>> {
    source_graph_of_targets(
        roots.into_iter().map(|(root, prod)| (root, prod, None)),
        copy,
        original,
    )
}

/// The files the production roots lead to, each root with the directory of its package's
/// manifest: an `include!(concat!(env!("CARGO_MANIFEST_DIR"), ..))` is followed as cargo
/// follows it, here as in every other graph of the run.
pub(super) fn source_graph_of_targets(
    roots: impl IntoIterator<Item = (PathBuf, bool, Option<PathBuf>)>,
    copy: &Path,
    original: impl FnMut(&Path) -> Result<Option<String>>,
) -> Result<BTreeMap<PathBuf, ModuleOwners>> {
    let mut files = source_graph_with_non_test(
        roots
            .into_iter()
            .map(|(root, prod, manifest_dir)| (root, prod, prod, manifest_dir)),
        copy,
        |path| path.is_file(),
        original,
    )?;
    files.retain(|_, owners| !owners.production.is_empty());
    Ok(files)
}

pub(super) fn source_graph_with_non_test(
    roots: impl IntoIterator<Item = (PathBuf, bool, bool, Option<PathBuf>)>,
    copy: &Path,
    exists: impl Fn(&Path) -> bool,
    mut original: impl FnMut(&Path) -> Result<Option<String>>,
) -> Result<BTreeMap<PathBuf, ModuleOwners>> {
    use std::collections::{VecDeque, btree_map::Entry};
    let mut files: BTreeMap<PathBuf, ModuleOwners> = BTreeMap::new();
    let mut edges = BTreeMap::new();
    for (root, production, non_test_root, manifest_dir) in roots {
        let directory = root.parent().expect("Cargo target directory").to_path_buf();
        let mut pending = VecDeque::from([(root.clone(), directory, production, non_test_root)]);
        let mut seen = HashSet::new();
        while let Some((path, directory, active, non_test_active)) = pending.pop_front() {
            if !seen.insert((path.clone(), directory.clone(), active, non_test_active)) {
                continue;
            }
            // A file can resolve relative modules differently as a target root or a module.
            // Keep eligibility from the file itself so this can also be reused by test roots.
            let scanned =
                match edges.entry((path.clone(), directory.clone(), manifest_dir.clone())) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let scanned = original(&path)?.map(|source| {
                            let scan = crate::modules::external_with_manifest(
                                &source,
                                &path,
                                &directory,
                                manifest_dir.as_deref(),
                            );
                            let children =
                                scan.modules
                                    .into_iter()
                                    .filter_map(|module| {
                                        let file =
                                            module.paths.iter().map(|path| normalize(path)).find(
                                                |path| path.starts_with(copy) && exists(path),
                                            )?;
                                        Some((
                                            file,
                                            normalize(&module.directory),
                                            module.production,
                                            module.non_test,
                                            module.is_module,
                                        ))
                                    })
                                    .collect::<Vec<_>>();
                            (
                                children,
                                scan.has_unresolvable_non_test_include,
                                scan.unresolved_production_include,
                            )
                        });
                        entry.insert(scanned)
                    }
                };
            let Some((children, has_unresolvable, unresolved_production)) = scanned else {
                continue;
            };
            let record = files.entry(path).or_default();
            record.consumers.insert(root.clone());
            if active {
                record.production.insert(root.clone());
                record.unresolved_production_include |= *unresolved_production;
            }
            if non_test_active {
                record.non_test.insert(root.clone());
                if *has_unresolvable {
                    record.unresolvable_non_test_include = true;
                }
            }
            for (child, child_dir, mod_prod, mod_non_test, is_mod) in children {
                if *is_mod {
                    pending.push_back((
                        child.clone(),
                        child_dir.clone(),
                        active && *mod_prod,
                        non_test_active && *mod_non_test,
                    ));
                } else if non_test_active && *mod_non_test {
                    let child_record = files.entry(child.clone()).or_default();
                    child_record.consumers.insert(root.clone());
                    child_record.non_test.insert(root.clone());
                    child_record.raw_included = true;
                }
            }
        }
    }
    Ok(files)
}

/// The source files that some target of some package of the workspace is known to
/// compile, in tests or out of them, other than the production code of `package`: what
/// the module declarations and includes that can be followed lead to from the tests, the
/// examples, the build scripts and the other packages, and the modules of `package` that
/// are marked not to be mutated.
///
/// A file that the production code of `package` leads to is never one of them, whoever
/// else compiles it: it is analysed, or it is a change that was not evaluated.
pub(super) fn workspace_source_files(
    metadata: &Metadata,
    package: &str,
    in_copy: &dyn Fn(&Path) -> Result<PathBuf>,
    copy: &Path,
    original: impl FnMut(&Path) -> Result<Option<String>>,
) -> Result<HashSet<PathBuf>> {
    // A root shared by packages is a root of each, with its own `CARGO_MANIFEST_DIR`.
    let mut roots: BTreeMap<(PathBuf, Option<PathBuf>), bool> = BTreeMap::new();
    for owner in &metadata.packages {
        let manifest_dir = owner
            .manifest_path
            .parent()
            .and_then(|dir| in_copy(dir).ok());
        for target in &owner.targets {
            if let Ok(path) = in_copy(&target.src_path)
                && path.is_file()
            {
                let root = roots.entry((path, manifest_dir.clone())).or_insert(false);
                *root |= owner.name == package && target.is_production();
            }
        }
    }
    known_outside_production(
        roots
            .into_iter()
            .map(|((root, manifest_dir), production)| (root, production, manifest_dir)),
        copy,
        original,
    )
}

/// The files the roots lead to that no production root (`true`) leads to as code to be
/// mutated.
pub(super) fn known_outside_production(
    roots: impl IntoIterator<Item = (PathBuf, bool, Option<PathBuf>)>,
    copy: &Path,
    original: impl FnMut(&Path) -> Result<Option<String>>,
) -> Result<HashSet<PathBuf>> {
    let graph = source_graph_with_non_test(
        roots
            .into_iter()
            .map(|(root, production, manifest_dir)| (root, production, true, manifest_dir)),
        copy,
        |path| path.is_file(),
        original,
    )?;
    Ok(graph
        .into_iter()
        .filter(|(_, owners)| owners.production.is_empty())
        .map(|(path, _)| path)
        .collect())
}

/// Resolves `.` and `..` without touching the file system.
pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(super) fn relative_source(path: &Path, package: &Path) -> PathBuf {
    for (depth, ancestor) in package.ancestors().enumerate() {
        if let Ok(local) = path.strip_prefix(ancestor) {
            let mut relative: PathBuf = std::iter::repeat_n("..", depth).collect();
            relative.push(local);
            return relative;
        }
    }
    path.to_path_buf()
}

/// Rewrites `path = "../outside"` dependencies of a manifest to absolute paths when they
/// point outside `workspace`. Returns `(rewritten_manifest, external_dep_paths)`.
pub(super) fn absolutize_path_dependencies_with_externals(
    manifest: &str,
    manifest_dir: &Path,
    workspace: &Path,
    copy: &Path,
) -> Result<(Option<String>, Vec<PathBuf>)> {
    use toml_edit::{DocumentMut, Item, TableLike, value};

    fn fix(
        deps: &mut dyn TableLike,
        dirs: (&Path, &Path, &Path),
        changed: &mut bool,
        externals: &mut Vec<PathBuf>,
    ) {
        let (manifest_dir, workspace, copy) = dirs;
        for (_, dep) in deps.iter_mut() {
            let Some(dep) = dep.as_table_like_mut() else {
                continue;
            };
            let Some(path) = dep.get("path").and_then(Item::as_str) else {
                continue;
            };
            let absolute = Path::new(path).is_absolute();
            let target = normalize(&manifest_dir.join(path));
            let rewritten = match target.strip_prefix(workspace) {
                // Outside the workspace: not copied, so point at the original.
                Err(_) => {
                    externals.push(target.clone());
                    target
                }
                // Inside, but spelled as an absolute path: that is the original too, and
                // the build has to use the copy.
                Ok(inside) if absolute => copy.join(inside),
                Ok(_) => continue,
            };
            dep.insert("path", value(rewritten.to_string_lossy().into_owned()));
            *changed = true;
        }
    }
    const SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    fn fix_sections(
        table: &mut dyn TableLike,
        dirs: (&Path, &Path, &Path),
        changed: &mut bool,
        externals: &mut Vec<PathBuf>,
    ) {
        for section in SECTIONS {
            if let Some(deps) = table.get_mut(section).and_then(Item::as_table_like_mut) {
                fix(deps, dirs, changed, externals);
            }
        }
    }

    let mut doc: DocumentMut = manifest.parse().context("parsing Cargo.toml")?;
    let mut changed = false;
    let mut externals = Vec::new();
    let dirs = (manifest_dir, workspace, copy);
    fix_sections(doc.as_table_mut(), dirs, &mut changed, &mut externals);
    if let Some(ws) = doc.get_mut("workspace").and_then(Item::as_table_like_mut) {
        fix_sections(ws, dirs, &mut changed, &mut externals);
    }
    for per_key in ["target", "patch"] {
        let Some(outer) = doc.get_mut(per_key).and_then(Item::as_table_like_mut) else {
            continue;
        };
        for (_, inner) in outer.iter_mut() {
            let Some(inner) = inner.as_table_like_mut() else {
                continue;
            };
            if per_key == "target" {
                fix_sections(inner, dirs, &mut changed, &mut externals);
            } else {
                fix(inner, dirs, &mut changed, &mut externals);
            }
        }
    }
    Ok((changed.then(|| doc.to_string()), externals))
}

#[cfg(test)]
pub(super) fn absolutize_path_dependencies(
    manifest: &str,
    manifest_dir: &Path,
    workspace: &Path,
    copy: &Path,
) -> Result<Option<String>> {
    Ok(absolutize_path_dependencies_with_externals(manifest, manifest_dir, workspace, copy)?.0)
}

/// The directory of the marks in a working directory: made if it is not there, used if
/// it is one. Anything else of that name (a file, a link) is somebody's, in a directory
/// that was given to work in before it was this tool's: it is left alone and said.
pub(super) fn marks_dir(work: &Path) -> Result<PathBuf> {
    let marks = work_directory(work, "marks")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&marks, fs::Permissions::from_mode(0o700))?;
    }
    Ok(marks)
}

pub(super) fn work_directory(work: &Path, name: &str) -> Result<PathBuf> {
    let path = work.join(name);
    match fs::symlink_metadata(&path) {
        Ok(found) if found.is_dir() => {}
        Ok(_) => bail!(
            "{} is in the way: the working directory needs a directory of that name, and \
             this is not one. Move it, or choose another --work-dir",
            path.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?
        }
        Err(err) => return Err(err).with_context(|| format!("inspecting {}", path.display())),
    }
    Ok(path)
}

/// Makes the file by which a run says that it gave up: there for the run, and gone when
/// the run could not go on as its mutant. The runtime only has to take it away, which
/// it can do on a full disk too. The exit status would say the same, but only that of
/// the tests themselves: a program a test started gives its status to the test, which
/// fails for it.
///
/// The file is new: one of the same name that is there already is left as it is, and
/// another name is tried.
pub(super) fn reserve_file(
    dir: &Path,
    label: &str,
    runs: &std::sync::atomic::AtomicUsize,
) -> Result<PathBuf> {
    // The tests run in a directory of their own, and so does what they start: a place
    // given from here (`TMPDIR=.`) has to be the same place there.
    let dir = std::path::absolute(dir).unwrap_or(dir.to_path_buf());
    loop {
        let mark = dir.join(format!(
            "tmt-{label}-{}-{}",
            std::process::id(),
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&mark)
        {
            Ok(_) => return Ok(mark),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            // If it cannot be made, nothing could be told from the run.
            Err(err) => {
                return Err(err).with_context(|| format!("creating {}", mark.display()));
            }
        }
    }
}

/// Takes the mark away after the run and says whether the run had given up (the mark
/// was gone). Anything else that keeps it from being taken away leaves the question
/// open, and is an error rather than an answer.
pub(super) fn release_mark(mark: &Path) -> Result<bool> {
    match fs::remove_file(mark) {
        Ok(()) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err).with_context(|| {
            format!(
                "removing {}: cannot tell whether the tests ran the mutant to the end",
                mark.display()
            )
        }),
    }
}

#[cfg(test)]
mod graph_tests {
    use super::*;

    #[test]
    fn cloned_tree_is_independent() {
        let base = std::env::temp_dir().join(format!("tmt-clone-tree-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let (src, dst) = (base.join("src"), base.join("dst"));
        fs::create_dir_all(src.join("nested/empty")).unwrap();
        fs::write(src.join("nested/file"), "before").unwrap();
        fs::write(
            src.join("Cargo.toml"),
            format!(
                "[dependencies]\nlocal = {{path = {:?}}}\n",
                src.join("nested")
            ),
        )
        .unwrap();
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        set_copy_modified(&src.join("nested/file"), modified).unwrap();
        clone_dir_tree(&src, &dst).unwrap();
        assert_eq!(
            fs::metadata(dst.join("nested/file"))
                .unwrap()
                .modified()
                .unwrap(),
            modified
        );
        let manifest = fs::read_to_string(dst.join("Cargo.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(
            manifest["dependencies"]["local"]["path"].as_str(),
            dst.join("nested").to_str()
        );
        fs::write(src.join("nested/file"), "after").unwrap();
        assert_eq!(fs::read(dst.join("nested/file")).unwrap(), b"before");
        assert!(dst.join("nested/empty").is_dir());
        assert!(clone_dir_tree(&src, &src.join("child")).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dst, src.join("link")).unwrap();
            assert!(clone_dir_tree(&src, &base.join("linked")).is_err());
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn worker_cache_retargets_internal_links_and_rejects_external_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let base = std::env::temp_dir().join(format!("tmt-worker-cache-{}", std::process::id()));
        let src = base.join("target");
        let dst = base.join("worker");
        fs::create_dir_all(src.join("tmp")).unwrap();
        fs::write(src.join("tmp/stale"), "").unwrap();
        fs::write(src.join(".tmt-lock"), "").unwrap();
        fs::write(src.join("artifact"), "old").unwrap();
        symlink(src.join("artifact"), src.join("link")).unwrap();
        copy_build_cache(&src, &dst).unwrap();
        assert!(!dst.join("tmp/stale").exists());
        assert!(!dst.join(".tmt-lock").exists());
        fs::write(dst.join("artifact"), "new").unwrap();
        assert_eq!(fs::read(dst.join("link")).unwrap(), b"new");
        assert_eq!(fs::read(src.join("link")).unwrap(), b"old");
        symlink(&base, src.join("outside")).unwrap();
        assert!(copy_build_cache(&src, &base.join("bad")).is_err());
        assert!(clear_scratch(&src.join("outside")).is_err());
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o500)).unwrap();
        clear_scratch(&dst).unwrap();
        assert!(!dst.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_file_an_earlier_run_wrote_is_read_once_from_the_users_tree_for_the_whole_run() {
        let base = std::env::temp_dir().join(format!("tmt-warm-read-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (workspace, work) = (base.join("workspace"), base.join("work"));
        let root = work.join("src");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let (user, copied) = (workspace.join("src/lib.rs"), root.join("src/lib.rs"));
        fs::write(&user, "checked\n").unwrap();
        // An earlier run instrumented the file: the copy is not the user's text.
        fs::write(&copied, "instrumented\n").unwrap();
        fs::write(work.join(WRITTEN_LOG), "src/lib.rs\n").unwrap();
        let state = WorkCopy::open(&work, &root);
        sync_file(&user, &copied, &state).unwrap();
        assert_eq!(
            state.original(&copied, &workspace).unwrap().as_deref(),
            Some("checked\n")
        );
        // The user edits the file while the run goes on: the run keeps to what it read,
        // in what it analyses and in what it puts back into the copy.
        fs::write(&user, "// edited\nchecked\n").unwrap();
        assert_eq!(
            state.original(&copied, &workspace).unwrap().as_deref(),
            Some("checked\n")
        );
        assert_eq!(
            state.copied(&copied, &workspace).unwrap(),
            Copied::Text("checked\n".into())
        );
        state.settle(&workspace).unwrap();
        assert_eq!(fs::read_to_string(&copied).unwrap(), "checked\n");
        // A plain copy is read where it is; one that is not UTF-8 is said to be so.
        let plain = root.join("src/plain.rs");
        fs::write(&plain, b"\xff\n").unwrap();
        assert_eq!(state.copied(&plain, &workspace).unwrap(), Copied::NotText);
        assert!(state.original(&plain, &workspace).is_err());
        assert_eq!(
            state.copied(&root.join("src/none.rs"), &workspace).unwrap(),
            Copied::Missing
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_file_the_production_code_includes_from_the_manifest_directory_is_analysed_and_not_excused()
    {
        let copy = std::env::temp_dir()
            .join(format!("tmt-graph-manifest-{}", std::process::id()))
            .join("src");
        let _ = fs::remove_dir_all(&copy);
        let package = copy.join("pkg");
        let lib = package.join("src/lib.rs");
        let rules = package.join("src/rules.rs");
        let test = package.join("tests/it.rs");
        let helper = package.join("tests/helper.rs");
        let example = package.join("examples/demo.rs");
        let include = "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/rules.rs\"));\n";
        let sources = BTreeMap::from([
            (lib.clone(), include.to_string()),
            (rules.clone(), "pub fn limit() {}\n".to_string()),
            (test.clone(), format!("{include}mod helper;\n")),
            (helper.clone(), "fn help() {}\n".to_string()),
            (example.clone(), "fn main() {}\n".to_string()),
        ]);
        for path in sources.keys() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::File::create(path).unwrap();
        }
        let original = |path: &Path| Ok(sources.get(path).cloned());
        let roots = || {
            [
                (lib.clone(), true, Some(package.clone())),
                (test.clone(), false, Some(package.clone())),
                (example.clone(), false, Some(package.clone())),
            ]
        };
        // The graph of what is mutated resolves the include as cargo does.
        let graph = source_graph_of_targets(roots(), &copy, original).unwrap();
        assert!(graph.contains_key(&rules), "{:?}", graph.keys());
        // A file that only the tests or an example compile is accounted for without being
        // analysed; one that the production code compiles never is, whoever else does too.
        let known = known_outside_production(roots(), &copy, original).unwrap();
        assert!(known.contains(&helper) && known.contains(&example) && known.contains(&test));
        assert!(
            !known.contains(&rules) && !known.contains(&lib),
            "{known:?}"
        );
        fs::remove_dir_all(copy.parent().unwrap()).unwrap();
    }
}
