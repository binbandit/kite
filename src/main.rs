// Output goes through `ui::say!`, which survives a closed pipe.
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod ai;
mod babysit;
mod clock;
mod diff;
mod git;
mod land;
mod pr;
mod synth;
mod ui;

// Shared with the integration tests, which use a different subset of it.
#[cfg(test)]
#[allow(dead_code)]
mod test_support;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use colored::*;
use std::collections::HashSet;
use std::io::Write;
use std::process::ExitCode;

use crate::babysit::{AgentFlags, Harness};
use crate::git::{
    Head, Hooks, SAVE_PREFIX, StatusEntry, base_remote, check_ref, commit_git,
    ensure_no_git_operation, execute_git, execute_git_bytes, get_default_branch,
    has_commits_no_ref_holds, has_remote, head_position, is_inside_git_repository, kite_save_stack,
    lock_current_worktree, origin_branch_tip, origin_fetches_every_branch, recorded_default_branch,
    short_sha, staged_paths, status_entries, unstage_keeping_marks,
};
use crate::land::{
    Granularity, LandOptions, land, publish_current_branch, recovery_blocks_commands, undo,
};
use crate::pr::{PrOptions, create_pull_request, ship};
use crate::ui::{Spinner, pluralize, say, visible};

const WORKFLOW_HELP: &str = "\
Everyday flow:
  kt              quicksave everything on the current branch
  kt land         rewrite your saves into reviewable commits
  kt publish      push the branch (force-with-lease), or `kt push`
  kt pr           open a GitHub pull request with gh
  kt ship         quicksave, land, publish, and open a PR (auto-confirm)

Run `kt <command> --help` for details.";

#[derive(Parser)]
#[command(
    name = "kt",
    about = "Fast quicksaves and inspectable AI-assisted landing",
    version,
    after_help = WORKFLOW_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Create or checkout a flow branch
    Go { name: String },
    /// Group Kite saves into reviewable local commits
    Land {
        /// Publish the rewritten branch after landing
        #[arg(short = 'p', long)]
        push: bool,
        /// Preserve local worktree changes by stashing them while landing
        #[arg(long)]
        allow_dirty: bool,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Reference tag to append to landed commit titles (e.g. PROJ-123)
        #[arg(short = 't', long)]
        tag: Option<String>,
        /// Skip Git hooks while creating the landed commits
        #[arg(long)]
        no_verify: bool,
        /// How finely to split the saves into commits
        #[arg(short = 'g', long, value_enum, default_value_t)]
        granularity: Granularity,
    },
    /// Publish the current branch after reviewing local history
    #[command(visible_alias = "push")]
    Publish,
    /// Open a GitHub pull request for the current branch (requires gh)
    Pr {
        /// Create the pull request as a draft
        #[arg(long)]
        draft: bool,
        /// Target base branch (defaults to the repository's default branch)
        #[arg(long)]
        base: Option<String>,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Quicksave, land, publish, and open or refresh a PR (auto-confirms land and PR)
    #[command(
        after_help = "Like `kt && kt land -yp && kt pr -y`, with one push after PR target checks.
Stops on failure. Remote-history replacement still requires confirmation."
    )]
    Ship {
        /// Create the pull request as a draft
        #[arg(long)]
        draft: bool,
        /// Target base branch (defaults to an existing PR's base or the default branch)
        #[arg(long)]
        base: Option<String>,
        /// Reference tag to append to landed commit titles (e.g. PROJ-123)
        #[arg(short = 't', long)]
        tag: Option<String>,
        /// Skip Git hooks while creating the landed commits
        #[arg(long)]
        no_verify: bool,
        /// How finely to split the saves into commits
        #[arg(short = 'g', long, value_enum, default_value_t)]
        granularity: Granularity,
        /// Babysit the PR in this terminal until it is merged or closed, with the agent flag given or $KITE_AGENT
        #[arg(long)]
        babysit: bool,
        #[command(flatten)]
        agent: AgentFlags,
    },
    /// Undo the last quicksave, or the last land when there is no quicksave
    Undo,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Best effort, like stdout: a closed stderr must not turn the
            // failure being reported into a panic.
            let _ = writeln!(std::io::stderr(), "{} {error:#}", "✗".red());
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let inside_repo = is_inside_git_repository()?;
    let command_lock = if inside_repo {
        Some(lock_current_worktree()?)
    } else {
        None
    };
    // `kt undo` is the recovery command, so it is never blocked by the state
    // it exists to clear: it inspects that state itself and reports what it
    // finds. Checking here first would make the advice every other command
    // gives ("run `kt undo`") impossible to follow.
    if inside_repo && !matches!(&cli.command, Some(Commands::Undo)) && recovery_blocks_commands()? {
        anyhow::bail!(
            "A `kt land` was interrupted in this worktree. Run `kt undo` to recover its saves before doing anything else."
        );
    }

    match cli.command {
        None if !inside_repo => Ok(Cli::command().print_help()?),
        None => save(),
        Some(Commands::Go { name }) => go(&name),
        Some(Commands::Land {
            push,
            allow_dirty,
            yes,
            tag,
            no_verify,
            granularity,
        }) => block_on(land(LandOptions {
            push,
            yes,
            allow_dirty,
            tag,
            hooks: if no_verify { Hooks::Skip } else { Hooks::Run },
            granularity,
        })),
        Some(Commands::Publish) => publish_current_branch(),
        Some(Commands::Pr { draft, base, yes }) => {
            block_on(create_pull_request(PrOptions { draft, base, yes }))
        }
        Some(Commands::Ship {
            draft,
            base,
            tag,
            no_verify,
            granularity,
            babysit,
            agent,
        }) => {
            // Find the agent before anything is saved or published.
            let harness = babysit
                .then(|| Harness::locate(agent.chosen()))
                .transpose()?;
            let url = block_on(ship(
                PrOptions {
                    draft,
                    base,
                    yes: true,
                },
                tag,
                if no_verify { Hooks::Skip } else { Hooks::Run },
                granularity,
            ))?;
            let Some(harness) = harness else {
                return Ok(());
            };
            // Babysitting can take hours, and the agent may run Kite itself.
            drop(command_lock);
            block_on(harness.babysit(&url))
        }
        Some(Commands::Undo) => undo(),
    }
}

fn block_on<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

fn save() -> Result<()> {
    ensure_no_git_operation("kt")?;

    let status = execute_git_bytes(&[
        "status",
        "--porcelain",
        "-z",
        "--ignore-submodules=none",
        // `add -A` takes untracked files whatever `status.showUntrackedFiles`
        // says, so they must count as something to save.
        "--untracked-files=normal",
    ])?;

    let status = status_entries(&status);

    // Committing here would either fail with a wall of git hints or record the
    // conflict markers as if they were real content. An unfinished merge was
    // refused above, so these come from something like a conflicted stash pop.
    if status.iter().any(StatusEntry::is_unmerged) {
        anyhow::bail!(
            "This repository has unresolved conflicts. Fix the conflicted files and `git add` them before saving."
        );
    }

    if status.is_empty() {
        let note = match kite_save_stack() {
            Ok(Some(stack)) => format!(
                "nothing new - {} ready to land",
                pluralize(stack.count, "save")
            ),
            Ok(None) => "nothing to save".to_string(),
            // Only the count is missing, and a command with nothing to do
            // must not fail for it: saves at the edge of a shallow clone
            // cannot be counted, and `kt land` explains why when asked.
            Err(_) => "nothing new".to_string(),
        };
        say!("{} {}", "·".dimmed(), note.dimmed());
        return Ok(());
    }

    let staged_by_kite = !status.iter().any(StatusEntry::is_staged);
    // What Kite stages it takes back when the save fails. Left staged, its
    // own `add -A` would pass for a hand-picked selection, and the next `kt`
    // would save only that stale subset. `add -A` also turns each `git add -N`
    // mark into an ordinary staged file, and only the status from before it
    // says which those were.
    let marked: HashSet<&[u8]> = status
        .iter()
        .filter(|entry| entry.is_intent_to_add())
        .map(|entry| entry.path)
        .collect();
    if staged_by_kite && let Err(error) = execute_git(&["add", "-A"]) {
        // Git stages what it can before it refuses the rest, as it does for
        // an untracked file outside a sparse checkout's directories.
        let staged = if marked.is_empty() {
            None
        } else {
            staged_paths().ok()
        };
        let _ = unstage_keeping_marks(&marked, staged.as_deref());
        return Err(error);
    }
    let staged = staged_paths()?;
    // Neither a submodule's uncommitted contents nor an edit outside a sparse
    // checkout's directories is staged by `add -A`, and neither is an error.
    if staged.is_empty() {
        anyhow::bail!(
            "Nothing could be staged in this repository. Save changes inside a submodule from its own directory. In a sparse checkout, check out a directory with `git sparse-checkout add` to save changes in it."
        );
    }

    let msg = format!("{SAVE_PREFIX} {}", clock::now().strftime("%H:%M:%S"));
    if let Err(error) = commit_git(&msg, Hooks::Skip) {
        if staged_by_kite {
            let _ = unstage_keeping_marks(&marked, Some(&staged));
        }
        return Err(error);
    }

    say!(
        "{} {}",
        "·".dimmed(),
        format!("saved {}", pluralize(staged.len(), "file")).dimmed()
    );
    // `add -A` takes a repository inside the worktree as a pointer to its
    // commit. Git says so on stderr, which a quiet save never shows. One the
    // user staged was their decision.
    if staged_by_kite {
        for nested in staged.iter().filter(|staged| staged.new_gitlink) {
            say!(
                "{} `{}` is a Git repository of its own, so this save holds its commit, not its files. To change that, `kt undo`, then ignore it or `git submodule add` it.",
                "!".yellow(),
                visible(&String::from_utf8_lossy(&nested.path))
            );
        }
    }
    Ok(())
}

fn go(name: &str) -> Result<()> {
    ensure_no_git_operation("kt go")?;

    let local_ref = format!("refs/heads/{name}");
    if name.starts_with('-') {
        anyhow::bail!("Branch names cannot start with '-'.");
    }
    // A valid ref name that Git then refuses to create a branch under.
    if name == "HEAD" {
        anyhow::bail!("Invalid branch name `HEAD`");
    }
    execute_git(&["check-ref-format", &local_ref])
        .with_context(|| format!("Invalid branch name `{name}`"))?;

    // Every path below moves `HEAD`. Saves made on a detached `HEAD` belong to
    // no branch, and git's warning about leaving them behind goes to the
    // stderr of a switch that succeeded, which nobody sees.
    if let Head::Detached(sha) = head_position()?
        && has_commits_no_ref_holds(&sha)?
    {
        anyhow::bail!(
            "HEAD is detached at {} with commits no branch holds, and `kt go` would leave them behind. Keep them with `git switch -c <name>`, then try again.",
            short_sha(&sha)
        );
    }

    if check_ref(&local_ref).is_some() {
        execute_git(&["switch", "--", name])?;
        say!("{} Switched to {}", "✓".green(), name.bold());
        return Ok(());
    }

    let has_remote = has_remote();
    let base_remote = base_remote()?;

    if has_remote {
        let mut remotes = vec!["origin"];
        if base_remote != "origin" {
            remotes.push(&base_remote);
        }
        for remote in remotes {
            let spinner = Spinner::still(format!("Checking {remote}"));
            // Never pruned, whatever `fetch.prune` says: a tracking ref left
            // by a branch deleted on origin can hold the only copy of its
            // commits, and the check below has to see it.
            let fetched = execute_git(&["fetch", "--no-prune", remote]);
            spinner.stop();
            fetched
                .with_context(|| format!("Could not fetch {remote}, so no branch was created"))?;
        }

        // A branch that exists only on origin is someone's work in progress -
        // possibly your own from another machine. Branching off the default
        // branch instead would silently create a divergent branch with the
        // same name, and the next `kt publish` would overwrite theirs.
        //
        // The fetch above has already said that origin has no such branch
        // when it brings every branch and left no tracking ref. Origin is
        // asked again only where that proves nothing: a narrowed refspec
        // never brings the branch, and a tracking ref outlives a branch
        // deleted on origin.
        let tracked = check_ref(&format!("refs/remotes/origin/{name}"));
        let on_origin = if tracked.is_none() && origin_fetches_every_branch() {
            None
        } else {
            let spinner = Spinner::still("Checking origin");
            let asked = origin_branch_tip(name);
            spinner.stop();
            asked.with_context(|| {
                format!("Could not ask origin about `{name}`, so no branch was created")
            })?
        };
        if let Some(tip) = on_origin {
            return adopt_origin_branch(name, &tip);
        }
        // Origin has no such branch, yet a tracking ref of that name is
        // here: usually left by a branch deleted on origin, sometimes put
        // there by the user's own refspec. Its commits may be merged or may
        // exist nowhere else, and Kite cannot tell which, so it neither
        // resumes them nor drops the ref.
        if let Some(leftover) = tracked {
            anyhow::bail!(
                "origin has no branch `{name}`, but this clone has `origin/{name}` at {}. To continue from it, run `git switch -c {name} origin/{name}`. If it is left over from a branch deleted on origin and you want a fresh start, run `git branch -dr origin/{name}`, then `kt go {name}` again.",
                short_sha(&leftover)
            );
        }
    }

    // The default branch, and its tracking ref when this clone has one.
    let default_base = || -> Result<(String, Option<String>)> {
        let default_branch = get_default_branch(has_remote.then_some(base_remote.as_str()))?;
        let tracking = format!("refs/remotes/{base_remote}/{default_branch}");
        let tracked = has_remote && check_ref(&tracking).is_some();
        Ok((default_branch, tracked.then_some(tracking)))
    };
    let mut start = default_base()?;
    // A default branch renamed on the remote leaves the recorded `HEAD` on
    // the old name, and a fetch does not correct it. Once the old branch is
    // pruned here the record names nothing, and only then is the remote
    // asked: asking for every new branch would cost a round trip each time
    // for something that happens once in a repository's life. Best effort,
    // since the local branch below is still there to start from.
    if has_remote && start.1.is_none() && recorded_default_branch(&base_remote).is_some() {
        let spinner = Spinner::still(format!("Checking {base_remote}"));
        let _ = execute_git(&["remote", "set-head", &base_remote, "--auto"]);
        spinner.stop();
        start = default_base()?;
    }
    let (default_branch, tracking) = start;
    let base = tracking.unwrap_or_else(|| format!("refs/heads/{default_branch}"));
    execute_git(&["switch", "--no-track", "-c", name, &base])?;
    let base_name = base
        .strip_prefix("refs/remotes/")
        .or_else(|| base.strip_prefix("refs/heads/"))
        .unwrap_or(&base);

    say!(
        "{} Created {} {}",
        "✓".green(),
        name.bold(),
        format!("from {base_name}").dimmed()
    );
    Ok(())
}

/// Checks out a branch origin has at `tip` and this repository does not.
fn adopt_origin_branch(name: &str, tip: &str) -> Result<()> {
    let remote_ref = format!("refs/remotes/origin/{name}");
    // A single-branch or shallow clone fetches only its own branch, so the
    // fetch of origin did not bring this one. Fetching it by name leaves the
    // refspecs as the user set them; `kt publish` records the upstream on its
    // first push.
    if check_ref(&remote_ref).as_deref() != Some(tip) {
        let spinner = Spinner::still(format!("Fetching {name}"));
        let fetched = execute_git(&["fetch", "origin", &format!("refs/heads/{name}")]);
        spinner.stop();
        fetched.with_context(|| {
            format!("Could not fetch `{name}` from origin, so no branch was created")
        })?;
    }
    execute_git(&["switch", "--no-track", "-c", name, tip])?;

    // Tracking is set once the switch is done. Git tracks only a ref its
    // fetch refspec covers, which a tracking ref left from before `git remote
    // set-branches` is not, and a `switch --track` refused for that has
    // already put the branch's files in the index of the branch it stayed on.
    let tracking =
        execute_git(&["branch", &format!("--set-upstream-to={remote_ref}"), name]).is_ok();
    let source = if tracking {
        "tracking origin"
    } else {
        "from origin"
    };
    say!(
        "{} Switched to {} {}",
        "✓".green(),
        name.bold(),
        source.dimmed()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, acquire_cwd_lock, git, init_repo, write_file};

    fn run_save_in_repo(repo: &std::path::Path) -> Result<()> {
        crate::test_support::with_repo_cwd(repo, save)
    }

    fn run_go_in_repo(repo: &std::path::Path, name: &str) -> Result<()> {
        crate::test_support::with_repo_cwd(repo, || go(name))
    }

    fn run_default_in_cwd(path: &std::path::Path) -> Result<Option<String>> {
        crate::test_support::with_repo_cwd(path, || {
            if !is_inside_git_repository()? {
                return Ok(Some(Cli::command().render_help().to_string()));
            }

            save()?;
            Ok(None)
        })
    }

    #[test]
    fn save_commits_only_pre_staged_changes() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        write_file(&repo.path, "tracked.txt", "staged change\n");
        write_file(&repo.path, "other.txt", "left unstaged\n");
        git(&repo.path, &["add", "tracked.txt"]);

        run_save_in_repo(&repo.path).expect("save should succeed");

        let saved_files = git(
            &repo.path,
            &["show", "--name-only", "--pretty=format:", "HEAD"],
        );
        assert_eq!(saved_files.trim(), "tracked.txt");

        let status = git(&repo.path, &["status", "--porcelain"]);
        assert!(status.contains(" M other.txt"));
    }

    #[test]
    fn save_stages_everything_when_index_is_empty() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        write_file(&repo.path, "tracked.txt", "modified without staging\n");
        write_file(&repo.path, "new.txt", "brand new file\n");

        run_save_in_repo(&repo.path).expect("save should succeed");

        let saved_files = git(
            &repo.path,
            &["show", "--name-only", "--pretty=format:", "HEAD"],
        );
        assert!(saved_files.lines().any(|line| line == "tracked.txt"));
        assert!(saved_files.lines().any(|line| line == "new.txt"));

        let status = git(&repo.path, &["status", "--porcelain"]);
        assert!(
            status.trim().is_empty(),
            "expected clean status, got: {status}"
        );
    }

    #[test]
    fn save_on_clean_tree_is_a_safe_no_op() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let head_before = git(&repo.path, &["rev-parse", "HEAD"]);

        run_save_in_repo(&repo.path).expect("clean-tree save should succeed");

        let head_after = git(&repo.path, &["rev-parse", "HEAD"]);
        assert_eq!(head_before, head_after);
    }

    #[test]
    fn save_explains_unstageable_submodule_changes_and_preserves_them() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let nested = init_repo();
        git(
            &repo.path,
            &["clone", "-q", nested.path.to_str().unwrap(), "nested"],
        );
        git(&repo.path, &["add", "nested"]);
        git(
            &repo.path,
            &["commit", "-m", "chore: add nested repository"],
        );
        let before = git(&repo.path, &["rev-parse", "HEAD"]);
        write_file(&repo.path, "nested/tracked.txt", "inner work\n");

        let error =
            run_save_in_repo(&repo.path).expect_err("submodule contents need their own save");

        assert!(
            error
                .to_string()
                .contains("Save changes inside a submodule from its own directory")
        );
        assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), before);

        write_file(&repo.path, "tracked.txt", "outer work\n");
        run_save_in_repo(&repo.path).expect("parent work can still be saved");
        assert_eq!(
            git(&repo.path, &["diff", "--name-only", "HEAD~", "HEAD"]).trim(),
            "tracked.txt"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path.join("nested/tracked.txt")).unwrap(),
            "inner work\n"
        );
    }

    /// Unstaging Kite's `add -A` after a failed commit also clears the marks
    /// `git add -N` made, and without them `git diff` no longer shows the files.
    #[test]
    fn a_failed_save_keeps_intent_to_add_marks() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let status = || git(&repo.path, &["status", "--porcelain"]);
        git(&repo.path, &["config", "gpg.program", "false"]);
        git(&repo.path, &["config", "commit.gpgsign", "true"]);
        write_file(&repo.path, "new.txt", "draft\n");
        write_file(&repo.path, "unmarked.txt", "left alone\n");
        git(&repo.path, &["add", "-N", "new.txt"]);
        assert_eq!(status(), " A new.txt\n?? unmarked.txt\n");

        run_save_in_repo(&repo.path).expect_err("the commit cannot be signed");
        assert_eq!(status(), " A new.txt\n?? unmarked.txt\n");

        // A file moved by hand and marked is listed as a rename, with nothing
        // shown as added.
        git(&repo.path, &["reset", "-q"]);
        std::fs::remove_file(repo.path.join("new.txt")).unwrap();
        std::fs::rename(repo.path.join("tracked.txt"), repo.path.join("moved.txt")).unwrap();
        git(&repo.path, &["add", "-N", "moved.txt"]);
        let moved = " R tracked.txt -> moved.txt\n?? unmarked.txt\n";
        assert_eq!(status(), moved);

        run_save_in_repo(&repo.path).expect_err("the commit cannot be signed");
        assert_eq!(status(), moved);
    }

    /// A new file inside what `HEAD` holds as a file gets in the way of the
    /// reset that keeps marks: the deletion stays staged, and the retry then
    /// saves that deletion alone.
    #[test]
    fn a_failed_save_beside_a_mark_unstages_a_file_replaced_by_a_directory() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let status = || git(&repo.path, &["status", "--porcelain"]);
        git(&repo.path, &["config", "gpg.program", "false"]);
        git(&repo.path, &["config", "commit.gpgsign", "true"]);
        std::fs::remove_file(repo.path.join("tracked.txt")).unwrap();
        write_file(&repo.path, "tracked.txt/inside.txt", "now a directory\n");
        write_file(&repo.path, "new.txt", "draft\n");
        git(&repo.path, &["add", "-N", "new.txt"]);
        assert_eq!(status(), " A new.txt\n D tracked.txt\n");

        run_save_in_repo(&repo.path).expect_err("the commit cannot be signed");
        assert_eq!(status(), " A new.txt\n D tracked.txt\n");

        git(&repo.path, &["config", "commit.gpgsign", "false"]);
        run_save_in_repo(&repo.path).expect("the retry should save everything");
        assert_eq!(status(), "");
    }

    /// Git stages what it can before refusing the rest. Left in the index,
    /// that part would pass for a hand-picked selection on the next `kt`.
    #[test]
    fn a_save_git_refuses_to_stage_in_full_leaves_nothing_staged() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let status = || git(&repo.path, &["status", "--porcelain"]);
        write_file(&repo.path, "kept/one.txt", "one\n");
        write_file(&repo.path, "left-out/one.txt", "one\n");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-m", "chore: add directories"]);
        git(&repo.path, &["sparse-checkout", "set", "--cone", "kept"]);
        write_file(&repo.path, "kept/one.txt", "edited\n");
        write_file(&repo.path, "kept/loose.txt", "untracked\n");
        write_file(&repo.path, "kept/new.txt", "marked\n");
        git(&repo.path, &["add", "-N", "kept/new.txt"]);
        // Outside the directories the checkout holds, where Git adds nothing
        // unless told to.
        write_file(&repo.path, "left-out/new.txt", "new\n");
        let before = status();

        let error = run_save_in_repo(&repo.path).expect_err("Git will not add the file");
        assert!(
            format!("{error:#}").contains("left-out/new.txt"),
            "{error:#}"
        );
        assert_eq!(status(), before);
    }

    /// Kite's own `add -A` is not a selection. Left in the index by a commit
    /// that failed, it would make the retry save a stale subset and report it
    /// as the whole.
    #[test]
    fn a_failed_save_unstages_only_what_kite_staged() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let staged = || git(&repo.path, &["diff", "--cached", "--name-only"]);
        git(&repo.path, &["config", "gpg.program", "false"]);
        git(&repo.path, &["config", "commit.gpgsign", "true"]);
        write_file(&repo.path, "tracked.txt", "first attempt\n");
        write_file(&repo.path, "new.txt", "first attempt\n");

        run_save_in_repo(&repo.path).expect_err("the commit cannot be signed");
        assert_eq!(staged(), "");

        git(&repo.path, &["config", "commit.gpgsign", "false"]);
        write_file(&repo.path, "tracked.txt", "newer edit\n");
        write_file(&repo.path, "later.txt", "added since\n");
        run_save_in_repo(&repo.path).expect("the retry should save everything");
        assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");

        // A selection the user staged is theirs to keep, even after a failure.
        git(&repo.path, &["config", "commit.gpgsign", "true"]);
        write_file(&repo.path, "tracked.txt", "chosen\n");
        write_file(&repo.path, "other.txt", "left out\n");
        git(&repo.path, &["add", "tracked.txt"]);
        run_save_in_repo(&repo.path).expect_err("the commit cannot be signed");
        assert_eq!(staged(), "tracked.txt\n");
    }

    #[test]
    #[cfg(unix)]
    fn quicksave_skips_prepare_message_and_post_commit_hooks() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        for (hook, script) in [
            ("prepare-commit-msg", "#!/bin/sh\nexit 1\n"),
            ("post-commit", "#!/bin/sh\ntouch post-commit-ran\n"),
        ] {
            let path = format!(".git/hooks/{hook}");
            write_file(&repo.path, &path, script);
            std::fs::set_permissions(repo.path.join(path), std::fs::Permissions::from_mode(0o755))
                .expect("hook should be executable");
        }
        write_file(&repo.path, "tracked.txt", "saved work\n");

        run_save_in_repo(&repo.path).expect("quicksaves must bypass all commit hooks");

        assert!(git(&repo.path, &["log", "-1", "--format=%s"]).starts_with(SAVE_PREFIX));
        assert!(!repo.path.join("post-commit-ran").exists());
    }

    #[test]
    fn quicksave_supports_repository_names_with_trailing_spaces() {
        let _lock = acquire_cwd_lock();
        let directory = TempDir::new("kite-test-whitespace");
        let repo = directory.path.join("repository ");
        std::fs::create_dir(&repo).expect("repository should be created");
        crate::test_support::init_isolated_repo(&repo);
        write_file(&repo, "saved.txt", "work\n");

        run_save_in_repo(&repo).expect("the repository path must retain its trailing space");

        assert!(git(&repo, &["log", "-1", "--format=%s"]).starts_with(SAVE_PREFIX));
    }

    /// `add -A` takes untracked files whatever `status.showUntrackedFiles`
    /// says, so hiding them from status must not hide them from a save.
    #[test]
    fn save_includes_new_files_when_status_hides_untracked_ones() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(&repo.path, &["config", "status.showUntrackedFiles", "no"]);
        write_file(&repo.path, "new.txt", "brand new\n");

        run_save_in_repo(&repo.path).expect("save should succeed");

        assert_eq!(
            git(&repo.path, &["show", "--name-only", "--format=", "HEAD"]).trim(),
            "new.txt"
        );
    }

    /// `check-ref-format` explains nothing on stderr, so the failure has to
    /// name the command rather than end on an empty "Git error: ".
    #[test]
    fn go_explains_an_invalid_branch_name() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        let error = run_go_in_repo(&repo.path, "a..b").expect_err("`a..b` is not a branch name");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("Invalid branch name `a..b`"),
            "{rendered}"
        );
        assert!(rendered.contains("check-ref-format"), "{rendered}");

        let error = run_go_in_repo(&repo.path, "HEAD").expect_err("Git has no branch `HEAD`");
        assert!(format!("{error:#}").contains("Invalid branch name `HEAD`"));
    }

    #[test]
    fn go_switches_to_existing_branch_without_recreating_it() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let default_branch = git(&repo.path, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let default_branch = default_branch.trim();

        git(&repo.path, &["checkout", "-b", "existing-flow"]);
        write_file(&repo.path, "tracked.txt", "existing branch work\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "feat: existing flow work"]);
        let existing_head = git(&repo.path, &["rev-parse", "HEAD"]);

        git(&repo.path, &["checkout", default_branch]);

        run_go_in_repo(&repo.path, "existing-flow").expect("go should switch branches");

        let current_branch = git(&repo.path, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let current_head = git(&repo.path, &["rev-parse", "HEAD"]);
        assert_eq!(current_branch.trim(), "existing-flow");
        assert_eq!(current_head, existing_head);
    }

    #[test]
    fn go_checks_out_a_remote_only_branch_instead_of_forking_over_it() {
        let _lock = acquire_cwd_lock();
        let (repo, _remote) = crate::test_support::init_repo_with_remote_branch("teammate-work");

        run_go_in_repo(&repo.path, "teammate-work").expect("go should adopt the remote branch");

        let current_branch = git(&repo.path, &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(current_branch.trim(), "teammate-work");

        // The colleague's commit must be on the branch, not orphaned on the
        // remote waiting to be force-pushed away by the next `kt publish`.
        let subjects = git(&repo.path, &["log", "--format=%s"]);
        assert!(
            subjects.lines().any(|line| line == "feat: teammate work"),
            "expected the remote branch's history, got: {subjects}"
        );

        let upstream = git(
            &repo.path,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        );
        assert_eq!(upstream.trim(), "origin/teammate-work");
    }

    #[test]
    fn go_preserves_slashes_in_the_remote_default_branch() {
        let _lock = acquire_cwd_lock();
        let (repo, _remote) = crate::test_support::init_repo_with_remote_branch("release/stable");
        git(&repo.path, &["fetch", "origin"]);
        // Recorded here only: the remote's own `HEAD` names another branch.
        // A base the user chose this way must survive `kt go`. Git's default
        // keeps it; `followRemoteHEAD = always` would have Git overwrite it.
        git(
            &repo.path,
            &["config", "remote.origin.followRemoteHEAD", "create"],
        );
        git(
            &repo.path,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release/stable",
            ],
        );

        run_go_in_repo(&repo.path, "new-work")
            .expect("the complete default branch name must resolve");

        assert_eq!(
            git(&repo.path, &["symbolic-ref", "refs/remotes/origin/HEAD"]).trim(),
            "refs/remotes/origin/release/stable"
        );

        assert_eq!(
            git(&repo.path, &["rev-parse", "HEAD"]),
            git(
                &repo.path,
                &["rev-parse", "refs/remotes/origin/release/stable"]
            )
        );
        assert_eq!(
            git(&repo.path, &["branch", "--show-current"]).trim(),
            "new-work"
        );
        assert!(!git(&repo.path, &["config", "--list"]).contains("branch.new-work.remote"));
    }

    #[test]
    fn go_in_a_fork_starts_from_the_parents_default_branch() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base = git(&repo.path, &["branch", "--show-current"]);
        let base = base.trim();
        let origin = TempDir::new("kite-test-fork");
        let upstream = TempDir::new("kite-test-parent");
        for (name, remote) in [("origin", &origin), ("upstream", &upstream)] {
            git(&remote.path, &["init", "--bare", "-q"]);
            git(
                &repo.path,
                &["remote", "add", name, remote.path.to_str().unwrap()],
            );
        }
        git(&repo.path, &["push", "-q", "origin", base]);
        // The parent has since moved its default branch; the fork has not.
        git(
            &repo.path,
            &["commit", "--allow-empty", "-m", "feat: parent moved on"],
        );
        git(
            &repo.path,
            &["push", "-q", "upstream", "HEAD:refs/heads/release"],
        );
        git(
            &upstream.path,
            &["symbolic-ref", "HEAD", "refs/heads/release"],
        );
        git(&repo.path, &["reset", "-q", "--hard", "HEAD~"]);

        run_go_in_repo(&repo.path, "new-work").expect("go should branch from the parent");

        assert_eq!(
            git(&repo.path, &["log", "-1", "--format=%s"]).trim(),
            "feat: parent moved on"
        );
    }

    /// A single-branch or shallow clone fetches only its own branch, so no
    /// tracking ref ever says what else origin has.
    #[test]
    fn go_adopts_an_origin_branch_the_clone_does_not_fetch() {
        let _lock = acquire_cwd_lock();
        let (repo, _remote) = crate::test_support::init_repo_with_remote_branch("teammate-work");
        let default_branch = git(&repo.path, &["branch", "--show-current"]);
        git(
            &repo.path,
            &["remote", "set-branches", "origin", default_branch.trim()],
        );
        let refspec = git(&repo.path, &["config", "--get-all", "remote.origin.fetch"]);

        run_go_in_repo(&repo.path, "teammate-work").expect("go should adopt the remote branch");

        assert_eq!(
            git(&repo.path, &["branch", "--show-current"]).trim(),
            "teammate-work"
        );
        assert_eq!(
            git(&repo.path, &["log", "-1", "--format=%s"]).trim(),
            "feat: teammate work"
        );
        assert_eq!(
            git(&repo.path, &["config", "--get-all", "remote.origin.fetch"]),
            refspec,
            "the user's refspecs are theirs"
        );

        // A tracking ref left from before the refspec was narrowed cannot be
        // tracked either, and Git refuses that only after switching files.
        git(&repo.path, &["switch", "-q", default_branch.trim()]);
        git(&repo.path, &["branch", "-q", "-D", "teammate-work"]);
        git(
            &repo.path,
            &[
                "fetch",
                "-q",
                "origin",
                "teammate-work:refs/remotes/origin/teammate-work",
            ],
        );
        run_go_in_repo(&repo.path, "teammate-work").expect("go should adopt the remote branch");
        assert_eq!(
            git(&repo.path, &["branch", "--show-current"]).trim(),
            "teammate-work"
        );
        assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    }

    /// A tracking ref outlives its branch on origin until a fetch prunes it,
    /// so it cannot say the branch is there. Starting from it would revive
    /// merged work, and dropping it could discard the only copy of unmerged
    /// work.
    #[test]
    fn go_neither_resumes_nor_drops_a_branch_deleted_on_origin() {
        let _lock = acquire_cwd_lock();
        let (repo, remote) = crate::test_support::init_repo_with_remote_branch("feature-x");
        let start = git(&repo.path, &["rev-parse", "HEAD"]);
        // The user's own fetches prune; the one `kt go` runs must not.
        git(&repo.path, &["config", "remote.origin.prune", "true"]);
        git(&repo.path, &["fetch", "-q", "origin"]);
        let leftover = git(&repo.path, &["rev-parse", "refs/remotes/origin/feature-x"]);
        git(&remote.path, &["update-ref", "-d", "refs/heads/feature-x"]);

        let error = run_go_in_repo(&repo.path, "feature-x")
            .expect_err("the leftover commits may be merged or the only copy");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("git switch -c feature-x origin/feature-x"),
            "{rendered}"
        );
        assert!(
            rendered.contains("git branch -dr origin/feature-x"),
            "{rendered}"
        );
        assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), start);
        assert_eq!(
            git(&repo.path, &["rev-parse", "refs/remotes/origin/feature-x"]),
            leftover
        );
        assert_eq!(git(&repo.path, &["branch", "--list", "feature-x"]), "");
    }

    /// A default branch renamed on origin leaves the recorded `origin/HEAD`
    /// naming the old one, and a plain fetch never corrects it. Once the old
    /// branch has been pruned here, the record names nothing, and Kite reads
    /// the default again rather than fall back to a stale local branch.
    #[test]
    fn go_follows_a_renamed_default_branch_once_the_old_one_is_pruned() {
        let _lock = acquire_cwd_lock();
        let (repo, remote) = crate::test_support::init_repo_with_remote_branch("renamed");
        let old = git(&repo.path, &["branch", "--show-current"]);
        git(&repo.path, &["fetch", "-q", "origin"]);
        git(&repo.path, &["remote", "set-head", "origin", old.trim()]);
        git(
            &remote.path,
            &["symbolic-ref", "HEAD", "refs/heads/renamed"],
        );
        git(
            &remote.path,
            &["update-ref", "-d", &format!("refs/heads/{}", old.trim())],
        );
        git(&repo.path, &["fetch", "-q", "--prune", "origin"]);

        run_go_in_repo(&repo.path, "new-work").expect("go should branch from the new default");

        assert_eq!(
            git(&repo.path, &["rev-parse", "HEAD"]),
            git(&remote.path, &["rev-parse", "refs/heads/renamed"])
        );
    }

    /// The README invites saving on a detached `HEAD`, where only the reflog
    /// holds the saves. Git's warning about leaving them behind goes to the
    /// stderr of a switch nobody sees.
    #[test]
    fn go_refuses_to_leave_detached_saves_behind() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let default_branch = git(&repo.path, &["branch", "--show-current"]);
        let default_branch = default_branch.trim();
        git(&repo.path, &["checkout", "-q", "--detach"]);
        write_file(&repo.path, "tracked.txt", "detached work\n");
        run_save_in_repo(&repo.path).expect("a detached HEAD can be saved");
        let saved = git(&repo.path, &["rev-parse", "HEAD"]);

        // Both a new branch and an existing one would move off the save.
        for name in ["my-feature", default_branch] {
            let error = run_go_in_repo(&repo.path, name).expect_err("the save would be stranded");
            assert!(format!("{error:#}").contains("git switch -c"), "{error:#}");
            assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
        }
        assert_eq!(
            git(&repo.path, &["for-each-ref", "refs/heads/my-feature"]),
            ""
        );

        // A detached commit that a branch already holds strands nothing.
        git(&repo.path, &["checkout", "-q", "--detach", default_branch]);
        run_go_in_repo(&repo.path, default_branch).expect("nothing would be left behind");
    }

    #[test]
    fn go_before_the_first_commit_says_what_is_missing() {
        let _lock = acquire_cwd_lock();
        let repo = TempDir::new("kite-test-unborn");
        crate::test_support::init_isolated_repo(&repo.path);

        let error = run_go_in_repo(&repo.path, "feature").expect_err("there is nothing to branch");

        let rendered = format!("{error:#}");
        assert!(rendered.contains("No commits yet"), "{rendered}");
        assert!(!rendered.contains("ambiguous argument"), "{rendered}");
    }

    #[test]
    fn go_does_not_create_a_branch_after_a_failed_fetch() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let before = git(&repo.path, &["symbolic-ref", "HEAD"]);
        let missing = repo.path.join("missing-remote");
        git(
            &repo.path,
            &["remote", "add", "origin", missing.to_str().unwrap()],
        );

        let error =
            run_go_in_repo(&repo.path, "new-work").expect_err("failed fetch must stop branching");

        assert!(error.to_string().contains("Could not fetch origin"));
        assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), before);
        assert!(
            crate::test_support::with_repo_cwd(&repo.path, || check_ref("refs/heads/new-work"))
                .is_none()
        );
    }

    #[test]
    fn save_refuses_to_snapshot_an_unresolved_merge() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        git(&repo.path, &["checkout", "-q", "-b", "side"]);
        write_file(&repo.path, "tracked.txt", "side change\n");
        git(&repo.path, &["commit", "-qam", "feat: side"]);
        git(&repo.path, &["checkout", "-q", "-"]);
        write_file(&repo.path, "tracked.txt", "main change\n");
        git(&repo.path, &["commit", "-qam", "feat: main"]);

        // Conflicting merge, left unresolved.
        let _ = std::process::Command::new("git")
            .args(["merge", "side"])
            .current_dir(&repo.path)
            .output();

        let err = run_save_in_repo(&repo.path).expect_err("save should refuse a conflicted tree");
        assert!(format!("{err:#}").contains("merge in progress"));
    }

    #[test]
    fn dispatch_blocks_an_incomplete_recovery_marker_before_saving() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let head_before = git(&repo.path, &["rev-parse", "HEAD"]);
        let branch = git(&repo.path, &["branch", "--show-current"]);
        write_file(&repo.path, "tracked.txt", "must stay uncommitted\n");

        // A pre-atomic interrupted marker with no owner is ambiguous. The
        // default command must stop at dispatch rather than creating another
        // save on top of history it cannot safely classify.
        git(
            &repo.path,
            &["update-ref", "refs/kite/pre_land", head_before.trim()],
        );
        git(
            &repo.path,
            &["config", "--local", "kite.preland.branch", branch.trim()],
        );

        let error = crate::test_support::with_repo_cwd(&repo.path, || run(Cli { command: None }))
            .expect_err("an incomplete marker must stop command dispatch");
        assert!(format!("{error:#}").contains("rollback marker is incomplete"));
        assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), head_before);
        assert!(
            git(&repo.path, &["status", "--porcelain"]).contains("tracked.txt"),
            "the pending edit was unexpectedly committed"
        );
    }

    #[test]
    fn land_takes_push_long_or_short() {
        for spelling in [["kt", "land", "--push"], ["kt", "land", "-p"]] {
            let Some(Commands::Land { push, .. }) = Cli::parse_from(spelling).command else {
                panic!("`{}` should parse as land", spelling.join(" "));
            };
            assert!(push, "`{}` should set push", spelling.join(" "));
        }

        // The other land flags keep their own letters.
        let Some(Commands::Land { push, yes, tag, .. }) =
            Cli::parse_from(["kt", "land", "-y", "-t", "PROJ-1"]).command
        else {
            panic!("short flags should parse as land");
        };
        assert!(!push);
        assert!(yes);
        assert_eq!(tag.as_deref(), Some("PROJ-1"));
    }

    #[test]
    fn ship_takes_one_agent_flag_only_with_babysit() {
        let parses = |args: &[&str]| Cli::try_parse_from(args).is_ok();
        assert!(parses(&["kt", "ship", "--babysit"]));
        assert!(parses(&["kt", "ship", "--babysit", "--claude"]));
        assert!(parses(&["kt", "ship", "--babysit", "--codex"]));
        assert!(!parses(&["kt", "ship", "--babysit", "--claude", "--codex"]));
        assert!(!parses(&["kt", "ship", "--codex"]));

        let Some(Commands::Ship { babysit, agent, .. }) =
            Cli::parse_from(["kt", "ship", "--babysit", "--codex"]).command
        else {
            panic!("`kt ship --babysit --codex` should parse as ship");
        };
        assert!(babysit);
        assert_eq!(agent.chosen(), Some(crate::babysit::Agent::Codex));
    }

    #[test]
    fn granularity_defaults_to_coarse_and_reaches_land_and_ship() {
        let granularity = |args: &[&str]| match Cli::parse_from(args).command {
            Some(Commands::Land { granularity, .. } | Commands::Ship { granularity, .. }) => {
                granularity
            }
            _ => panic!("`{}` should parse as land or ship", args.join(" ")),
        };

        assert_eq!(granularity(&["kt", "land"]), Granularity::Coarse);
        assert_eq!(
            granularity(&["kt", "land", "-g", "fine"]),
            Granularity::Fine
        );
        assert_eq!(
            granularity(&["kt", "land", "--granularity", "per-save"]),
            Granularity::PerSave
        );
        assert_eq!(granularity(&["kt", "ship"]), Granularity::Coarse);
        assert_eq!(
            granularity(&["kt", "ship", "-g", "fine"]),
            Granularity::Fine
        );
        assert!(Cli::try_parse_from(["kt", "land", "-g", "tiny"]).is_err());
    }

    #[test]
    fn push_is_a_visible_alias_for_publish() {
        assert!(matches!(
            Cli::parse_from(["kt", "push"]).command,
            Some(Commands::Publish)
        ));
        assert!(matches!(
            Cli::parse_from(["kt", "publish"]).command,
            Some(Commands::Publish)
        ));
        // Visible, so it shows up for someone reading `kt --help`.
        assert!(
            Cli::command()
                .render_help()
                .to_string()
                .contains("[alias: push]")
        );
    }

    /// Every other command points at `kt undo` when recovery state is
    /// unreadable, so dispatch must let `kt undo` through to say what it
    /// found rather than repeating the same advice back.
    #[test]
    fn undo_stays_reachable_when_the_marker_cannot_be_classified() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let head = git(&repo.path, &["rev-parse", "HEAD"]);
        let branch = git(&repo.path, &["branch", "--show-current"]);

        // A half-written legacy marker: a pointer and a branch, but no owner
        // or landed HEAD, so nothing can be restored from it.
        git(
            &repo.path,
            &["update-ref", "refs/kite/pre_land", head.trim()],
        );
        git(
            &repo.path,
            &["config", "--local", "kite.preland.branch", branch.trim()],
        );

        let error = crate::test_support::with_repo_cwd(&repo.path, || {
            run(Cli {
                command: Some(Commands::Undo),
            })
        })
        .expect_err("an unclassifiable marker cannot be undone");

        let rendered = format!("{error:#}");
        assert!(rendered.contains("cannot be undone safely"), "{rendered}");
        assert!(rendered.contains("refs/kite/land_state"), "{rendered}");
    }

    #[test]
    fn default_command_shows_help_outside_git_repo() {
        let _lock = acquire_cwd_lock();
        let dir = TempDir::new("kite-test-non-repo");

        let help = run_default_in_cwd(&dir.path)
            .expect("default command should succeed outside a git repo")
            .expect("non-git repo should render help");

        assert!(help.contains("Fast quicksaves and inspectable AI-assisted landing"));
        assert!(help.contains("Usage: kt [COMMAND]"));
        assert!(help.contains("Everyday flow:"));
    }
}
