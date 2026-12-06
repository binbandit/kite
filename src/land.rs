//! Plan a local rewrite, build its commits, and recover failed attempts.

mod commits;
mod publish;
mod recovery;
mod replay;
mod stash;
mod state;
mod windows;
use commits::{Tip, create_commits, saved_entries, verify_saved_tree};
pub(crate) use publish::publish_current_branch;
use recovery::{branch_checked_out_elsewhere, ensure_no_land_in_progress, restore_head};
pub(crate) use recovery::{recovery_blocks_commands, undo};
use state::*;
pub(crate) use windows::Granularity;
use windows::{HistoryPlan, WindowPlan, plan_history, render_history_plan};

use anyhow::{Context, Result, anyhow};
use colored::*;
use std::collections::HashSet;

use crate::diff::ChangedFiles;
use crate::git::{
    Head, Hooks, KiteBase, branch_to_publish, changed_paths, check_ref, current_worktree_key,
    ensure_no_git_operation, execute_git, has_head_commit, has_remote, has_unmerged_paths,
    head_position, kite_save_stack, repo_root, saved_changes, sparse_checkout_may_apply,
};
use crate::synth::{CommitGroup, normalize_groups, sanitize_commit_message, synthesize_groups};
use crate::ui::{
    Spinner, confirm, overflow_note, pluralize, print_ai_unavailable, prompt_line, say, say_raw,
    visible,
};

/// How many files to list under a planned commit before summarizing. The plan
/// is the last thing shown before history is rewritten, and one that scrolls
/// for thousands of lines is one nobody actually reads.
const MAX_PLAN_FILES_SHOWN: usize = 12;
const MAX_PLAN_BODY_LINES_SHOWN: usize = 6;
const EMPTY_INITIAL_MESSAGE: &str = "chore: empty initial snapshot";

#[derive(Clone, Debug)]
struct LandScope {
    base: KiteBase,
    save_count: usize,
    files: ChangedFiles,
}

pub(crate) struct LandOptions {
    pub(crate) push: bool,
    pub(crate) yes: bool,
    pub(crate) allow_dirty: bool,
    pub(crate) tag: Option<String>,
    pub(crate) hooks: Hooks,
    pub(crate) granularity: Granularity,
}

/// The commits a land will create.
enum LandPlan {
    /// Commits built from the saved tip, all at once.
    Whole(Vec<CommitGroup>),
    /// Commits that follow the saves in order, window by window.
    History(HistoryPlan),
}

impl LandPlan {
    fn commits_mut(&mut self) -> Box<dyn Iterator<Item = &mut CommitGroup> + '_> {
        match self {
            LandPlan::Whole(commits) => Box::new(commits.iter_mut()),
            LandPlan::History(plan) => Box::new(plan.commits_mut()),
        }
    }

    fn render(&self, save_count: usize) -> String {
        match self {
            LandPlan::Whole(commits) if commits.is_empty() => String::new(),
            LandPlan::Whole(commits) => render_land_plan(commits, save_count),
            LandPlan::History(plan) => render_history_plan(plan),
        }
    }

    fn execute(&self, base: &KiteBase, hooks: Hooks) -> Result<()> {
        match self {
            LandPlan::Whole(commits) => execute_land(base, commits, hooks),
            LandPlan::History(plan) => {
                execute_windowed_land(base, &plan.windows, &plan.commit_hooks, hooks)
            }
        }
    }
}

pub(crate) async fn land(options: LandOptions) -> Result<()> {
    let LandOptions {
        push,
        yes: auto_confirm,
        allow_dirty,
        tag,
        hooks,
        granularity,
    } = options;

    let Some(status) = land_preflight(push)? else {
        return Ok(());
    };
    let expected_target = head_position()?;
    let expected_head = execute_git(&["rev-parse", "HEAD"])?;
    let Some(scope) = collect_land_scope(allow_dirty, &status)? else {
        return Ok(());
    };

    let Some(mut plan) = plan_land(&scope, granularity, hooks, auto_confirm).await? else {
        return Ok(());
    };
    if let Some(tag) = tag.as_deref() {
        for commit in plan.commits_mut() {
            commit.message = append_tag_to_message(&commit.message, tag);
        }
    }

    if scope.files.paths().is_empty() {
        let outcome = if scope.base == KiteBase::Root {
            "replaces them with one empty initial commit"
        } else {
            "removes them"
        };
        say!(
            "{} These {} cancel out. Landing {outcome} without changing any files.",
            "·".cyan(),
            pluralize(scope.save_count, "save")
        );
    }
    say_raw!("{}", plan.render(scope.save_count));

    let question = if push {
        "Rewrite history and publish?"
    } else {
        "Rewrite history?"
    };
    if !auto_confirm && !confirm(question)? {
        say!("{} Aborted - no history changed", "·".red());
        return Ok(());
    }

    if head_position()? != expected_target || execute_git(&["rev-parse", "HEAD"])? != expected_head
    {
        anyhow::bail!(
            "HEAD changed while planning the land. No history was rewritten; run `kt land` again to review the current saves."
        );
    }

    // Stashed only once the plan is confirmed: uncommitted work stays in place
    // while the plan is drafted and reviewed, and a land that never happens
    // never touches it.
    let stashed = allow_dirty && stash::save()?;
    // In a sparse checkout the stash takes every file outside its directories
    // out of the working tree, a saved one included, so a plan staged here is
    // checked again. A refusal is a failed land: the stash is restored below.
    let checked_out = match &plan {
        LandPlan::Whole(_) if stashed && sparse_checkout_may_apply() => {
            ensure_checked_out(scope.files.paths())
        }
        _ => Ok(()),
    };
    let landed = checked_out.and_then(|()| plan.execute(&scope.base, hooks));
    if stashed && let Err(restore_error) = stash::restore() {
        return Err(match landed {
            Ok(()) => restore_error.context("Landed, but your uncommitted work was not restored"),
            Err(land_error) => anyhow!(
                "{land_error:#}\n\nIn addition, restoring your uncommitted work failed: {restore_error:#}"
            ),
        });
    }
    landed?;

    if push {
        say!("{} Landed", "✓".green());
        publish_current_branch().context("Landed locally, but publishing failed")?;
    } else if !has_remote() {
        say!("{} Landed", "✓".green());
    } else if matches!(head_position(), Ok(Head::Detached(_))) {
        say!(
            "{} Landed - HEAD is detached; create a branch with {} to publish",
            "✓".green(),
            "git switch -c <name>".bold()
        );
    } else {
        say!(
            "{} Landed - review, then {} or {}",
            "✓".green(),
            "kt publish".bold(),
            "kt pr".bold()
        );
    }
    Ok(())
}

/// An unborn branch still needs one commit to represent an empty tree.
fn empty_initial_commit() -> CommitGroup {
    CommitGroup {
        message: EMPTY_INITIAL_MESSAGE.to_string(),
        files: Vec::new(),
    }
}

/// Saves that cancel out need no AI at any granularity, so they keep the
/// whole-stack plan and its empty-root handling.
async fn plan_land(
    scope: &LandScope,
    granularity: Granularity,
    hooks: Hooks,
    auto_confirm: bool,
) -> Result<Option<LandPlan>> {
    if granularity != Granularity::Coarse && !scope.files.paths().is_empty() {
        // No manual fallback: one hand-written message cannot stand in for a
        // history of commits, and an error leaves the saves as they are.
        return plan_history(&scope.base, scope.save_count, granularity, hooks)
            .await
            .map(|plan| Some(LandPlan::History(plan)));
    }
    // Staged in this checkout, so checked before any request is made.
    ensure_checked_out(scope.files.paths())?;
    let Some(mut commits) = plan_commits(&scope.files, auto_confirm).await? else {
        return Ok(None);
    };
    if commits.is_empty() && scope.base == KiteBase::Root {
        commits.push(empty_initial_commit());
    }
    Ok(Some(LandPlan::Whole(commits)))
}

async fn plan_commits(
    files: &ChangedFiles,
    auto_confirm: bool,
) -> Result<Option<Vec<CommitGroup>>> {
    if files.paths().is_empty() {
        return Ok(Some(Vec::new()));
    }
    let spinner = Spinner::start("Synthesizing");
    let result = synthesize_groups(files).await;
    spinner.stop();
    match result {
        Ok(groups) => Ok(Some(normalize_groups(groups, files))),
        Err(error) => {
            print_ai_unavailable(&error);
            if auto_confirm {
                anyhow::bail!(
                    "AI synthesis is unavailable. Rerun `kt land` without --yes to enter a commit message manually."
                );
            }
            let Some(message) = prompt_line("One commit message (blank to abort)")? else {
                say!("{} Aborted - no history changed", "·".red());
                return Ok(None);
            };
            Ok(Some(vec![CommitGroup {
                message: sanitize_commit_message(&message),
                files: files.paths().to_vec(),
            }]))
        }
    }
}

/// Everything that must hold before Kite touches the worktree. Run before
/// `--allow-dirty` stashes anything, so a repository that cannot be landed
/// never gets its work put away first and its diagnosis second.
fn land_preflight(push: bool) -> Result<Option<String>> {
    if !has_head_commit() {
        say!(
            "{} No commits yet - make an initial commit before landing",
            "·".yellow()
        );
        return Ok(None);
    }

    ensure_no_git_operation("kt land")?;
    ensure_no_land_in_progress()?;

    // Landing itself works on a detached HEAD - it moves HEAD onto the landed
    // commits - but publishing needs a branch name. Checked here so it reports
    // before any work is done, rather than after the rewrite has happened and
    // there is nothing left to do but the push that cannot run.
    if push {
        branch_to_publish()?;
    }

    let status = execute_git(&["status", "--porcelain"])?;
    if has_unmerged_paths(&status) {
        anyhow::bail!(
            "This repository has unresolved merge conflicts. Resolve them and commit the merge before landing."
        );
    }

    Ok(Some(status))
}

/// Runs after `land_preflight`, which has confirmed there is a commit and read
/// `status`, so a large worktree is not walked twice.
fn collect_land_scope(allow_dirty: bool, status: &str) -> Result<Option<LandScope>> {
    if !allow_dirty && !status.trim().is_empty() {
        anyhow::bail!(
            "Working directory must be clean before `kt land`. Run `kt` to snapshot current work, or use `kt land --allow-dirty` to stash it temporarily."
        );
    }

    let Some(stack) = kite_save_stack()? else {
        say!(
            "{} {}",
            "·".dimmed(),
            "nothing to land - create saves with `kt` first".dimmed()
        );
        return Ok(None);
    };

    // The path list is authoritative; the diff is only ever shown to the
    // model, so a path is never recovered from it.
    let (paths, diff) = saved_changes(&stack.base)?;

    Ok(Some(LandScope {
        base: stack.base,
        save_count: stack.count,
        files: ChangedFiles::new(paths, diff),
    }))
}

fn append_tag_to_message(message: &str, tag: &str) -> String {
    let tag = tag.trim();
    if tag.is_empty() {
        return message.to_string();
    }
    let (subject, body) = message.split_once('\n').unwrap_or((message, ""));
    let suffix = format!(" [{tag}]");
    if subject.trim_end().ends_with(&suffix) {
        return message.to_string();
    }
    let tagged = format!("{}{suffix}", subject.trim_end())
        .trim_start()
        .to_string();
    if message.contains('\n') {
        format!("{tagged}\n{body}")
    } else {
        tagged
    }
}

/// Renders the proposed history as a numbered list of commits, each with the
/// files it lands underneath.
fn render_land_plan(commits: &[CommitGroup], save_count: usize) -> String {
    let mut plan = format!(
        "{} Plan: {} {} {}\n\n",
        "·".cyan(),
        pluralize(save_count, "save"),
        "→".dimmed(),
        pluralize(commits.len(), "commit"),
    );

    for (index, commit) in commits.iter().enumerate() {
        // The subject gets the numbered line and the body sits indented under
        // it, so a multi-line message never runs flush-left through the file
        // tree. Bodies carry what each commit fixes; this is the one screen
        // read before history is rewritten.
        let mut lines = commit.message.lines();
        let subject = lines.next().unwrap_or("").trim();
        plan.push_str(&format!("  {}. {}\n", index + 1, visible(subject).bold()));

        let body: Vec<&str> = lines
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        for line in body.iter().take(MAX_PLAN_BODY_LINES_SHOWN) {
            plan.push_str(&format!("     {}\n", visible(line).dimmed()));
        }
        if let Some(note) = overflow_note(body.len(), MAX_PLAN_BODY_LINES_SHOWN) {
            plan.push_str(&format!("     {}\n", note.dimmed()));
        }

        // A truncated list closes the tree on its overflow note instead.
        let overflow = overflow_note(commit.files.len(), MAX_PLAN_FILES_SHOWN);
        let shown = commit.files.len().min(MAX_PLAN_FILES_SHOWN);
        for (position, file) in commit.files[..shown].iter().enumerate() {
            let last = position + 1 == shown && overflow.is_none();
            let glyph = if last { "└─" } else { "├─" };
            plan.push_str(&format!("     {} {}\n", glyph.dimmed(), visible(file)));
        }
        if let Some(note) = overflow {
            plan.push_str(&format!("     {} {}\n", "└─".dimmed(), note.dimmed()));
        }
    }

    plan.push('\n');
    plan
}

/// `plan_land` gives saves that cancel out at the root their one empty
/// commit, so an empty plan here only ever removes saves.
fn execute_land(base: &KiteBase, commits: &[CommitGroup], hooks: Hooks) -> Result<()> {
    if commits.is_empty() && !changed_paths(&base.tree_ish()?, "HEAD")?.is_empty() {
        anyhow::bail!("Refusing to land an empty plan - that would discard the saves.");
    }

    run_land_transaction(|pre_land_sha, transaction_ref| {
        let entries = saved_entries(&base.tree_ish()?, pre_land_sha)?;
        prepare_landing_head(base, pre_land_sha, transaction_ref)?;
        create_commits(commits, hooks, &entries, Tip::current()?)
            .map(|(_, hook_changes)| hook_changes)
    })
}

/// Refuses saved files a sparse checkout leaves out of this checkout. The
/// index marks them as not checked out, and staging a saved entry replaces
/// that mark, so the file would look deleted here from then on.
fn ensure_checked_out(saved: &[String]) -> Result<()> {
    let root = repo_root()?;
    // Only a saved file that is not on disk can be one, so the index is
    // asked when there is such a file: one the saves deleted, as a rule.
    let absent: HashSet<&str> = saved
        .iter()
        .map(String::as_str)
        .filter(|path| root.join(path).symlink_metadata().is_err())
        .collect();
    if absent.is_empty() {
        return Ok(());
    }
    // `S` tags an entry the index marks as skipped in the working tree.
    let tagged = execute_git(&["ls-files", "-t", "-z"])?;
    let mut left_out = tagged
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("S "))
        .filter(|path| absent.contains(path));
    let Some(first) = left_out.next() else {
        return Ok(());
    };
    let others = match left_out.count() {
        0 => String::new(),
        more => format!(" and {}", pluralize(more, "other file")),
    };
    anyhow::bail!(
        "The saves change {first:?}{others}, which this sparse checkout leaves out, and staging here would make that look deleted. Land with `--granularity fine`, which commits in a private checkout, or check it out first with `git sparse-checkout add`."
    )
}

/// Lands `windows` in a private checkout. `commit_hooks` are the hooks each
/// commit there must find, as [`replay::commit_hooks_to_carry`] names them.
fn execute_windowed_land(
    base: &KiteBase,
    windows: &[WindowPlan],
    commit_hooks: &[String],
    hooks: Hooks,
) -> Result<()> {
    if windows.iter().all(|window| window.commits.is_empty()) {
        anyhow::bail!("Refusing to land an empty plan - that would discard the saves.");
    }

    run_land_transaction(|pre_land_sha, transaction_ref| {
        replay::land_windows(
            base,
            pre_land_sha,
            transaction_ref,
            windows,
            commit_hooks,
            hooks,
        )
    })
}

/// Rewrites the saves inside one recorded transaction. `build` creates the
/// landed commits on the transaction ref, given the pre-land `HEAD` and that
/// ref, and returns the files commit hooks changed. Whatever it leaves
/// behind, a failure puts the user back where they started.
fn run_land_transaction(build: impl FnOnce(&str, &str) -> Result<HashSet<String>>) -> Result<()> {
    // Preflight checked these before planning, but the plan can take minutes
    // to draft and review, and another worktree may land meanwhile.
    ensure_no_git_operation("kt land")?;
    // Kept so a land that fails cannot overwrite the rollback marker left by
    // the last one that succeeded.
    let previous_marker = PreLandMarker::capture(ensure_no_land_in_progress()?)?;

    if !execute_git(&["status", "--porcelain"])?.trim().is_empty() {
        anyhow::bail!(
            "The worktree changed while planning the land. Save or stash those changes, then run `kt land` again; no history was rewritten."
        );
    }

    // Resolved before anything is rewritten, so the landed commits have a
    // recorded home: a branch to move, or the detached HEAD to leave sitting on
    // them. Discovering it afterwards would mean unwinding a rewrite that had
    // already happened.
    let target = head_position()?;
    let worktree = current_worktree_key()?;
    let pre_land_sha = execute_git(&["rev-parse", "HEAD"])?.trim().to_string();
    // Hooks see a normal branch, and recovery can identify its exact ref.
    let transaction_ref = unique_kite_ref(TRANSACTION_REF_PREFIX);

    let transaction = install_in_progress_marker(
        &previous_marker,
        &pre_land_sha,
        &target.land_key(),
        &worktree,
        &transaction_ref,
    )?;

    let rewrite = (|| -> Result<()> {
        let hook_changes = build(&pre_land_sha, &transaction_ref)?;
        verify_saved_tree(&pre_land_sha, &hook_changes)?;
        let landed_head = check_ref(&transaction_ref)
            .context("Kite's land transaction produced no commit to finalize")?;
        stash::record_landed_head(&landed_head)?;
        finalize_landed_head(&target, &pre_land_sha, &landed_head)?;
        record_landed_head(&transaction, &landed_head)
            .context("Could not record the landed HEAD for `kt undo`")?;
        if !hook_changes.is_empty() {
            say!(
                "{} Included commit-hook changes to {}",
                "✓".green(),
                pluralize(hook_changes.len(), "file")
            );
        }
        Ok(())
    })();

    // Commit creation and marker completion share the same rollback. A land
    // cannot succeed (or publish) until both history and recovery state agree.
    let Err(error) = rewrite else {
        return Ok(());
    };
    if let Err(restore_error) = restore_head(&target, &pre_land_sha, &transaction_ref) {
        anyhow::bail!(
            "{error:#}\n\nKite could not restore {}: {restore_error:#}\nYour saves are retained at `{PRE_LAND_REF}`. Resolve the problem above, then run `kt undo` in this worktree.",
            target.describe()
        );
    }
    let recovery = format!(
        "{error:#}\n\nThe rewrite was undone. You are back on {} with every save intact.\nFix the problem above, then run `kt land` again.",
        target.describe()
    );
    if let Err(marker_error) = restore_previous_marker(&transaction) {
        anyhow::bail!(
            "{recovery}\n\nKite could not restore the previous rollback marker: {marker_error:#}. Run `kt undo` before retrying."
        );
    }
    Err(anyhow!(recovery))
}

/// Builds commits on one exact, transaction-owned temporary branch. Keeping
/// `HEAD` under `refs/heads` preserves the assumptions made by ordinary Git
/// hooks, while every commit advances a persisted recovery pointer with no
/// commit-to-marker crash gap. Cleanup only ever deletes this recorded ref
/// with its expected object id.
fn prepare_landing_head(base: &KiteBase, pre_land_sha: &str, transaction_ref: &str) -> Result<()> {
    if check_ref(transaction_ref).as_deref() != Some(pre_land_sha) {
        anyhow::bail!("Kite's reserved land transaction ref moved before rewriting began");
    }
    execute_git(&["symbolic-ref", "HEAD", transaction_ref])?;

    match base {
        KiteBase::Commit(base_sha) => {
            // Moves the transaction ref and the index; the files keep the saves.
            execute_git(&["reset", "-q", base_sha])?;
        }
        KiteBase::Root => {
            // Deleting the ref while HEAD points to it creates an unborn
            // temporary branch while retaining its exact symbolic HEAD.
            execute_git(&["update-ref", "-d", transaction_ref, pre_land_sha])?;
            execute_git(&["read-tree", "--empty"])?;
        }
    }
    Ok(())
}

/// Moves the target onto the landed commits. The index and files already hold
/// them, so only `HEAD` itself changes: a checkout would rescan the worktree
/// and run post-checkout hooks, whose failure would undo a finished land.
fn finalize_landed_head(target: &Head, pre_land_sha: &str, new_head: &str) -> Result<()> {
    match target {
        Head::Branch(branch) => {
            if branch_checked_out_elsewhere(branch)? {
                anyhow::bail!(
                    "`{branch}` was checked out in another worktree while Kite was landing; it was left untouched"
                );
            }
            let branch_ref = format!("refs/heads/{branch}");
            execute_git(&["update-ref", &branch_ref, new_head, pre_land_sha])
            .with_context(|| {
                format!(
                    "`{branch}` moved while Kite was landing; its newer value was left untouched"
                )
            })?;
            execute_git(&["symbolic-ref", "-m", "kt land", "HEAD", &branch_ref])?;
        }
        // Leave the landed result detached, not symbolically attached to
        // Kite's internal transaction ref.
        Head::Detached(_) => {
            execute_git(&[
                "update-ref",
                "-m",
                "kt land",
                "--no-deref",
                "HEAD",
                new_head,
            ])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod tests;
