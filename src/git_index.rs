//! A disposable Git index for tests that enumerate files tracked in the source workspace.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};

/// Clears what would point Git, run by a command in the working copy (a build, a test, a
/// wrapper), away from the copy: the repository redirections, and the configuration that
/// `git rev-parse --local-env-vars` lists as belonging to one repository (the file of
/// `GIT_CONFIG` and the injected `GIT_CONFIG_COUNT` / `GIT_CONFIG_PARAMETERS`). This is
/// the one place, with `user_repository`, that says which variables each kind of command
/// is run without.
pub(crate) fn remove_git_overrides(command: &mut Command) {
    for key in REPOSITORY_REDIRECTS
        .iter()
        .chain(&["GIT_CONFIG"])
        .chain(&INJECTED_CONFIG)
    {
        command.env_remove(key);
    }
}

/// Configuration given in the environment, which applies to whatever repository Git
/// is run in.
const INJECTED_CONFIG: [&str; 2] = ["GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS"];

/// Environment variables that point Git at another repository, index, work tree or
/// object store than the one a directory belongs to.
const REPOSITORY_REDIRECTS: [&str; 13] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// Environment variables that change what the arguments of a Git command mean: how a
/// pathspec matches, and how a patch is written.
const REINTERPRETERS: [&str; 7] = [
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    // Takes precedence over `-U0` on the command line.
    "GIT_DIFF_OPTS",
    "GIT_EXTERNAL_DIFF",
    // The file `git config` reads, of no use to any command run here.
    "GIT_CONFIG",
];

/// Git as every question about the user's repository is asked of it: about the
/// repository that `dir` is in, whatever the environment says (a hook, a linked work
/// tree and `git rebase --exec` all export `GIT_DIR` or `GIT_INDEX_FILE`), with
/// pathspecs and patches meaning what the callers wrote.
///
/// Injected configuration (`GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`,
/// `GIT_CONFIG_GLOBAL`) is kept: it is the user's configuration as much as
/// `~/.gitconfig` is, and a container may need its `safe.directory` to read the
/// repository at all. What configuration could change in an answer is pinned by the
/// options of each call instead (see `PINNED_DIFF`).
pub(crate) fn user_repository(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    for key in REPOSITORY_REDIRECTS.iter().chain(&REINTERPRETERS) {
        command.env_remove(key);
    }
    command
}

/// Options that make `git diff` say the same whatever `diff.*` is configured: no rename
/// or copy detection (a copied file is a new file, all of it), no external driver or
/// text conversion, a submodule as one line (`diff.submodule=diff` would inline a patch
/// with context lines), a changed submodule shown even where it is configured ignored.
pub(crate) const PINNED_DIFF: [&str; 7] = [
    "--no-renames",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--submodule=short",
    "--ignore-submodules=none",
    "--no-relative",
];

/// Git as it is run on the disposable repository of the working copy: like any command in
/// the copy, without what would point it elsewhere and without the injected configuration
/// (an injected `core.fsmonitor` would run a hook on it). The repository is this
/// process's own, so it is declared safe on the command line, where git takes the
/// declaration from (a user whose files a container maps to another owner).
fn copy_repository(copy: &Path) -> Result<Command> {
    let copy = copy
        .canonicalize()
        .with_context(|| format!("resolving {}", copy.display()))?;
    let mut command = Command::new("git");
    remove_git_overrides(&mut command);
    command
        .arg("-c")
        .arg(format!("safe.directory={}", copy.display()))
        .arg("-C")
        .arg(&copy);
    Ok(command)
}

fn output(result: Output, operation: &str) -> Result<Vec<u8>> {
    if !result.status.success() {
        bail!(
            "git {operation} failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(result.stdout)
}

/// Copy the workspace-relative stage entries without linking to the source repository.
///
/// The questions about the user's repository are `user_repository`'s: the injected
/// configuration stays (a container may need its `safe.directory` to read it at all). The
/// new repository in the copy is `copy_repository`'s.
pub(crate) fn snapshot(workspace: &Path, copy: &Path) -> Result<()> {
    if !fs::symlink_metadata(copy)?.is_dir() {
        bail!(
            "cannot make a Git index in {}: not a directory",
            copy.display()
        );
    }
    let metadata = copy.join(".git");
    match fs::symlink_metadata(&metadata) {
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("inspecting {}", metadata.display())),
        Ok(_) => bail!("refusing to replace Git metadata in {}", metadata.display()),
    }

    let format = output(
        user_repository(workspace)
            .args(["rev-parse", "--show-object-format"])
            .output()
            .context("reading the source Git object format")?,
        "rev-parse --show-object-format",
    )?;
    let format = std::str::from_utf8(&format)?.trim();
    let entries = output(
        user_repository(workspace)
            .args(["ls-files", "--cached", "--stage", "-z"])
            .output()
            .context("reading the source Git index")?,
        "ls-files --cached --stage",
    )?;
    output(
        copy_repository(copy)?
            .args(["init", "--quiet", "--template="])
            .arg(format!("--object-format={format}"))
            .output()
            .context("creating an isolated Git repository")?,
        "init",
    )?;

    let mut child = copy_repository(copy)?
        .args(["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting Git to write the isolated index")?;
    let written = child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(&entries);
    let updated = child
        .wait_with_output()
        .context("waiting for Git to write the isolated index")?;
    output(updated, "update-index --index-info")
        .and_then(|_| written.context("writing the isolated Git index"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("tmt-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[test]
    fn every_copy_command_excludes_ambient_repository_overrides() {
        let mut command = Command::new("cargo");
        remove_git_overrides(&mut command);
        let overrides = command
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        let removed: Vec<_> = overrides
            .iter()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_str().unwrap())
            .collect();
        // What `git rev-parse --local-env-vars` lists, and the namespace of server hooks.
        let mut expected = vec![
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_DIR",
            "GIT_GRAFT_FILE",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_NAMESPACE",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_OBJECT_DIRECTORY",
            "GIT_PREFIX",
            "GIT_REPLACE_REF_BASE",
            "GIT_SHALLOW_FILE",
            "GIT_WORK_TREE",
        ];
        expected.sort_unstable();
        assert_eq!(removed, expected);
    }

    #[test]
    fn a_question_about_the_users_repository_ignores_what_would_redirect_or_reinterpret_it() {
        use std::ffi::OsStr;
        let command = user_repository(Path::new("/some/workspace"));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, [OsStr::new("-C"), OsStr::new("/some/workspace")]);
        let overrides = command
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        for name in [
            // Another repository, index, work tree or object store.
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            // Another meaning of `-- '*.rs'` and of `-U0`.
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
            "GIT_DIFF_OPTS",
            "GIT_EXTERNAL_DIFF",
        ] {
            assert_eq!(overrides.get(OsStr::new(name)), Some(&None), "{name}");
        }
        // The user's configuration stays the user's: `safe.directory` may come this way.
        for name in [
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
        ] {
            assert_eq!(overrides.get(OsStr::new(name)), None, "{name}");
        }
        // What that configuration could change in a diff is said on the command line.
        for option in [
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
        ] {
            assert!(PINNED_DIFF.contains(&option), "{option}");
        }
    }

    #[test]
    fn an_index_snapshot_keeps_staged_paths_relative_to_the_workspace() {
        let source = TestDirectory::new("index-source");
        let copy = TestDirectory::new("index-copy");
        let workspace = source.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        git(&source.0, &["init", "--quiet", "--object-format=sha256"]);
        git(
            &source.0,
            &["remote", "add", "origin", "source-only-remote"],
        );
        fs::write(source.0.join("outside"), "outside workspace").unwrap();
        fs::write(workspace.join("manifest"), "staged").unwrap();
        fs::write(workspace.join("deleted path"), "staged").unwrap();
        fs::write(workspace.join("unicode-猫"), "staged").unwrap();
        git(&source.0, &["add", "."]);
        fs::write(workspace.join("manifest"), "changed").unwrap();
        fs::remove_file(workspace.join("deleted path")).unwrap();
        fs::write(workspace.join("untracked"), "untracked").unwrap();
        fs::write(copy.0.join("manifest"), "changed").unwrap();

        snapshot(&workspace, &copy.0).unwrap();

        assert_eq!(
            git(&copy.0, &["ls-files", "--stage", "-z"]),
            git(&workspace, &["ls-files", "--stage", "-z"])
        );
        assert_eq!(
            git(&copy.0, &["rev-parse", "--show-object-format"]),
            b"sha256\n"
        );
        assert!(git(&copy.0, &["remote"]).is_empty());
        assert!(!copy.0.join(".git/objects/info/alternates").exists());
        assert!(!copy.0.join(".git/hooks").exists());
    }

    #[test]
    fn an_index_snapshot_refuses_existing_git_metadata() {
        let source = TestDirectory::new("index-existing-source");
        let copy = TestDirectory::new("index-existing-copy");
        git(&source.0, &["init", "--quiet"]);
        let metadata = copy.0.join(".git");
        fs::write(&metadata, "leave this alone").unwrap();

        assert!(snapshot(&source.0, &copy.0).is_err());
        assert_eq!(fs::read_to_string(metadata).unwrap(), "leave this alone");
    }

    #[cfg(unix)]
    #[test]
    fn an_index_snapshot_reports_a_destination_it_cannot_inspect() {
        use std::os::unix::fs::PermissionsExt;

        let source = TestDirectory::new("index-unreadable-source");
        let copy = TestDirectory::new("index-unreadable-copy");
        git(&source.0, &["init", "--quiet"]);
        let metadata = copy.0.join(".git");
        fs::set_permissions(&copy.0, fs::Permissions::from_mode(0o000)).unwrap();
        let inspected = fs::symlink_metadata(&metadata).map(|_| ());
        let result = snapshot(&source.0, &copy.0);
        fs::set_permissions(&copy.0, fs::Permissions::from_mode(0o700)).unwrap();

        // Whoever may search every directory (root) sees that there is no metadata.
        if inspected.is_err_and(|err| err.kind() == ErrorKind::PermissionDenied) {
            // Only a missing `.git` says that the destination is free.
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.starts_with(&format!("inspecting {}", metadata.display())),
                "{message}"
            );
            assert!(!metadata.exists());
        }
    }
}
