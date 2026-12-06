//! Build a land that follows history, window by window.
//!
//! Each window's commits are made in a private checkout that holds the
//! window's saved files, so commit hooks see exactly what is being committed.
//! The user's own checkout is attached to the land transaction like any land,
//! but its index and files stay as they were saved: they already hold the
//! final state, and other tools or people may be using them.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::commits::{Tip, create_commits, saved_entries};
use super::state::TRANSACTION_REF_PREFIX;
use super::windows::{WindowPlan, name_saves};
use crate::babysit::launchable;
use crate::git::{
    Hooks, KiteBase, changed_paths, check_ref, current_worktree_key, empty_tree, execute_git,
    execute_git_with, repo_root, short_sha,
};

/// Private checkouts live in a folder named after their land transaction, so
/// recovery can find one left behind by an interrupted land.
const CHECKOUT_PREFIX: &str = "kite-land-";

/// Builds every window's commits on `transaction_ref` and returns the files
/// commit hooks changed, which are then updated in the user's checkout.
pub(super) fn land_windows(
    base: &KiteBase,
    pre_land_sha: &str,
    transaction_ref: &str,
    windows: &[WindowPlan],
    commit_hooks: &[String],
    hooks: Hooks,
) -> Result<HashSet<String>> {
    if check_ref(transaction_ref).as_deref() != Some(pre_land_sha) {
        anyhow::bail!("Kite's reserved land transaction ref moved before rewriting began");
    }
    execute_git(&["symbolic-ref", "HEAD", transaction_ref])?;

    let checkout = PrivateCheckout::add(pre_land_sha, transaction_ref)?;
    let built = checkout.run(|| {
        build_windows(
            base,
            pre_land_sha,
            transaction_ref,
            windows,
            commit_hooks,
            hooks,
        )
    });
    checkout.remove();
    let hook_changes = built?;
    // Without hook changes the landed tree is the saved one, already in place.
    if hook_changes.is_empty() {
        return Ok(hook_changes);
    }

    // A two-way switch from the saved tip to the landed history touches only
    // the files hooks changed, and refuses to overwrite one edited meanwhile.
    // Refresh first so files whose timestamps changed are not mistaken for edits.
    let _ = execute_git(&["update-index", "-q", "--refresh"]);
    execute_git(&["read-tree", "-m", "-u", pre_land_sha, "HEAD"])
        .context("Could not update the files commit hooks changed")?;
    Ok(hook_changes)
}

/// The hooks Git runs for a commit.
const COMMIT_HOOKS: [&str; 4] = [
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
];

/// The commit hooks the private checkout has to hold for Git to run them
/// there: those Git runs here from a relative `core.hooksPath`, which
/// resolves inside whichever checkout commits. Named as paths from a
/// checkout's root.
pub(super) fn commit_hooks_to_carry() -> Result<Vec<String>> {
    // Unset means Git's own hooks directory, which every checkout shares.
    let Ok(configured) = execute_git(&["config", "--type=path", "--get", "core.hooksPath"]) else {
        return Ok(Vec::new());
    };
    let hooks_path = configured.trim_end_matches('\n');
    // An absolute path is one directory, the same from every checkout.
    if !Path::new(hooks_path).is_relative() {
        return Ok(Vec::new());
    }
    // A relative path names a directory in each checkout, and the hooks at
    // stake are the ones Git runs from it here. There are none when the
    // setting is a global convention this repository does not follow.
    let here = repo_root()?.join(hooks_path);
    // As a saved file is named: Git reads `<commit>:./path` from the
    // directory it is run in.
    let directory = hooks_path.trim_end_matches('/').trim_start_matches("./");
    Ok(COMMIT_HOOKS
        .iter()
        .filter(|hook| launchable(&here.join(hook)))
        .map(|hook| format!("{directory}/{hook}"))
        .collect())
}

const WITHOUT_THE_HOOK: &str =
    "Land with the default granularity to run it, or pass --no-verify to skip hooks.";

/// Refuses, before anything is planned, a land bound to skip one of `hooks`:
/// one that is not among the files of a window to commit, given as its saves
/// and the last of them. The private checkout holds a window's files and no
/// others while it commits the window. Husky generates a whole hooks
/// directory that ignores itself; a hook can be generated into a tracked
/// directory, or added by a later save than the first.
///
/// The files are only asked about by name here. Whether Git would run each
/// hook is settled by [`ensure_hooks_would_run`], once they are checked out.
pub(super) fn ensure_hooks_are_saved<'a>(
    hooks: &[String],
    windows: impl Iterator<Item = (&'a Range<usize>, &'a str)>,
) -> Result<()> {
    let windows: Vec<_> = windows.collect();
    let (Some(first), false) = (hooks.first(), windows.is_empty()) else {
        return Ok(());
    };
    const SKIPPED: &str = "This granularity commits in a private checkout of the saved files, where Git would not find the hook and would commit without running it.";
    // The hooks path leaves the repository at once, for a directory that is
    // not there beside the private checkout. Git has no saved file to look
    // up.
    if first.starts_with("../") {
        anyhow::bail!(
            "The commit hook `{first}` (core.hooksPath) is not among the saved files. {SKIPPED} {WITHOUT_THE_HOOK} No history was rewritten."
        );
    }
    // Each hook in each window's files, asked in one call.
    let names: String = hooks
        .iter()
        .flat_map(|hook| {
            windows
                .iter()
                .map(move |(_, save)| format!("{save}:{hook}\n"))
        })
        .collect();
    let held = lead_to_saved_files(&names)?;
    anyhow::ensure!(
        held.len() == hooks.len() * windows.len(),
        "Git did not say whether the saves hold each commit hook"
    );
    for (hook, held) in hooks.iter().zip(held.chunks(windows.len())) {
        let Some(lacking) = held.iter().position(|held| !held) else {
            continue;
        };
        // In the last save and not in this window: a later save added it.
        let lacking = match held.last() {
            Some(true) => format!("the files of {}", name_saves(windows[lacking].0)),
            _ => "the saved files".to_string(),
        };
        anyhow::bail!(
            "The commit hook `{hook}` (core.hooksPath) is not among {lacking}. {SKIPPED} {WITHOUT_THE_HOOK} No history was rewritten."
        );
    }
    Ok(())
}

/// Refuses to commit in this checkout, the private one, without one of
/// `hooks`. Asked of the files themselves, now that a window's are checked
/// out, this is what Git is about to do: it finds a hook saved without its
/// executable bit, or one a sparse checkout leaves out, and does not run it.
fn ensure_hooks_would_run(hooks: &[String]) -> Result<()> {
    let root = repo_root()?;
    if let Some(hook) = hooks.iter().find(|hook| !launchable(&root.join(hook))) {
        anyhow::bail!(
            "The commit hook `{hook}` (core.hooksPath) is missing or not executable among these saved files. This granularity commits in a private checkout of them, where Git would commit without running it. {WITHOUT_THE_HOOK}"
        );
    }
    Ok(())
}

/// Whether a checkout of each `<commit>:<path>`, one to a line, would lead to
/// a saved file there. Git follows the saved symlinks on the way, and `..`,
/// as the files of that checkout would.
fn lead_to_saved_files(names: &str) -> Result<Vec<bool>> {
    let answers = execute_git_with(
        &["cat-file", "--batch-check", "--follow-symlinks"],
        &[],
        Some(names.as_bytes()),
    )?;
    // In order, a line each: `<id> <type> <size>`, or `<name> missing`. A
    // path Git could not follow to a saved file takes a second line.
    let mut answers = answers.lines();
    let mut held = Vec::new();
    while let Some(answer) = answers.next() {
        held.push(match answer.split(' ').next() {
            // It leaves the saved files for the path on the next line. An
            // absolute one is the same file from every checkout.
            Some("symlink") => answers
                .next()
                .is_some_and(|target| Path::new(target).is_absolute()),
            // It leads to nothing the saves hold, named on the next line.
            Some("dangling" | "loop" | "notdir") => {
                answers.next();
                false
            }
            _ => !answer.ends_with(" missing"),
        });
    }
    Ok(held)
}

/// Removes the private checkout an interrupted land left behind, if any.
/// Best effort, like removing it after a land: it holds nothing the saves
/// do not, and `git worktree prune` forgets it once its directory is gone.
pub(super) fn remove_abandoned_checkout(transaction_ref: &str) {
    let Some(name) = checkout_name(transaction_ref) else {
        return;
    };
    let Ok(listed) = execute_git(&["worktree", "list", "--porcelain"]) else {
        return;
    };
    for path in listed
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
    {
        let path = Path::new(path);
        if let Some(folder) = path
            .parent()
            .filter(|folder| folder.file_name().is_some_and(|file| file == name.as_str()))
        {
            remove_checkout(path, folder);
        }
    }
}

fn checkout_name(transaction_ref: &str) -> Option<String> {
    transaction_ref
        .strip_prefix(TRANSACTION_REF_PREFIX)
        .map(|id| format!("{CHECKOUT_PREFIX}{id}"))
}

/// Runs inside the private checkout.
fn build_windows(
    base: &KiteBase,
    pre_land_sha: &str,
    transaction_ref: &str,
    windows: &[WindowPlan],
    commit_hooks: &[String],
    hooks: Hooks,
) -> Result<HashSet<String>> {
    // Share the user's checkout's transaction ref, so every commit made here
    // is recorded where recovery already looks for it.
    execute_git(&["symbolic-ref", "HEAD", transaction_ref])?;
    let mut tip = match base {
        KiteBase::Commit(base_sha) => {
            execute_git(&[
                "-c",
                "submodule.recurse=false",
                "reset",
                "-q",
                "--hard",
                base_sha,
            ])?;
            Tip {
                commit: Some(base_sha.clone()),
                tree: execute_git(&["rev-parse", &format!("{base_sha}^{{tree}}")])?
                    .trim()
                    .to_string(),
            }
        }
        // An unborn transaction branch makes the first landed commit a root.
        KiteBase::Root => {
            execute_git(&["update-ref", "-d", transaction_ref, pre_land_sha])?;
            Tip {
                commit: None,
                tree: empty_tree()?,
            }
        }
    };

    let mut hook_changes = HashSet::new();
    let mut previous_save = base.tree_ish()?;
    let last = windows.len().saturating_sub(1);
    for (position, window) in windows.iter().enumerate() {
        let landed = land_window(&previous_save, window, hooks, commit_hooks, tip);
        let (landed, changed) = landed.with_context(|| {
            let mut context = format!("Could not land {}", name_saves(&window.saves));
            if position < last {
                context.push_str(
                    ". Earlier saves land exactly as they were made; if a hook rejects work a later save fixed, land with --no-verify or a coarser --granularity",
                );
            }
            context
        })?;
        tip = landed;
        hook_changes.extend(changed);
        previous_save = window.save.clone();
    }
    Ok(hook_changes)
}

/// Lands one window on `tip`: checks out its last save's files, carrying
/// committed hook edits to files the window leaves alone, then commits its
/// groups from the save's exact entries.
fn land_window(
    previous_save: &str,
    window: &WindowPlan,
    hooks: Hooks,
    commit_hooks: &[String],
    tip: Tip,
) -> Result<(Tip, HashSet<String>)> {
    let entries = saved_entries(previous_save, &window.save)?;
    let target = apply_entries(&tip.tree, &entries)?;
    // `--reset` also discards edits a hook left unstaged in an earlier
    // window. They were never committed, and this checkout is Kite's alone.
    // Submodules stay as they are: their pointers are staged from the save.
    execute_git(&[
        "-c",
        "submodule.recurse=false",
        "read-tree",
        "-u",
        "--reset",
        &target,
    ])?;
    // Unstage again: each group stages its own files.
    match tip.commit {
        Some(_) => execute_git(&["-c", "submodule.recurse=false", "reset", "-q"])?,
        None => execute_git(&["read-tree", "--empty"])?,
    };

    if !window.commits.is_empty() {
        ensure_hooks_would_run(commit_hooks)?;
    }
    let (tip, hook_changes) = create_commits(&window.commits, hooks, &entries, tip)?;
    for path in changed_paths(&target, &tip.tree)? {
        if !hook_changes.contains(&path) {
            anyhow::bail!(
                "The landed contents of {path:?} differ from save {} without a committed hook change.",
                short_sha(&window.save)
            );
        }
    }
    Ok((tip, hook_changes))
}

/// `tree` with `entries` applied, written through a scratch index so the
/// checkout's own index is untouched.
fn apply_entries(tree: &str, entries: &HashMap<String, String>) -> Result<String> {
    if entries.is_empty() {
        return Ok(tree.to_string());
    }
    // Sorted, so a file replaced by a directory is removed before the
    // directory's files are added, as `diff-tree` lists them.
    let mut paths: Vec<&String> = entries.keys().collect();
    paths.sort();
    let records: String = paths
        .into_iter()
        .map(|path| entries[path].as_str())
        .collect();

    let index = PathBuf::from(current_worktree_key()?).join("kite-window-index");
    let index_path = index
        .to_str()
        .context("Git's directory path must be valid UTF-8")?;
    let env = [("GIT_INDEX_FILE", index_path)];
    let written = (|| -> Result<String> {
        execute_git_with(&["read-tree", tree], &env, None)?;
        execute_git_with(
            &["update-index", "-z", "--index-info"],
            &env,
            Some(records.as_bytes()),
        )?;
        Ok(execute_git_with(&["write-tree"], &env, None)?
            .trim()
            .to_string())
    })();
    let _ = std::fs::remove_file(&index);
    written
}

/// A linked worktree outside the repository, inside an owner-only folder
/// named after the land.
struct PrivateCheckout {
    folder: PathBuf,
    path: PathBuf,
}

impl PrivateCheckout {
    fn add(pre_land_sha: &str, transaction_ref: &str) -> Result<Self> {
        let name = checkout_name(transaction_ref)
            .context("Kite generated an invalid land transaction ref")?;
        let folder = std::env::temp_dir().join(name);
        create_private_folder(&folder)?;
        let path = folder.join("checkout");
        let path_arg = path
            .to_str()
            .context("The temporary directory path must be valid UTF-8")?;
        // Detached and empty: it attaches to the transaction ref and fills
        // its files itself, and no checkout hook needs to run for that.
        let added = execute_git(&[
            "-c",
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            path_arg,
            pre_land_sha,
        ]);
        if let Err(error) = added {
            remove_checkout(&path, &folder);
            return Err(error.context("Could not create a private checkout to land the saves in"));
        }
        Ok(Self { folder, path })
    }

    /// Runs `work` with Git commands aimed at this checkout.
    fn run<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let original = std::env::current_dir().context("Failed to resolve current directory")?;
        std::env::set_current_dir(&self.path)
            .with_context(|| format!("Could not enter {}", self.path.display()))?;
        let result = work();
        std::env::set_current_dir(&original)
            .with_context(|| format!("Could not return to {}", original.display()))?;
        result
    }

    fn remove(self) {
        remove_checkout(&self.path, &self.folder);
    }
}

/// The checkout holds the repository's files, including saves that later
/// deleted a secret, and the system temp directory can be shared. So the
/// folder is owner-only before anything is written into it, whatever the
/// umask. Creating rather than reusing it also refuses a folder or link
/// someone else put there first.
fn create_private_folder(folder: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder
            .create(folder)
            .with_context(|| format!("Could not create {}", folder.display()))?;
        // A umask can remove the owner's own bits too; set them exactly.
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Could not protect {}", folder.display()))?;
    }
    #[cfg(not(unix))]
    builder
        .create(folder)
        .with_context(|| format!("Could not create {}", folder.display()))?;
    Ok(())
}

/// Best effort: a leftover checkout holds nothing the saves do not.
fn remove_checkout(path: &Path, folder: &Path) {
    let removed = path.to_str().is_some_and(|path| {
        execute_git(&["worktree", "remove", "--force", "--force", path]).is_ok()
    });
    let _ = std::fs::remove_dir_all(folder);
    if !removed {
        let _ = execute_git(&["worktree", "prune"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkouts_are_named_after_their_transaction() {
        assert_eq!(
            checkout_name("refs/heads/kite-landing-20261020-1-2").as_deref(),
            Some("kite-land-20261020-1-2")
        );
        assert_eq!(checkout_name("refs/heads/main"), None);
    }
}
