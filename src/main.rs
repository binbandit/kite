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
use std::process::ExitCode;

use crate::babysit::{AgentFlags, Harness};
use crate::git::{
    Hooks, SAVE_PREFIX, base_remote, check_ref, commit_git, ensure_no_git_operation, execute_git,
    get_default_branch, has_remote, has_staged_changes, has_unmerged_paths,
    is_inside_git_repository, kite_save_stack, lock_current_worktree,
};
use crate::land::{
    Granularity, LandOptions, land, publish_current_branch, recovery_blocks_commands, undo,
};
use crate::pr::{PrOptions, create_pull_request, ship};
use crate::ui::{Spinner, pluralize};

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
            eprintln!("{} {error:#}", "✗".red());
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

    let status = execute_git(&[
        "status",
        "--porcelain",
        "--ignore-submodules=none",
        // `add -A` takes untracked files whatever `status.showUntrackedFiles`
        // says, so they must count as something to save.
        "--untracked-files=normal",
    ])?;

    // Committing here would either fail with a wall of git hints or record the
    // conflict markers as if they were real content. An unfinished merge was
    // refused above, so these come from something like a conflicted stash pop.
    if has_unmerged_paths(&status) {
        anyhow::bail!(
            "This repository has unresolved conflicts. Fix the conflicted files and `git add` them before saving."
        );
    }

    if status.trim().is_empty() {
        let note = match kite_save_stack()? {
            Some(stack) => format!(
                "nothing new - {} ready to land",
                pluralize(stack.count, "save")
            ),
            None => "nothing to save".to_string(),
        };
        println!("{} {}", "·".dimmed(), note.dimmed());
        return Ok(());
    }

    if !has_staged_changes(&status) {
        execute_git(&["add", "-A"])?;
    }
    // Dirty submodule contents cannot be staged in the parent repository.
    let staged = execute_git(&[
        "diff",
        "--cached",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "-z",
    ])?;
    let saved_files = staged.split('\0').filter(|path| !path.is_empty()).count();
    if saved_files == 0 {
        anyhow::bail!(
            "Nothing could be staged in this repository. Save changes inside modified submodules from their own directories."
        );
    }

    let msg = format!("{SAVE_PREFIX} {}", clock::now().strftime("%H:%M:%S"));
    commit_git(&msg, Hooks::Skip)?;

    println!(
        "{} {}",
        "·".dimmed(),
        format!("saved {}", pluralize(saved_files, "file")).dimmed()
    );
    Ok(())
}

fn go(name: &str) -> Result<()> {
    ensure_no_git_operation("kt go")?;

    let local_ref = format!("refs/heads/{name}");
    if name.starts_with('-') {
        anyhow::bail!("Branch names cannot start with '-'.");
    }
    execute_git(&["check-ref-format", &local_ref])
        .with_context(|| format!("Invalid branch name `{name}`"))?;
    if check_ref(&local_ref).is_some() {
        execute_git(&["switch", "--", name])?;
        println!("{} Switched to {}", "✓".green(), name.bold());
        return Ok(());
    }

    let remote_ref = format!("refs/remotes/origin/{name}");
    let has_remote = has_remote();
    let base_remote = base_remote()?;

    if has_remote {
        let mut remotes = vec!["origin"];
        if base_remote != "origin" {
            remotes.push(&base_remote);
        }
        for remote in remotes {
            let spinner = Spinner::start(format!("Checking {remote}"));
            let fetched = execute_git(&["fetch", remote]);
            spinner.stop();
            fetched.with_context(|| format!("Could not fetch {remote}. No branch was created."))?;
        }
    }

    // A branch that exists only on origin is someone's work in progress —
    // possibly your own from another machine. Branching off the default branch
    // instead would silently create a divergent branch with the same name, and
    // the next `kt publish` would overwrite theirs.
    if has_remote && check_ref(&remote_ref).is_some() {
        execute_git(&["switch", "-c", name, "--track", &remote_ref])?;
        println!(
            "{} Switched to {} {}",
            "✓".green(),
            name.bold(),
            "tracking origin".dimmed()
        );
        return Ok(());
    }

    let default_branch = get_default_branch(has_remote.then_some(base_remote.as_str()))?;
    let remote_base = format!("refs/remotes/{base_remote}/{default_branch}");
    let base = if has_remote && check_ref(&remote_base).is_some() {
        remote_base
    } else {
        format!("refs/heads/{default_branch}")
    };
    execute_git(&["switch", "--no-track", "-c", name, &base])?;
    let base_name = base
        .strip_prefix("refs/remotes/")
        .or_else(|| base.strip_prefix("refs/heads/"))
        .unwrap_or(&base);

    println!(
        "{} Created {} {}",
        "✓".green(),
        name.bold(),
        format!("from {base_name}").dimmed()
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
                .contains("Save changes inside modified submodules")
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
