//! Plan a local rewrite, build its commits, publish branches, and recover failed attempts.

mod recovery;
mod stash;
mod windows;

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use colored::Colorize;

use recovery::*;
pub(crate) use recovery::{recovery_blocks_commands, undo};
pub(crate) use windows::Granularity;
use windows::{HistoryPlan, WindowPlan, plan_history, render_history_plan};

use crate::{
    diff::ChangedFiles,
    git::{self, Head, Hooks, KiteBase},
    synth::{CommitGroup, normalize_groups, sanitize_commit_message, synthesize_groups},
    ui::{
        Spinner, and_more, confirm, overflow_note, pluralize, print_ai_unavailable, prompt_line,
        say, say_raw, still, visible,
    },
};

const MAX_PLAN_FILES_SHOWN: usize = 12;
const MAX_BODY: usize = 6;
const EMPTY_INITIAL_MESSAGE: &str = "chore: empty initial snapshot";

pub(super) type Tip = (Option<String>, String);
type LandScope = (KiteBase, usize, ChangedFiles);
pub(crate) struct LandOptions {
    pub(crate) push: bool,
    pub(crate) yes: bool,
    pub(crate) allow_dirty: bool,
    pub(crate) tag: Option<String>,
    pub(crate) hooks: Hooks,
    pub(crate) granularity: Granularity,
}

enum LandPlan {
    Whole(Vec<CommitGroup>),
    History(HistoryPlan),
}

pub(crate) async fn land(opts: LandOptions) -> Result<()> {
    let LandOptions {
        push,
        yes,
        allow_dirty,
        tag,
        hooks,
        granularity,
    } = opts;
    let Some(clean) = land_preflight(push)? else {
        return Ok(());
    };
    let (exp_target, exp_head) = (git::head_position()?, git::run("rev-parse HEAD", &[])?);
    let Some(scope) = collect_land_scope(allow_dirty || clean)? else {
        return Ok(());
    };
    let Some(mut plan) = plan_land(&scope, granularity, hooks, yes).await? else {
        return Ok(());
    };
    if let Some(tag) = tag.as_deref() {
        let apply = |g: &mut CommitGroup| g.message = append_tag_to_message(&g.message, tag);
        match &mut plan {
            LandPlan::Whole(c) => c.iter_mut().for_each(apply),
            LandPlan::History(p) => p.2.iter_mut().flat_map(|w| &mut w.2).for_each(apply),
        }
    }
    if scope.2.paths().is_empty() {
        let out = [
            "removes them",
            "replaces them with one empty initial commit",
        ][usize::from(scope.0 == KiteBase::Root)];
        say!(info "These {} cancel out. Landing {out} without changing any files.", pluralize(scope.1, "save"));
    }
    let rendered = match &plan {
        LandPlan::Whole(c) if c.is_empty() => String::new(),
        LandPlan::Whole(c) => render_land_plan(c, scope.1),
        LandPlan::History(p) => render_history_plan(p),
    };
    say_raw!("{rendered}");
    let q = ["Rewrite history?", "Rewrite history and publish?"][usize::from(push)];
    if !yes && !confirm(q)? {
        say!(err "Aborted - no history changed");
        return Ok(());
    }
    let same = git::head_position()? == exp_target && git::run("rev-parse HEAD", &[])? == exp_head;
    let moved = "HEAD changed while planning the land. No history was rewritten; run `kt land` again to review the current saves.";
    ensure!(same, "{moved}");
    let stashed = allow_dirty && stash::save()?;
    let landed = match &plan {
        LandPlan::Whole(_) if stashed && git::sparse_checkout_may_apply() => {
            ensure_checked_out(scope.2.paths())
        }
        _ => Ok(()),
    }
    .and_then(|()| match &plan {
        LandPlan::Whole(c) => execute_land(&scope.0, c, hooks),
        LandPlan::History(p) => execute_windowed_land(&scope.0, &p.2, &p.3, hooks),
    });
    if stashed && let Err(re) = stash::restore() {
        return Err(match landed {
            Ok(()) => re.context("Landed, but your uncommitted work was not restored"),
            Err(le) => {
                anyhow!("{le:#}\n\nIn addition, restoring your uncommitted work failed: {re:#}")
            }
        });
    }
    landed?;
    if push {
        say!(ok "Landed");
        publish_current_branch().context("Landed locally, but publishing failed")?;
    } else if !git::has_remote() {
        say!(ok "Landed");
    } else if matches!(git::head_position(), Ok(Head::Detached(_))) {
        say!(ok "Landed - HEAD is detached; create a branch with {} to publish", "git switch -c <name>".bold());
    } else {
        say!(ok "Landed - review, then {} or {}", "kt publish".bold(), "kt pr".bold());
    }
    Ok(())
}
async fn plan_land(
    scope: &LandScope,
    granularity: Granularity,
    hooks: Hooks,
    yes: bool,
) -> Result<Option<LandPlan>> {
    if granularity != Granularity::Coarse && !scope.2.paths().is_empty() {
        return Ok(Some(LandPlan::History(
            plan_history(&scope.0, scope.1, granularity, hooks).await?,
        )));
    }
    ensure_checked_out(scope.2.paths())?;
    let mut commits = if scope.2.paths().is_empty() {
        Vec::new()
    } else {
        let spinner = Spinner::start("Synthesizing");
        let res = synthesize_groups(&scope.2).await;
        spinner.stop();
        match res {
            Ok(groups) => normalize_groups(groups, &scope.2),
            Err(err) => {
                print_ai_unavailable(&err);
                let no_ai = "AI synthesis is unavailable. Rerun `kt land` without --yes to enter a commit message manually.";
                ensure!(!yes, "{no_ai}");
                let Some(msg) = prompt_line("One commit message (blank to abort)")? else {
                    say!(err "Aborted - no history changed");
                    return Ok(None);
                };
                let (message, files) = (sanitize_commit_message(&msg), scope.2.paths().to_vec());
                vec![CommitGroup { message, files }]
            }
        }
    };
    if commits.is_empty() && scope.0 == KiteBase::Root {
        commits.push(CommitGroup {
            message: EMPTY_INITIAL_MESSAGE.into(),
            files: Vec::new(),
        });
    }
    Ok(Some(LandPlan::Whole(commits)))
}
/// Whether the worktree is clean, or `None` when there are no commits to land.
fn land_preflight(push: bool) -> Result<Option<bool>> {
    if git::check_ref("HEAD").is_none() {
        say!(note "No commits yet - make an initial commit before landing");
        return Ok(None);
    }
    git::ensure_no_git_operation("kt land")?;
    ensure_no_land_in_progress()?;
    if push {
        git::branch_to_publish()?;
    }
    let raw = git::bytes("status --porcelain -z", &[])?;
    let (status, _) = git::status_entries(&raw);
    let unmerged = status.iter().any(|e| git::is_conflict(e.0, e.1));
    let conf = "This repository has unresolved merge conflicts. Resolve them and commit the merge before landing.";
    ensure!(!unmerged, "{conf}");
    Ok(Some(status.is_empty()))
}
fn collect_land_scope(may_land: bool) -> Result<Option<LandScope>> {
    let dirty = "Working directory must be clean before `kt land`. Run `kt` to snapshot current work, or use `kt land --allow-dirty` to stash it temporarily.";
    ensure!(may_land, "{dirty}");
    let Some((base, save_count)) = git::kite_save_stack()? else {
        say!(dim "{}", "nothing to land - create saves with `kt` first".dimmed());
        return Ok(None);
    };
    let (paths, diff) = git::changes_between(&base.tree_ish()?, "HEAD")?;
    Ok(Some((base, save_count, ChangedFiles::new(paths, diff))))
}
fn append_tag_to_message(message: &str, tag: &str) -> String {
    let tag = tag.trim();
    let (subject, rest) = message
        .split_once('\n')
        .map_or((message, None), |(s, b)| (s, Some(b)));
    let suffix = format!(" [{tag}]");
    if tag.is_empty() || subject.trim_end().ends_with(&suffix) {
        return message.into();
    }
    let tagged = format!("{}{suffix}", subject.trim_end());
    let tagged = tagged.trim_start();
    rest.map_or_else(|| tagged.into(), |b| format!("{tagged}\n{b}"))
}
fn render_land_plan(commits: &[CommitGroup], save_count: usize) -> String {
    let (saves, cnt) = (
        pluralize(save_count, "save"),
        pluralize(commits.len(), "commit"),
    );
    let mut out = format!("{} Plan: {saves} {} {cnt}\n\n", "·".cyan(), "→".dimmed());
    for (i, c) in commits.iter().enumerate() {
        let mut lines = c.message.lines();
        let subj = visible(lines.next().unwrap_or("").trim()).bold();
        let _ = writeln!(out, "  {}. {subj}", i + 1);
        let body: Vec<&str> = lines.map(str::trim).filter(|l| !l.is_empty()).collect();
        for l in body.iter().take(MAX_BODY) {
            let _ = writeln!(out, "     {}", visible(l).dimmed());
        }
        if let Some(note) = overflow_note(body.len(), MAX_BODY) {
            let _ = writeln!(out, "     {}", note.dimmed());
        }
        let overflow = overflow_note(c.files.len(), MAX_PLAN_FILES_SHOWN);
        let shown = c.files.len().min(MAX_PLAN_FILES_SHOWN);
        for (pos, file) in c.files[..shown].iter().enumerate() {
            let g = ["├─", "└─"][usize::from(pos + 1 == shown && overflow.is_none())];
            let _ = writeln!(out, "     {} {}", g.dimmed(), visible(file));
        }
        if let Some(note) = overflow {
            let _ = writeln!(out, "     {} {}", "└─".dimmed(), note.dimmed());
        }
    }
    out.push('\n');
    out
}
fn execute_land(base: &KiteBase, commits: &[CommitGroup], hooks: Hooks) -> Result<()> {
    let ok = !commits.is_empty() || git::changed_paths(&base.tree_ish()?, "HEAD")?.is_empty();
    let empty = "Refusing to land an empty plan - that would discard the saves.";
    ensure!(ok, "{empty}");
    run_land_transaction(|pre, tx| {
        let entries = saved_entries(&base.tree_ish()?, pre)?;
        prepare_landing_head(base, pre, tx)?;
        let tip = (git::check_ref("HEAD"), git::trim("write-tree", &[])?);
        create_commits(commits, hooks, &entries, tip).map(|(_, changed)| changed)
    })
}
fn ensure_checked_out(saved: &[String]) -> Result<()> {
    let root = git::repo_root()?;
    let absent: HashSet<&str> = saved
        .iter()
        .map(String::as_str)
        .filter(|p| root.join(p).symlink_metadata().is_err())
        .collect();
    if absent.is_empty() {
        return Ok(());
    }
    let tagged = git::run("ls-files -t -z", &[])?;
    let mut left_out = tagged
        .split('\0')
        .filter_map(|e| e.strip_prefix("S "))
        .filter(|p| absent.contains(p));
    let Some(first) = left_out.next() else {
        return Ok(());
    };
    let more = and_more(left_out.count(), "other file");
    bail!(
        "The saves change {first:?}{more}, which this sparse checkout leaves out, and staging here would make that look deleted. Land with `--granularity fine`, which commits in a private checkout, or check it out first with `git sparse-checkout add`."
    )
}
fn execute_windowed_land(
    base: &KiteBase,
    windows: &[WindowPlan],
    commit_hooks: &[String],
    hooks: Hooks,
) -> Result<()> {
    let empty = "Refusing to land an empty plan - that would discard the saves.";
    ensure!(windows.iter().any(|w| !w.2.is_empty()), "{empty}");
    run_land_transaction(|pre, tx| {
        windows::land_windows(base, pre, tx, windows, commit_hooks, hooks)
    })
}
fn run_land_transaction(build: impl FnOnce(&str, &str) -> Result<HashSet<String>>) -> Result<()> {
    git::ensure_no_git_operation("kt land")?;
    let prev = ensure_no_land_in_progress()?;
    let old_pre = git::check_ref(PRE_LAND_REF);
    let changed = "The worktree changed while planning the land. Save or stash those changes, then run `kt land` again; no history was rewritten.";
    ensure!(git::is_clean()?, "{changed}");
    let target = git::head_position()?;
    let (wt, pre) = (
        git::current_worktree_key()?,
        git::trim("rev-parse HEAD", &[])?,
    );
    let tx_ref = unique_kite_ref(TRANSACTION_REF_PREFIX);
    let (oid, tx) = install_in_progress_marker(
        prev,
        old_pre.as_deref(),
        &pre,
        &target.land_key(),
        &wt,
        &tx_ref,
    )?;
    let rewrite = (|| -> Result<()> {
        let changed = build(&pre, &tx_ref)?;
        verify_saved_tree(&pre, "HEAD", &changed, "the saves")?;
        let no_c = "Kite's land transaction produced no commit to finalize";
        let head = git::check_ref(&tx_ref).context(no_c)?;
        stash::record_landed_head(&head)?;
        finalize_landed_head(&target, &pre, &head)?;
        let rec_e = "Could not record the landed HEAD for `kt undo`";
        record_landed_head(&oid, &tx, &head).context(rec_e)?;
        if !changed.is_empty() {
            say!(ok "Included commit-hook changes to {}", pluralize(changed.len(), "file"));
        }
        Ok(())
    })();
    let Err(error) = rewrite else { return Ok(()) };
    let desc = target.describe();
    if let Err(re) = restore_head(&target, &pre, &tx_ref) {
        bail!(
            "{error:#}\n\nKite could not restore {desc}: {re:#}\nYour saves are retained at `{PRE_LAND_REF}`. Resolve the problem above, then run `kt undo` in this worktree."
        );
    }
    let recovery = format!(
        "{error:#}\n\nThe rewrite was undone. You are back on {desc} with every save intact.\nFix the problem above, then run `kt land` again."
    );
    if let Err(me) = restore_previous_marker(&oid, &tx) {
        bail!(
            "{recovery}\n\nKite could not restore the previous rollback marker: {me:#}. Run `kt undo` before retrying."
        );
    }
    Err(anyhow!(recovery))
}
fn prepare_landing_head(base: &KiteBase, pre: &str, tx_ref: &str) -> Result<()> {
    let moved = "Kite's reserved land transaction ref moved before rewriting began";
    ensure!(git::check_ref(tx_ref).as_deref() == Some(pre), "{moved}");
    git::ok("symbolic-ref HEAD", &[tx_ref])?;
    match base {
        KiteBase::Commit(sha) => git::ok("reset -q", &[sha]),
        KiteBase::Root => {
            git::ok("update-ref -d", &[tx_ref, pre])?;
            git::ok("read-tree --empty", &[])
        }
    }
}
fn finalize_landed_head(target: &Head, pre: &str, new_head: &str) -> Result<()> {
    match target {
        Head::Branch(b) => {
            let busy = format!(
                "`{b}` was checked out in another worktree while Kite was landing; it was left untouched"
            );
            ensure!(!branch_checked_out_elsewhere(b)?, "{busy}");
            let r = format!("refs/heads/{b}");
            let mv =
                format!("`{b}` moved while Kite was landing; its newer value was left untouched");
            git::ok("update-ref", &[&r, new_head, pre]).context(mv)?;
            git::ok("symbolic-ref -m", &["kt land", "HEAD", &r])
        }
        Head::Detached(_) => git::ok("update-ref --no-deref -m", &["kt land", "HEAD", new_head]),
    }
}
fn saved_entries(from: &str, to: &str) -> Result<HashMap<String, String>> {
    let cmd = "diff-tree -r -z --no-renames --ignore-submodules=none";
    index_records(&git::run(cmd, &[from, to])?)
}
fn index_records(raw: &str) -> Result<HashMap<String, String>> {
    let (mut records, mut rest) = (HashMap::new(), raw.as_bytes());
    while let Some((chg, path, next)) = git::raw_record(rest)? {
        let header = std::str::from_utf8(chg)?;
        let parts: Vec<&str> = header.split(' ').collect();
        let [_, mode, _, oid, _] = parts.as_slice() else {
            bail!("Unexpected diff-tree record {header:?}")
        };
        let path = std::str::from_utf8(path)?;
        records.insert(path.into(), format!("{mode} {oid}\t{path}\0"));
        rest = next;
    }
    Ok(records)
}
fn create_commits(
    commits: &[CommitGroup],
    hooks: Hooks,
    entries: &HashMap<String, String>,
    mut tip: Tip,
) -> Result<(Tip, HashSet<String>)> {
    let mut hook_changes = HashSet::new();
    for commit in commits {
        let planned: HashSet<&str> = commit.files.iter().map(String::as_str).collect();
        if !commit.files.is_empty() {
            let mut records = String::new();
            for p in &commit.files {
                let rec = entries
                    .get(p)
                    .with_context(|| format!("{p:?} has no saved entry to stage"))?;
                records.push_str(rec);
            }
            git::stdin("update-index -z --index-info", records.as_bytes())?;
            let _ = git::run("update-index -q --refresh", &[]);
        }
        let staged = git::trim("write-tree", &[])?;
        for path in git::changed_paths(&tip.1, &staged)? {
            let msg = format!(
                "Staging included {path:?} outside this commit's planned files. Keep a file-to-directory replacement in one commit."
            );
            ensure!(planned.contains(path.as_str()), "{msg}");
        }
        git::commit_git(&commit.message, hooks)?;
        let out = git::trim("rev-parse HEAD HEAD^{tree}", &[])?;
        let no_c = "Could not resolve the commit just created";
        let (head, tree) = out.split_once('\n').context(no_c)?;
        if tree != staged {
            for path in git::changed_paths(&staged, tree)? {
                let msg = format!(
                    "A commit hook changed {path:?}, which is outside this commit's planned files. Keep hook staging limited to the current commit's files."
                );
                ensure!(planned.contains(path.as_str()), "{msg}");
                // The saves' own spelling can differ from the file's where names ignore case.
                let untracked_list = path.eq_ignore_ascii_case(git::LIST_FILE)
                    && entries.get(&path).is_some_and(|e| e.starts_with("000000 "))
                    && git::repo_root()?.join(&path).symlink_metadata().is_ok();
                let landed_list = "A commit hook staged `LIST.md`, which these saves stop tracking, so your untracked copy would have landed. Make the hook stage only the files it changes, not everything.";
                ensure!(!untracked_list, "{landed_list}");
                hook_changes.insert(path);
            }
        }
        let clean = hooks != Hooks::Run || git::trim("write-tree", &[])? == tree;
        let left = "A commit hook left staged changes after committing. Those changes were not included; adjust the hook to stage them before the commit is written.";
        ensure!(clean, "{left}");
        match &tip.0 {
            Some(parent) if tree == tip.1 => git::ok("reset --soft", &[parent])?,
            _ => tip = (Some(head.into()), tree.into()),
        }
    }
    Ok((tip, hook_changes))
}
fn verify_saved_tree(
    saved: &str,
    landed: &str,
    hook_changes: &HashSet<String>,
    label: &str,
) -> Result<()> {
    for path in git::changed_paths(saved, landed)? {
        let msg = format!(
            "The landed contents of {path:?} differ from {label} without a committed hook change."
        );
        ensure!(hook_changes.contains(&path), "{msg}");
    }
    Ok(())
}
pub(crate) fn publish_current_branch() -> Result<()> {
    if !git::has_remote() {
        say!(dim "No remote - history stays local");
        return Ok(());
    }
    let branch = git::branch_to_publish()?;
    let bref = format!("refs/heads/{branch}");
    let rref = format!("refs/remotes/origin/{branch}");
    let remote_sha = git::check_ref(&rref).or_else(|| {
        still(format!("Checking origin/{branch}"), || {
            git::ok("fetch origin", &[&bref])
        })
        .ok()?;
        git::check_ref(&rref).or_else(|| git::check_ref("FETCH_HEAD"))
    });
    let force = match &remote_sha {
        Some(sha) if !git::is_ancestor(sha, "HEAD") => {
            confirm_discarding_remote_commits(&branch, sha)?;
            Some(format!("--force-with-lease={bref}:{sha}"))
        }
        _ => None,
    };
    let spec = format!("{bref}:{bref}");
    let args: Vec<&str> = std::iter::once(spec.as_str())
        .chain(force.as_deref())
        .collect();
    still(format!("Publishing {branch}"), || git::ok("push --set-upstream origin", &args)).map_err(|err| {
        if remote_moved(&err) {
            anyhow!("Push rejected - `origin/{branch}` has moved or been deleted since you last fetched it. Run `git fetch --prune origin` to see what changed, then rerun `kt publish`.")
        } else {
            err.context(format!("Could not publish `{branch}`"))
        }
    })?;
    say!(ok "Published {}", branch.bold());
    Ok(())
}
fn remote_moved(err: &anyhow::Error) -> bool {
    let d = format!("{err:#}");
    ["stale info", "fetch first", "non-fast-forward"]
        .iter()
        .any(|m| d.contains(m))
}
fn confirm_discarding_remote_commits(branch: &str, remote_sha: &str) -> Result<()> {
    if matches!(pre_land_state(), PreLandState::Atomic(_, AtomicLandPhase::Completed { land: l })
        if l.target == branch && git::is_ancestor(remote_sha, &l.pre_land_sha) && git::is_ancestor(&l.landed_head, "HEAD"))
    {
        return Ok(());
    }
    let dropped = git::subjects_missing_from_head(remote_sha)?;
    say!(warn "`origin/{branch}` has {} that {} does not:", pluralize(dropped.len(), "commit"), "your branch".bold());
    for subj in dropped.iter().take(10) {
        say!("     {} {}", "-".dimmed(), visible(subj));
    }
    if let Some(note) = overflow_note(dropped.len(), 10) {
        say!("     {}", note.dimmed());
    }
    let ok = confirm("Publishing will discard them from the remote. Continue?")?;
    let msg = format!(
        "Publish cancelled - `origin/{branch}` untouched. Run `git fetch origin {branch}` and reconcile if you want to keep those commits."
    );
    ensure!(ok, "{msg}");
    Ok(())
}

#[cfg(test)]
mod tests;
