//! Keep temporary work recoverable even if Kite stops before rewriting history.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ui::{pluralize, say, visible};
use anyhow::{Context, Result};
use colored::*;
use serde::{Deserialize, Serialize};

use super::state::unique_kite_ref;
use crate::git::{
    check_ref, current_worktree_key, execute_git, execute_git_bytes, execute_git_from,
    execute_git_heeding, execute_git_with, git_error_lines, git_reported, head_position, repo_root,
    sparse_checkout_may_apply,
};

#[derive(Serialize, Deserialize)]
struct PendingWork {
    message: String,
    target: String,
    tree: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    landed_head: Option<String>,
}

impl PendingWork {
    fn write(&self, path: &Path) -> Result<()> {
        let temporary = path.with_extension("tmp");
        fs::write(&temporary, serde_json::to_vec(self)?)?;
        fs::rename(temporary, path)?;
        Ok(())
    }
}

fn marker_path() -> Result<PathBuf> {
    Ok(PathBuf::from(current_worktree_key()?).join("kite-pending-work.json"))
}

pub(super) fn is_pending() -> Result<bool> {
    Ok(marker_path()?.try_exists()?)
}

pub(super) fn save() -> Result<bool> {
    if execute_git(&["status", "--porcelain", "--ignore-submodules=none"])?
        .trim()
        .is_empty()
    {
        return Ok(false);
    }
    let path = marker_path()?;
    if path.try_exists()? {
        anyhow::bail!("An earlier land has pending work. Run `kt undo` to restore it first.");
    }
    let pending = PendingWork {
        message: unique_kite_ref("kt land temporary work "),
        target: head_position()?.land_key(),
        tree: execute_git(&["rev-parse", "HEAD^{tree}"])?
            .trim()
            .to_string(),
        landed_head: None,
    };
    // Record intent before stashing. Its unique message identifies the exact
    // stash even if Kite stops before Git returns or another worktree stashes.
    pending.write(&path)?;
    // Stashing untracked work empties a new directory, and the command may
    // have been run from inside it. Git keeps the directory it is started in
    // (since 2.35), so the stash runs from there and the user's shell is not
    // left in a deleted one. Older Gits remove it, and every later Git call
    // resolves the checkout from the current directory, so Kite leaves first.
    let run_from = std::env::current_dir().context("Failed to resolve current directory")?;
    std::env::set_current_dir(repo_root()?).context("Could not enter the repository root")?;
    let result = execute_git_from(
        &run_from,
        &[
            "stash",
            "push",
            "--include-untracked",
            "-m",
            &pending.message,
        ],
    );
    let stash = find_stash(&pending)?;
    if stash.is_none() {
        fs::remove_file(path)?;
    }
    result?;
    if stash.is_none() {
        anyhow::bail!(
            "Git could not stash the remaining changes. Save or stash changes inside submodules before landing."
        );
    }
    Ok(true)
}

fn find_stash(pending: &PendingWork) -> Result<Option<String>> {
    let suffix = format!(": {}", pending.message);
    let stashes = execute_git(&["stash", "list", "--format=%H%x00%gs"])?;
    Ok(stashes.lines().find_map(|line| {
        let (oid, subject) = line.split_once('\0')?;
        subject.ends_with(&suffix).then(|| oid.to_string())
    }))
}

pub(super) fn restore() -> Result<bool> {
    let path = marker_path()?;
    if !path.try_exists()? {
        return Ok(false);
    }
    let pending: PendingWork = serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("Could not read pending work at {}", path.display()))?;
    let Some(stash) = find_stash(&pending)? else {
        // Stashing never completed, or the user already restored its entry.
        fs::remove_file(path)?;
        say!(
            "{} The interrupted land left no stashed work to restore; cleared its marker",
            "·".yellow()
        );
        return Ok(true);
    };
    let original_tree = execute_git(&["rev-parse", "HEAD^{tree}"])?.trim() == pending.tree;
    let landed_head =
        pending.landed_head.as_deref() == Some(execute_git(&["rev-parse", "HEAD"])?.trim());
    if head_position()?.land_key() != pending.target || (!original_tree && !landed_head) {
        anyhow::bail!(
            "Your temporary work remains in stash {stash}. Return to the checkout where landing started, then run `kt undo` to restore it, or apply the stash yourself and then remove {}.",
            path.display()
        );
    }
    // Conflicts already in the index stop Git before it applies anything.
    // Refusing them here means any found after a failed apply are its own.
    if has_conflicts()? {
        anyhow::bail!(
            "Your changes remain in stash {stash}. Resolve the conflicts in this worktree first, then run `kt undo` to restore them."
        );
    }
    // `git stash apply --index` resets the index on its way, which would
    // drop a selection staged since the work was set aside.
    let staged = fields(&[
        "diff",
        "--cached",
        "--name-only",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        "HEAD",
        "--",
    ])?;
    if let Some(first) = staged.first() {
        anyhow::bail!(
            "Your changes remain in stash {stash}. {first:?}{} is staged here, and restoring would unstage it. Unstage it with `git reset`, which keeps the files as they are, then run `kt undo` to restore your work.",
            and_others(staged.len())
        );
    }
    let taken = taken_paths(&stash)?;
    if let Some(first) = taken.first() {
        anyhow::bail!(
            "Your changes remain in stash {stash}. It holds an untracked file that Git will not write over {first:?}{}, which is there now. Move that away, then run `kt undo` to restore your work, or apply the stash yourself and then remove {}.",
            and_others(taken.len()),
            path.display()
        );
    }
    let applied = apply(&stash)?;
    let index_restored = matches!(applied, Applied::Exactly(_));
    // Git's word for a complete restore is checked against the files.
    let applied = match applied {
        Applied::Exactly(_) | Applied::Unstaged(_) => {
            left_out_of_sparse_checkout(&stash)?.map_or(applied, Applied::Partly)
        }
        partial => partial,
    };
    let outcome = match applied {
        Applied::Refused(failure) => {
            return Err(failure.context(format!(
                "Your changes remain in stash {stash} because Git could not apply them. Clear what its message names and run `kt undo`, or apply the stash yourself and then remove {}",
                path.display()
            )));
        }
        // Still a failure: some of the work is in the stash alone.
        Applied::Partly(failure) => Err(failure.context(format!(
            "Git restored only part of your uncommitted work. Take what is missing from the original, kept in stash {stash}, whose untracked files are in `{stash}^3`"
        ))),
        Applied::Exactly(left) => Ok(format!(
            "{} Restored your uncommitted work and staging.{} Backup retained in `git stash`: {stash}",
            "✓".green(),
            left_in_place(&left)
        )),
        Applied::Unstaged(left) => Ok(format!(
            "{} Restored your uncommitted work, but not what you had staged: that no longer applies to the landed files.{} Stage it again, or take it from the original, kept in `git stash`: {stash}",
            "!".yellow(),
            left_in_place(&left)
        )),
        Applied::WithConflicts => Ok(format!(
            "{} Restored your uncommitted work with conflicts. Resolve the files Git marks as conflicted. Git staged every other change it restored, so check what is staged before committing. The original, staging included, is kept in `git stash`: {stash}",
            "!".yellow()
        )),
    };
    // Unless Git restored the index as it was, it tracks every file it
    // brought back, including one the user had stopped tracking. Done before
    // the marker goes, so that a marker that cannot be removed does not also
    // leave such a file tracked.
    let untracked = if index_restored {
        Ok(())
    } else {
        untrack_kept_files(&stash).context(
            "Could not stop tracking again the files you had untracked with `git rm --cached`. Untrack them before saving, or the next save commits them",
        )
    };
    // The tracked changes are back in the files, so applying again could
    // only fail and nothing is left for `kt undo` to restore. Stash positions
    // are shared with linked worktrees and can change at any moment. Keep
    // this backup rather than risk dropping somebody else's entry.
    let removed = fs::remove_file(&path).with_context(|| {
        format!(
            "Kite could not remove {} after restoring from stash {stash}. Remove it yourself, or every command will keep asking for `kt undo`",
            path.display()
        )
    });
    let partial = match outcome {
        Ok(report) => {
            say!("{report}");
            None
        }
        Err(partial) => Some(partial),
    };
    // Everything that went wrong is reported, not only the first of it.
    let mut failures = [partial, untracked.err(), removed.err()]
        .into_iter()
        .flatten();
    match failures.next() {
        None => Ok(true),
        Some(first) => {
            Err(failures.fold(first, |failure, also| failure.context(format!("{also:#}"))))
        }
    }
}

/// A sentence naming the untracked files Git would not write because they
/// were already there. Kite counted the restore as whole after checking that
/// each is the stashed file, and says so rather than pass over Git's refusal.
fn left_in_place(left: &[String]) -> String {
    match left {
        [] => String::new(),
        [first, others @ ..] => format!(
            " Git left `{}`{} as it found it: already in place, and the same as the stashed copy.",
            visible(first),
            match others.len() {
                0 => String::new(),
                more => format!(" and {}", pluralize(more, "other file")),
            }
        ),
    }
}

/// Without `--index`, and after a conflict, Git tracks every file it
/// restores, including one the user had stopped tracking but kept
/// (`git rm --cached`), often a local secret. The stash's staging records
/// those deletions, so they are applied again and the files stay on disk,
/// out of the next save. One left conflicted stays tracked, so the conflict
/// is not hidden.
fn untrack_kept_files(stash: &str) -> Result<()> {
    let root = repo_root()?;
    let unmerged: HashSet<String> = fields(&["ls-files", "-u", "-z"])?
        .iter()
        .filter_map(|entry| Some(entry.split_once('\t')?.1.to_string()))
        .collect();
    let deleted = execute_git_bytes(&[
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--diff-filter=D",
        &format!("{stash}^1"),
        &format!("{stash}^2"),
        "--",
    ])?;
    // Decoded lossily, a name that is not UTF-8 can come out as another
    // file's, and that file would be untracked in its place.
    let deleted = std::str::from_utf8(&deleted)
        .context("A file the stash stops tracking has a name that is not valid UTF-8")?;
    let kept: String = deleted
        .split('\0')
        .filter(|path| {
            !path.is_empty()
                && !unmerged.contains(*path)
                && root.join(path).symlink_metadata().is_ok()
        })
        .map(|path| format!("{path}\0"))
        .collect();
    if !kept.is_empty() {
        execute_git_with(
            &["update-index", "--force-remove", "-z", "--stdin"],
            &[],
            Some(kept.as_bytes()),
        )?;
    }
    Ok(())
}

fn and_others(count: usize) -> String {
    match count - 1 {
        0 => String::new(),
        more => format!(" and {}", pluralize(more, "other path")),
    }
}

/// How much of the stash Git brought back.
enum Applied {
    /// Files and staging, as they were. Names the untracked files Git left
    /// alone because they were already in place.
    Exactly(Vec<String>),
    /// Every change, but none of it staged. Names the same files.
    Unstaged(Vec<String>),
    /// Merged into the files, with conflict markers where it did not fit.
    WithConflicts,
    /// Some of it: Git stopped, or left work out, for the reason given.
    Partly(anyhow::Error),
    /// None of the tracked changes, so the same restore can be tried again
    /// later. Git may still have put the stash's untracked files back.
    Refused(anyhow::Error),
}

fn apply(stash: &str) -> Result<Applied> {
    let before = worktree_status()?;
    let Err(failure) = stash_apply(&["stash", "apply", "--index", stash]) else {
        return Ok(Applied::Exactly(Vec::new()));
    };
    // `--index` is all or nothing, and refuses when what was staged no longer
    // fits the index: a commit hook rewrote the same lines. Without it Git
    // merges every change into the files instead. Any other failure that
    // changed nothing, such as a locked index, may pass on a later attempt
    // and must not cost the staging.
    let staged_part_refused = format!("{failure:#}").contains("Try without --index");
    match after_failed_apply(stash, &before, failure, Applied::Exactly)? {
        Applied::Refused(_) if staged_part_refused => {}
        applied => return Ok(applied),
    }
    let Err(failure) = stash_apply(&["stash", "apply", stash]) else {
        return Ok(Applied::Unstaged(Vec::new()));
    };
    after_failed_apply(stash, &before, failure, Applied::Unstaged)
}

/// The failure when work the stash holds is not back on disk although Git
/// reported none. A sparse checkout leaves out a file outside its
/// directories: Git puts what was staged of it in the index, drops what was
/// not, and says nothing. Looked for in the files, like every other partial
/// restore, and only where Git has directories to leave out.
fn left_out_of_sparse_checkout(stash: &str) -> Result<Option<anyhow::Error>> {
    if !sparse_checkout_may_apply() {
        return Ok(None);
    }
    let root = repo_root()?;
    // Every file whose stashed content was not all staged, bar those the
    // work had deleted.
    let unstaged = execute_git_bytes(&[
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        "--diff-filter=d",
        &format!("{stash}^2"),
        stash,
        "--",
    ])?;
    let missing: Vec<&str> = unstaged
        .split(|&byte| byte == 0)
        // A name that is not UTF-8 cannot be looked up reliably, and is not
        // reported missing on a guess.
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter(|path| !path.is_empty() && root.join(path).symlink_metadata().is_err())
        .collect();
    Ok(missing.first().map(|first| {
        anyhow::anyhow!(
            "This sparse checkout leaves out {first:?}{}, and Git did not put back the changes there that were not staged. Check it out with `git sparse-checkout add` before taking them from the stash",
            and_others(missing.len())
        )
    }))
}

/// Whether a line of Git's stderr reports something that failed. Its
/// warning for a file it could not delete counts: that is a pending deletion
/// that did not happen. Matched anywhere in the line, because a hook's
/// unterminated output can sit in front of Git's own.
fn complains(line: &str) -> bool {
    ["error: ", "fatal: ", "warning: unable to unlink"]
        .iter()
        .any(|complaint| line.contains(complaint))
}

/// One `git stash apply`, a success only when Git exited zero and reported
/// nothing failing. It can exit zero from a restore that could not delete a
/// file, or could not write one outside a sparse checkout.
fn stash_apply(args: &[&str]) -> Result<()> {
    // In English whatever the locale: what Git reports is read.
    let reported = execute_git_heeding(args, &[("LC_ALL", "C")])?;
    if reported.lines().any(complains) {
        return Err(git_reported(&reported));
    }
    Ok(())
}

/// What a failed `git stash apply` left behind, found by looking at the
/// result rather than by predicting what Git would refuse. `whole` is what
/// the attempt amounts to if it turns out to have restored everything.
fn after_failed_apply(
    stash: &str,
    before: &str,
    failure: anyhow::Error,
    whole: fn(Vec<String>) -> Applied,
) -> Result<Applied> {
    // What Git reported failing, apart from conflicts, which are not errors
    // to it. It carries on past a file it cannot write, so the only failure
    // that can leave all of the work back is its refusal to write untracked
    // files, and only when those turn out to be in place already.
    const UNTRACKED_REFUSED: &str = "error: could not restore untracked files from stash";
    let complaints: Vec<String> = git_error_lines(&failure)
        .into_iter()
        .filter(|line| complains(line))
        .collect();
    let only_untracked_refused = complaints.iter().all(|line| line == UNTRACKED_REFUSED);

    // Git merges the stash into the files before it reports a conflict, and
    // goes on to its untracked files.
    if has_conflicts()? {
        return Ok(
            if only_untracked_refused && untracked_files_are_back(stash)? {
                Applied::WithConflicts
            } else {
                Applied::Partly(failure)
            },
        );
    }
    let after = worktree_status()?;
    let tracked = |status: &str| -> Vec<String> {
        status
            .lines()
            .filter(|line| !line.starts_with("??"))
            .map(str::to_string)
            .collect()
    };
    // Git's one complaint is that it would not write the untracked files.
    let untracked_refused = !complaints.is_empty() && only_untracked_refused;
    if tracked(&after) == tracked(before) {
        // No tracked change went in. That is still the whole restore for a
        // stash that holds untracked files alone, once each is in place: a
        // hook wrote it, or an earlier restore was cut short after Git had.
        // Refused, the same restore would be asked for again without end.
        let nothing_is_missing = untracked_refused
            && holds_untracked_files_alone(stash)?
            && untracked_files_are_back(stash)?;
        if !nothing_is_missing {
            return Ok(Applied::Refused(if after == before {
                failure
            } else {
                // Git refused the tracked changes, because one of those
                // files has changed here or something sits where a new file
                // goes, and put the stash's untracked files back all the
                // same. They stay where they are: nothing here deletes a
                // file, and as exact copies they are no obstacle to trying
                // again.
                failure.context("Git put your untracked files back and refused the rest")
            }));
        }
    } else if !(untracked_refused && untracked_files_are_back(stash)?) {
        // Tracked changes went in. They all did, and nothing is missing,
        // only when the untracked files are what Git refused and they are in
        // place: one an earlier attempt put back, or the kept copy of a file
        // the user stopped tracking (`git rm --cached`), which is in the
        // stash twice and whose tracked half has just brought it back.
        return Ok(Applied::Partly(failure));
    }
    // Git names each file it would not write over.
    let left = git_error_lines(&failure)
        .iter()
        .filter_map(|line| line.strip_suffix(" already exists, no checkout"))
        .map(str::to_string)
        .collect();
    Ok(whole(left))
}

/// Whether the stash holds no change to a tracked file, staged or not: its
/// files and its index are the commit it was made on.
fn holds_untracked_files_alone(stash: &str) -> Result<bool> {
    let trees = execute_git(&[
        "rev-parse",
        &format!("{stash}^{{tree}}"),
        &format!("{stash}^1^{{tree}}"),
        &format!("{stash}^2^{{tree}}"),
    ])?;
    let mut trees = trees.lines();
    let base = trees.next();
    Ok(base.is_some() && trees.all(|tree| Some(tree) == base))
}

/// Every changed and untracked path. Untracked files are listed one by one,
/// so a file restored into a directory that was already untracked shows up.
fn worktree_status() -> Result<String> {
    execute_git(&[
        "status",
        "--porcelain",
        "--ignore-submodules=none",
        "--untracked-files=all",
    ])
}

/// Git's NUL-separated output, one entry per field.
fn fields(args: &[&str]) -> Result<Vec<String>> {
    Ok(execute_git(args)?
        .split('\0')
        .filter(|field| !field.is_empty())
        .map(str::to_string)
        .collect())
}

/// Whether every untracked file of the stash is on disk with the content
/// the stash holds.
fn untracked_files_are_back(stash: &str) -> Result<bool> {
    Ok(untracked_copies(stash)?
        .iter()
        .all(|(_, exact_copy)| *exact_copy))
}

/// Each untracked file of the stash, and whether what is on disk at its path
/// is an exact copy of it. A stash records its untracked files in a third
/// parent, and only if it has any.
fn untracked_copies(stash: &str) -> Result<Vec<(String, bool)>> {
    let untracked = format!("{stash}^3");
    if check_ref(&untracked).is_none() {
        return Ok(Vec::new());
    }
    let root = repo_root()?;
    let listing = execute_git_bytes(&["ls-tree", "-r", "-z", &untracked])?;
    let mut copies = Vec::new();
    // Regular files are hashed in one Git call: (place in `copies`, id).
    let mut batch = Vec::new();
    // Asked only if a file is there to compare.
    let mut trusts_modes = None;
    // `<mode> <type> <id>`, a tab, then the path.
    for entry in listing.split(|&byte| byte == 0) {
        let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let mut meta = meta.split(' ');
        let (Some(mode), Some(id)) = (meta.next(), meta.nth(1)) else {
            anyhow::bail!("Unexpected `git ls-tree` output for the stash's untracked files");
        };
        let Ok(path) = std::str::from_utf8(&entry[tab + 1..]) else {
            // Decoded lossily the name reads as another, valid one, and a
            // file by that name must not pass for this one.
            let shown = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
            copies.push((shown, false));
            continue;
        };
        let on_disk = root.join(path);
        let exact_copy = if mode == "120000" {
            // `hash-object` would hash what the link points to; a link's
            // content is its target, compared as bytes because a target
            // need not be UTF-8 either.
            match fs::read_link(&on_disk) {
                Ok(target) => {
                    target.as_os_str().as_encoded_bytes()
                        == execute_git_bytes(&["cat-file", "blob", id])?
                }
                Err(_) => false,
            }
        } else if !on_disk.symlink_metadata().is_ok_and(|entry| {
            entry.is_file()
                && (!*trusts_modes.get_or_insert_with(filesystem_keeps_modes)
                    || is_executable(&entry) == (mode == "100755"))
        }) {
            false
        } else if path.contains(['\n', '\r']) || path.starts_with('"') {
            // The batch takes one name per line, drops a carriage return
            // before the line end and unquotes a quoted name, so these are
            // hashed on their own.
            execute_git(&["hash-object", "--", path]).is_ok_and(|hashed| hashed.trim() == id)
        } else {
            batch.push((copies.len(), id.to_string()));
            false
        };
        copies.push((path.to_string(), exact_copy));
    }
    if batch.is_empty() {
        return Ok(copies);
    }
    let paths: String = batch
        .iter()
        .map(|(place, _)| format!("{}\n", copies[*place].0))
        .collect();
    // A file that vanished since it was seen fails the whole call, and then
    // none of the batch counts as a copy.
    if let Ok(hashed) = execute_git_with(
        &["hash-object", "--stdin-paths"],
        &[],
        Some(paths.as_bytes()),
    ) {
        for ((place, id), on_disk) in batch.iter().zip(hashed.lines()) {
            copies[*place].1 = on_disk == id;
        }
    }
    Ok(copies)
}

/// Whether the executable bit of a file here means anything. Where it does
/// not (`core.fileMode=false`), Git ignores it and so must the comparison.
fn filesystem_keeps_modes() -> bool {
    execute_git(&["config", "--bool", "core.fileMode"]).map_or(true, |kept| kept.trim() != "false")
}

#[cfg(unix)]
fn is_executable(entry: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    entry.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_entry: &fs::Metadata) -> bool {
    false
}

/// What is on disk where the stash's untracked files go: something at a
/// file's own path, or something other than a directory where one of its
/// directories belongs. Git writes its other untracked files and then fails,
/// with the tracked changes already back, so these are refused before
/// anything is applied. A file that is already an exact copy is no obstacle:
/// Git leaves it alone, and it is what an attempt that got no further put
/// there.
///
/// This also names the tracked copy `git stash push` itself puts back of a
/// file the user stopped tracking but kept (`git rm --cached`). Git will not
/// write over that either, and moving it away works there too.
fn taken_paths(stash: &str) -> Result<Vec<String>> {
    let root = repo_root()?;
    let mut taken = Vec::new();
    for (path, exact_copy) in untracked_copies(stash)? {
        if exact_copy {
            continue;
        }
        let target = root.join(&path);
        let obstacle = target
            .ancestors()
            .take_while(|ancestor| *ancestor != root)
            .find(|ancestor| {
                ancestor
                    .symlink_metadata()
                    .is_ok_and(|entry| *ancestor == target || !entry.is_dir())
            });
        if let Some(obstacle) = obstacle.and_then(|obstacle| obstacle.strip_prefix(&root).ok()) {
            let obstacle = obstacle.to_string_lossy().into_owned();
            if !taken.contains(&obstacle) {
                taken.push(obstacle);
            }
        }
    }
    Ok(taken)
}

/// Whether the index holds unmerged entries. Reads the index alone, so it
/// costs nothing like a status of the whole worktree.
fn has_conflicts() -> Result<bool> {
    Ok(!execute_git(&["ls-files", "--unmerged"])?.is_empty())
}

// Record the validated result before moving the original checkout. Formatting
// may change its tree, and recovery must still work after a crash or another
// worktree's land replacing the repository-wide completion record.
pub(super) fn record_landed_head(head: &str) -> Result<()> {
    let path = marker_path()?;
    if path.try_exists()? {
        let mut pending: PendingWork = serde_json::from_slice(&fs::read(&path)?)?;
        pending.landed_head = Some(head.to_string());
        pending.write(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{acquire_cwd_lock, git, init_repo, with_repo_cwd, write_file};
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn git_with_input(root: &std::path::Path, args: &[&str], input: &[u8]) -> String {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// What passes for an untracked file of the stash must be that file: a
    /// name or a symlink target that is not UTF-8 reads, decoded lossily, as
    /// another valid one; a name ending in a carriage return loses it where
    /// Git reads names line by line; and the same bytes without the
    /// executable bit are not the file that was stashed. Any of these would
    /// let a restore count as whole with the real one missing.
    #[cfg(unix)]
    #[test]
    fn a_lookalike_does_not_vouch_for_an_untracked_file() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let root = &repo.path;
        write_file(root, "bad\u{fffd}", "notes\n");
        std::os::unix::fs::symlink("dest\u{fffd}", root.join("link")).unwrap();
        write_file(root, "note", "notes\n");
        write_file(root, "note\r", "something else\n");
        write_file(root, "run.sh", "notes\n");
        std::fs::set_permissions(root.join("run.sh"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let notes = git(root, &["hash-object", "-w", "note"]);
        let notes = notes.trim();
        let target = git_with_input(root, &["hash-object", "-w", "--stdin"], b"dest\xff");
        // A tree holding `bad<0xff>`, a name not every filesystem allows,
        // a link to `dest<0xff>`, `note<CR>`, and an executable `run.sh`.
        let mut entries = format!("100644 blob {notes}\tbad").into_bytes();
        entries.extend([0xff, 0]);
        entries.extend(
            format!(
                "120000 blob {target}\tlink\0100644 blob {notes}\tnote\r\0100755 blob {notes}\trun.sh\0"
            )
            .into_bytes(),
        );
        let tree = git_with_input(root, &["mktree", "-z"], &entries);
        // Shaped like a stash: the commit it was made on, its staging, and
        // its untracked files as a third parent.
        let commit = |args: &[&str]| {
            git(root, &[&["commit-tree", "-m", "stash"], args].concat())
                .trim()
                .to_string()
        };
        let staging = commit(&["HEAD^{tree}", "-p", "HEAD"]);
        let untracked = commit(&[&tree]);
        let stash = commit(&[
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-p",
            &staging,
            "-p",
            &untracked,
        ]);

        let copies = with_repo_cwd(root, || untracked_copies(&stash)).unwrap();

        let vouched: Vec<&str> = copies
            .iter()
            .filter(|(_, exact_copy)| *exact_copy)
            .map(|(path, _)| path.as_str())
            .collect();
        assert_eq!(copies.len(), 4, "{copies:?}");
        assert!(vouched.is_empty(), "{vouched:?}");

        // The real thing still counts.
        std::fs::set_permissions(root.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let copies = with_repo_cwd(root, || untracked_copies(&stash)).unwrap();
        assert!(copies.contains(&("run.sh".to_string(), true)), "{copies:?}");
    }
}
