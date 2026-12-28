//! Preserve and restore uncommitted work during `--allow-dirty` lands.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use colored::Colorize;
use serde::{Deserialize, Serialize};

use super::recovery::unique_kite_ref;
use crate::{
    git,
    ui::{and_more, say, visible},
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
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(self)?)?;
        Ok(fs::rename(tmp, path)?)
    }
}
fn marker_path() -> Result<PathBuf> {
    Ok(PathBuf::from(git::current_worktree_key()?).join("kite-pending-work.json"))
}
pub(super) fn is_pending() -> Result<bool> {
    Ok(marker_path()?.try_exists()?)
}
pub(super) fn save() -> Result<bool> {
    let raw = git::bytes("status --porcelain -z --ignore-submodules=none", &[])?;
    if git::status_entries(&raw).0.is_empty() {
        return Ok(false);
    }
    let path = marker_path()?;
    let pending_err = "An earlier land has pending work. Run `kt undo` to restore it first.";
    ensure!(!path.try_exists()?, "{pending_err}");
    let pending = PendingWork {
        message: unique_kite_ref("kt land temporary work "),
        target: git::head_position()?.land_key(),
        tree: git::trim("rev-parse HEAD^{tree}", &[])?,
        landed_head: None,
    };
    pending.write(&path)?;
    // Run stash from the user's directory (so Git preserves it) after leaving it.
    let run_from = std::env::current_dir().context("Failed to resolve current directory")?;
    std::env::set_current_dir(git::repo_root()?).context("Could not enter the repository root")?;
    let cmd = "stash push --include-untracked -m";
    let res =
        git::exec(Some(&run_from), cmd, &[&pending.message], &[], None, false).and_then(|o| {
            let err = String::from_utf8_lossy(&o.stderr);
            ensure!(o.status.success(), "Git error: {}", err.trim());
            Ok(())
        });
    let stash = find_stash(&pending)?;
    if stash.is_none() {
        fs::remove_file(path)?;
    }
    res?;
    let no_stash = "Git could not stash the remaining changes. Save or stash changes inside submodules before landing.";
    ensure!(stash.is_some(), "{no_stash}");
    Ok(true)
}
fn find_stash(p: &PendingWork) -> Result<Option<String>> {
    let suffix = format!(": {}", p.message);
    let raw = git::run("stash list --format=%H%x00%gs", &[])?;
    let hit = |l: &str| {
        l.split_once('\0')
            .filter(|(_, s)| s.ends_with(&suffix))
            .map(|(o, _)| o.into())
    };
    Ok(raw.lines().find_map(hit))
}
pub(super) fn restore() -> Result<bool> {
    let path = marker_path()?;
    if !path.try_exists()? {
        return Ok(false);
    }
    let pending: PendingWork = serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("Could not read pending work at {}", path.display()))?;
    let Some(stash) = find_stash(&pending)? else {
        fs::remove_file(path)?;
        say!(note "The interrupted land left no stashed work to restore; cleared its marker");
        return Ok(true);
    };
    let pdisp = path.display();
    let same_tree = git::trim("rev-parse HEAD^{tree}", &[])? == pending.tree;
    let cur_head = git::trim("rev-parse HEAD", &[])?;
    let same_head = pending.landed_head.as_deref() == Some(cur_head.as_str());
    let right_spot = git::head_position()?.land_key() == pending.target && (same_tree || same_head);
    let wrong_spot = format!(
        "Your temporary work remains in stash {stash}. Return to the checkout where landing started, then run `kt undo` to restore it, or apply the stash yourself and then remove {pdisp}."
    );
    ensure!(right_spot, "{wrong_spot}");
    let conf = format!(
        "Your changes remain in stash {stash}. Resolve the conflicts in this worktree first, then run `kt undo` to restore them."
    );
    ensure!(!has_conflicts()?, "{conf}");
    let staged_cmd = "diff --cached --name-only -z --no-renames --ignore-submodules=none HEAD --";
    let staged = git::nul(staged_cmd, &[])?;
    if let Some(first) = staged.first() {
        let more = and_more(staged.len() - 1, "other path");
        bail!(
            "Your changes remain in stash {stash}. {first:?}{more} is staged here, and restoring would unstage it. Unstage it with `git reset`, which keeps the files as they are, then run `kt undo` to restore your work."
        );
    }
    let taken = taken_paths(&stash)?;
    if let Some(first) = taken.first() {
        let more = and_more(taken.len() - 1, "other path");
        bail!(
            "Your changes remain in stash {stash}. It holds an untracked file that Git will not write over {first:?}{more}, which is there now. Move that away, then run `kt undo` to restore your work, or apply the stash yourself and then remove {pdisp}."
        );
    }
    let mut applied = apply(&stash)?;
    let idx_ok = matches!(applied, Applied::Exactly(_));
    if matches!(applied, Applied::Exactly(_) | Applied::Unstaged(_))
        && let Some(err) = left_out_of_sparse_checkout(&stash)?
    {
        applied = Applied::Partly(err);
    }
    let left_note = |left: &[String]| match left {
        [] => String::new(),
        [first, others @ ..] => {
            let (f, m) = (visible(first), and_more(others.len(), "other file"));
            format!(
                " Git left `{f}`{m} as it found it: already in place, and the same as the stashed copy."
            )
        }
    };
    let outcome = match applied {
        Applied::Refused(err) => {
            return Err(err.context(format!("Your changes remain in stash {stash} because Git could not apply them. Clear what its message names and run `kt undo`, or apply the stash yourself and then remove {pdisp}")));
        }
        Applied::Partly(err) => Err(err.context(format!("Git restored only part of your uncommitted work. Take what is missing from the original, kept in stash {stash}, whose untracked files are in `{stash}^3`"))),
        Applied::Exactly(l) => Ok(format!("{} Restored your uncommitted work and staging.{} Backup retained in `git stash`: {stash}", "✓".green(), left_note(&l))),
        Applied::Unstaged(l) => Ok(format!("{} Restored your uncommitted work, but not what you had staged: that no longer applies to the landed files.{} Stage it again, or take it from the original, kept in `git stash`: {stash}", "!".yellow(), left_note(&l))),
        Applied::WithConflicts => Ok(format!("{} Restored your uncommitted work with conflicts. Resolve the files Git marks as conflicted. Git staged every other change it restored, so check what is staged before committing. The original, staging included, is kept in `git stash`: {stash}", "!".yellow())),
    };
    let untracked = (!idx_ok)
        .then(|| {
            let m = "Could not stop tracking again the files you had untracked with `git rm --cached`. Untrack them before saving, or the next save commits them";
            untrack_kept_files(&stash).context(m)
        })
        .and_then(Result::err);
    let rm_msg = format!(
        "Kite could not remove {pdisp} after restoring from stash {stash}. Remove it yourself, or every command will keep asking for `kt undo`"
    );
    let removed = fs::remove_file(&path).context(rm_msg).err();
    let mut failures = [outcome.map(|r| say!("{r}")).err(), untracked, removed]
        .into_iter()
        .flatten();
    match failures.next() {
        None => Ok(true),
        Some(first) => Err(failures.fold(first, |acc, next| acc.context(format!("{next:#}")))),
    }
}
fn untrack_kept_files(stash: &str) -> Result<()> {
    let root = git::repo_root()?;
    let unmerged: HashSet<String> = git::nul("ls-files -u -z", &[])?
        .iter()
        .filter_map(|e| Some(e.split_once('\t')?.1.into()))
        .collect();
    let (p1, p2) = (format!("{stash}^1"), format!("{stash}^2"));
    let cmd = "diff --name-only -z --no-renames --diff-filter=D";
    let del = git::bytes(cmd, &[&p1, &p2, "--"])?;
    let bad = "A file the stash stops tracking has a name that is not valid UTF-8";
    let del = std::str::from_utf8(&del).context(bad)?;
    let kept: String = del
        .split('\0')
        .filter(|p| {
            !p.is_empty() && !unmerged.contains(*p) && root.join(p).symlink_metadata().is_ok()
        })
        .map(|p| format!("{p}\0"))
        .collect();
    if !kept.is_empty() {
        git::stdin("update-index --force-remove -z --stdin", kept.as_bytes())?;
    }
    Ok(())
}
enum Applied {
    Exactly(Vec<String>),
    Unstaged(Vec<String>),
    WithConflicts,
    Partly(anyhow::Error),
    Refused(anyhow::Error),
}
fn apply(stash: &str) -> Result<Applied> {
    let before = worktree_status()?;
    let Err(err) = stash_apply("stash apply --index", stash) else {
        return Ok(Applied::Exactly(Vec::new()));
    };
    let retry = format!("{err:#}").contains("Try without --index");
    match after_failed_apply(stash, &before, err, Applied::Exactly)? {
        Applied::Refused(_) if retry => {}
        applied => return Ok(applied),
    }
    match stash_apply("stash apply", stash) {
        Ok(()) => Ok(Applied::Unstaged(Vec::new())),
        Err(err) => after_failed_apply(stash, &before, err, Applied::Unstaged),
    }
}
fn left_out_of_sparse_checkout(stash: &str) -> Result<Option<anyhow::Error>> {
    if !git::sparse_checkout_may_apply() {
        return Ok(None);
    }
    let (root, p2) = (git::repo_root()?, format!("{stash}^2"));
    let cmd = "diff --name-only -z --no-renames --diff-filter=d";
    let unstaged = git::bytes(cmd, &[&p2, stash, "--"])?;
    let missing: Vec<&str> = unstaged
        .split(|&b| b == 0)
        .filter_map(|p| std::str::from_utf8(p).ok())
        .filter(|p| !p.is_empty() && root.join(p).symlink_metadata().is_err())
        .collect();
    Ok(missing.first().map(|first| {
        let more = and_more(missing.len() - 1, "other path");
        anyhow!("This sparse checkout leaves out {first:?}{more}, and Git did not put back the changes there that were not staged. Check it out with `git sparse-checkout add` before taking them from the stash")
    }))
}
fn complains(line: &str) -> bool {
    ["error: ", "fatal: ", "warning: unable to unlink"]
        .iter()
        .any(|c| line.contains(c))
}
fn stash_apply(cmd: &str, stash: &str) -> Result<()> {
    let out = git::exec(None, cmd, &[stash], &[("LC_ALL", "C")], None, false)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || stderr.lines().any(complains) {
        let s = stderr.trim();
        ensure!(!s.is_empty(), "`git {cmd} {stash}` failed ({})", out.status);
        bail!("Git error: {s}");
    }
    Ok(())
}
fn after_failed_apply(
    stash: &str,
    before: &str,
    failure: anyhow::Error,
    whole: fn(Vec<String>) -> Applied,
) -> Result<Applied> {
    const UNTRACKED_REFUSED: &str = "error: could not restore untracked files from stash";
    let root_err = failure.root_cause().to_string();
    let raw = root_err.strip_prefix("Git error: ").unwrap_or(&root_err);
    let lines: Vec<&str> = raw.lines().collect();
    let errs: Vec<_> = lines.iter().copied().filter(|l| complains(l)).collect();
    let only_u = errs.iter().all(|&l| l == UNTRACKED_REFUSED);
    let u_back = || -> Result<bool> { Ok(untracked_copies(stash)?.iter().all(|(_, ok)| *ok)) };
    if has_conflicts()? {
        return Ok(if only_u && u_back()? {
            Applied::WithConflicts
        } else {
            Applied::Partly(failure)
        });
    }
    let after = worktree_status()?;
    let u_refused = !errs.is_empty() && only_u;
    let a = after.lines().filter(|l| !l.starts_with("??"));
    let b = before.lines().filter(|l| !l.starts_with("??"));
    if a.eq(b) {
        let u_only = || -> Result<bool> {
            let (t0, t1, t2) = (
                format!("{stash}^{{tree}}"),
                format!("{stash}^1^{{tree}}"),
                format!("{stash}^2^{{tree}}"),
            );
            let trees = git::run("rev-parse", &[&t0, &t1, &t2])?;
            let mut t = trees.lines();
            Ok(t.next().is_some_and(|base| t.all(|x| x == base)))
        };
        if !(u_refused && u_only()? && u_back()?) {
            let err = if after == before {
                failure
            } else {
                failure.context("Git put your untracked files back and refused the rest")
            };
            return Ok(Applied::Refused(err));
        }
    } else if !(u_refused && u_back()?) {
        return Ok(Applied::Partly(failure));
    }
    let left = lines
        .into_iter()
        .filter_map(|l| {
            l.strip_suffix(" already exists, no checkout")
                .map(str::to_string)
        })
        .collect();
    Ok(whole(left))
}
fn worktree_status() -> Result<String> {
    git::run(
        "status --porcelain --ignore-submodules=none --untracked-files=all",
        &[],
    )
}
fn untracked_copies(stash: &str) -> Result<Vec<(String, bool)>> {
    let untracked = format!("{stash}^3");
    if git::check_ref(&untracked).is_none() {
        return Ok(Vec::new());
    }
    let (root, listing) = (
        git::repo_root()?,
        git::bytes("ls-tree -r -z", &[&untracked])?,
    );
    let (mut copies, mut batch, mut trusts_modes) = (Vec::new(), Vec::new(), None);
    for entry in listing.split(|&b| b == 0) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let mut parts = meta.split(' ');
        let (Some(mode), Some(id)) = (parts.next(), parts.nth(1)) else {
            bail!("Unexpected `git ls-tree` output for the stash's untracked files");
        };
        let Ok(path) = std::str::from_utf8(&entry[tab + 1..]) else {
            copies.push((
                String::from_utf8_lossy(&entry[tab + 1..]).into_owned(),
                false,
            ));
            continue;
        };
        let on_disk = root.join(path);
        let exact = if mode == "120000" {
            match fs::read_link(&on_disk) {
                Ok(t) => t.as_os_str().as_encoded_bytes() == git::bytes("cat-file blob", &[id])?,
                Err(_) => false,
            }
        } else if !on_disk.symlink_metadata().is_ok_and(|m| {
            let keep = *trusts_modes.get_or_insert_with(|| {
                git::trim("config --bool core.fileMode", &[]).map_or(true, |v| v != "false")
            });
            m.is_file() && (!keep || is_executable(&m) == (mode == "100755"))
        }) {
            false
        } else if path.contains(['\n', '\r']) || path.starts_with('"') {
            git::trim("hash-object --", &[path]).is_ok_and(|h| h == id)
        } else {
            batch.push((copies.len(), id.to_string()));
            false
        };
        copies.push((path.into(), exact));
    }
    if !batch.is_empty() {
        let paths: String = batch
            .iter()
            .map(|(i, _)| format!("{}\n", copies[*i].0))
            .collect();
        if let Ok(hashed) = git::stdin("hash-object --stdin-paths", paths.as_bytes()) {
            for ((i, id), got) in batch.iter().zip(hashed.lines()) {
                copies[*i].1 = got == id;
            }
        }
    }
    Ok(copies)
}
#[cfg(unix)]
fn is_executable(e: &fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&e.permissions()) & 0o100 != 0
}
#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}
fn taken_paths(stash: &str) -> Result<Vec<String>> {
    let (root, mut taken) = (git::repo_root()?, Vec::new());
    for (path, exact) in untracked_copies(stash)? {
        if exact {
            continue;
        }
        let target = root.join(&path);
        let blocker = |a: &&Path| {
            a.symlink_metadata()
                .is_ok_and(|m| *a == target || !m.is_dir())
        };
        let obs = target
            .ancestors()
            .take_while(|a| *a != root)
            .find(blocker)
            .and_then(|a| a.strip_prefix(&root).ok());
        if let Some(obs) = obs {
            let obs = obs.to_string_lossy().into_owned();
            if !taken.contains(&obs) {
                taken.push(obs);
            }
        }
    }
    Ok(taken)
}
fn has_conflicts() -> Result<bool> {
    Ok(!git::run("ls-files --unmerged", &[])?.is_empty())
}
pub(super) fn record_landed_head(head: &str) -> Result<()> {
    let path = marker_path()?;
    if path.try_exists()? {
        let mut p: PendingWork = serde_json::from_slice(&fs::read(&path)?)?;
        p.landed_head = Some(head.into());
        p.write(&path)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support::*;

    #[test]
    fn a_lookalike_does_not_vouch_for_an_untracked_file() {
        let (_l, r) = (acquire_cwd_lock(), init_repo());
        r.write("bad\u{fffd}", "notes\n");
        r.write("note", "notes\n");
        r.write("note\r", "something else\n");
        r.write("run.sh", "notes\n");
        std::os::unix::fs::symlink("dest\u{fffd}", r.join("link")).unwrap();
        chmod(&r.join("run.sh"), 0o644);
        let (notes, target) = (r.g("hash-object -w note"), r.hash(b"dest\xff"));
        let notes = notes.trim();
        let mut entries = format!("100644 blob {notes}\tbad").into_bytes();
        entries.extend([0xff, 0]);
        entries.extend(format!("120000 blob {target}\tlink\0100644 blob {notes}\tnote\r\0100755 blob {notes}\trun.sh\0").into_bytes());
        let tree = r.in_cwd(|| git::stdin("mktree -z", &entries)).unwrap();
        let c = |a: &[&str]| {
            r.git(&[&["commit-tree", "-m", "stash"], a].concat())
                .trim()
                .into()
        };
        let (st, un): (String, String) = (c(&["HEAD^{tree}", "-p", "HEAD"]), c(&[tree.trim()]));
        let stash: String = c(&["HEAD^{tree}", "-p", "HEAD", "-p", &st, "-p", &un]);
        let copies = r.in_cwd(|| untracked_copies(&stash)).unwrap();
        assert!(
            copies.len() == 4 && copies.iter().all(|(_, ok)| !ok),
            "{copies:?}"
        );
        chmod(&r.join("run.sh"), 0o755);
        assert!(
            r.in_cwd(|| untracked_copies(&stash))
                .unwrap()
                .contains(&("run.sh".into(), true))
        );
    }
}
