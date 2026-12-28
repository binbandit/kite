//! `kt` CLI entrypoint, `kt` (save), and `kt go`.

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

#[cfg(test)]
#[allow(dead_code)]
mod test_support;

use std::{collections::HashSet, io::Write, process::ExitCode};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, CommandFactory, Parser, Subcommand};
use colored::*;

use crate::babysit::{AgentFlags, Harness};
use crate::git::{Head, Hooks, SAVE_PREFIX};
use crate::land::{
    Granularity, LandOptions, land, publish_current_branch, recovery_blocks_commands, undo,
};
use crate::pr::{PrOptions, create_pull_request, ship};
use crate::ui::{pluralize, say, still, visible};

const WORKFLOW_HELP: &str = "\
Everyday flow:
  kt              quicksave everything on the current branch
  kt land         rewrite your saves into reviewable commits
  kt publish      push the branch (force-with-lease), or `kt push`
  kt pr           open a GitHub pull request with gh
  kt ship         quicksave, land, publish, and open a PR (auto-confirm)

Run `kt <command> --help` for details.";

#[derive(Parser)]
#[command(name = "kt", about = "Fast quicksaves and inspectable AI-assisted landing", version, after_help = WORKFLOW_HELP)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Args)]
struct CommitFlags {
    /// Reference tag to append to landed commit titles (e.g. PROJ-123)
    #[arg(short = 't', long)]
    tag: Option<String>,
    /// Skip Git hooks while creating the landed commits
    #[arg(long)]
    no_verify: bool,
    /// How finely to split the saves into commits
    #[arg(short = 'g', long, value_enum, default_value_t)]
    granularity: Granularity,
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
        #[command(flatten)]
        commit: CommitFlags,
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
        after_help = "Like `kt && kt land -yp && kt pr -y`, with one push after PR target checks.\nStops on failure. Remote-history replacement still requires confirmation."
    )]
    Ship {
        /// Create the pull request as a draft
        #[arg(long)]
        draft: bool,
        /// Target base branch (defaults to an existing PR's base or the default branch)
        #[arg(long)]
        base: Option<String>,
        #[command(flatten)]
        commit: CommitFlags,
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
            let _ = writeln!(std::io::stderr(), "{} {error:#}", "✗".red());
            ExitCode::FAILURE
        }
    }
}
fn run(cli: Cli) -> Result<()> {
    let inside = git::is_inside_git_repository()?;
    let lock = inside.then(git::lock_current_worktree).transpose()?;
    let blocked =
        inside && !matches!(&cli.command, Some(Commands::Undo)) && recovery_blocks_commands()?;
    let rec = "A `kt land` was interrupted in this worktree. Run `kt undo` to recover its saves before doing anything else.";
    ensure!(!blocked, "{rec}");
    let hooks = |no_verify| if no_verify { Hooks::Skip } else { Hooks::Run };
    match cli.command {
        None if !inside => Ok(Cli::command().print_help()?),
        None => save(),
        Some(Commands::Go { name }) => go(&name),
        Some(Commands::Land {
            push,
            allow_dirty,
            yes,
            commit: c,
        }) => block_on(land(LandOptions {
            push,
            yes,
            allow_dirty,
            tag: c.tag,
            hooks: hooks(c.no_verify),
            granularity: c.granularity,
        })),
        Some(Commands::Publish) => publish_current_branch(),
        Some(Commands::Pr { draft, base, yes }) => {
            block_on(create_pull_request(PrOptions { draft, base, yes }))
        }
        Some(Commands::Ship {
            draft,
            base,
            commit: c,
            babysit,
            agent,
        }) => {
            let harness = babysit
                .then(|| Harness::locate(agent.chosen()))
                .transpose()?;
            let url = block_on(ship(
                PrOptions {
                    draft,
                    base,
                    yes: true,
                },
                c.tag,
                hooks(c.no_verify),
                c.granularity,
            ))?;
            if let Some(harness) = harness {
                drop(lock);
                block_on(harness.babysit(&url))?;
            }
            Ok(())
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
    git::ensure_no_git_operation("kt")?;
    let cmd = "status --porcelain -z --ignore-submodules=none --untracked-files=normal";
    let raw = git::bytes(cmd, &[])?;
    let (status, has_list) = git::status_entries(&raw);
    let staged_by_kite = !status.iter().any(git::is_staged);
    let (paths, left_out): (&[&str], _) = if staged_by_kite && has_list {
        (&git::ALL_BUT_LIST, " (LIST.md left out)")
    } else {
        (&[], "")
    };
    let conf = "This repository has unresolved conflicts. Fix the conflicted files and `git add` them before saving.";
    ensure!(!status.iter().any(|e| git::is_conflict(e.0, e.1)), "{conf}");
    if status.is_empty() {
        let note = match git::kite_save_stack() {
            Ok(Some((_, n))) => format!("nothing new - {} ready to land", pluralize(n, "save")),
            Ok(None) => "nothing to save".into(),
            Err(_) => "nothing new".into(),
        };
        let note = format!("{note}{left_out}");
        say!("{} {}", "·".dimmed(), note.dimmed());
        return Ok(());
    }
    let marked: HashSet<&[u8]> = status
        .iter()
        .filter(|e| git::is_intent_to_add(e))
        .map(|e| e.2)
        .collect();
    if staged_by_kite && let Err(err) = git::ok("--no-literal-pathspecs add -A", paths) {
        let staged = (!marked.is_empty())
            .then(|| git::staged_paths().ok())
            .flatten();
        let _ = git::unstage_keeping_marks(&marked, staged.as_deref());
        return Err(err);
    }
    let staged = git::staged_paths()?;
    let empty = "Nothing could be staged in this repository. Save changes inside a submodule from its own directory. In a sparse checkout, check out a directory with `git sparse-checkout add` to save changes in it.";
    ensure!(!staged.is_empty(), "{empty}");
    let msg = format!("{SAVE_PREFIX} {}", clock::now().strftime("%H:%M:%S"));
    if let Err(err) = git::commit_git(&msg, Hooks::Skip) {
        if staged_by_kite {
            let _ = git::unstage_keeping_marks(&marked, Some(&staged));
        }
        return Err(err);
    }
    let saved = pluralize(staged.len(), "file");
    say!(dim "{}", format!("saved {saved}{left_out}").dimmed());
    if staged_by_kite {
        for s in staged.iter().filter(|s| s.is_gitlink) {
            let raw = String::from_utf8_lossy(&s.path);
            let p = visible(&raw);
            say!(warn "`{p}` is a Git repository of its own, so this save holds its commit, not its files. To change that, `kt undo`, then ignore it or `git submodule add` it.");
        }
    }
    Ok(())
}
fn go(name: &str) -> Result<()> {
    git::ensure_no_git_operation("kt go")?;
    ensure!(
        !name.starts_with('-'),
        "Branch names cannot start with '-'."
    );
    ensure!(name != "HEAD", "Invalid branch name `HEAD`");
    let local_ref = format!("refs/heads/{name}");
    let bad = format!("Invalid branch name `{name}`");
    git::ok("check-ref-format", &[&local_ref]).context(bad)?;
    if let Head::Detached(sha) = git::head_position()? {
        let args = [sha.as_str(), "--not", "--branches", "--tags", "--remotes"];
        if !git::trim("rev-list -n 1", &args)?.is_empty() {
            let s = git::short_sha(&sha);
            bail!(
                "HEAD is detached at {s} with commits no branch holds, and `kt go` would leave them behind. Keep them with `git switch -c <name>`, then try again."
            );
        }
    }
    if git::check_ref(&local_ref).is_some() {
        git::ok("switch --", &[name])?;
        say!(ok "Switched to {}", name.bold());
        return Ok(());
    }
    let has_remote = git::has_remote();
    let base_remote = git::configured_base_remote()?.unwrap_or_else(|| "origin".into());
    if has_remote {
        let extra = (base_remote != "origin").then_some(base_remote.as_str());
        for r in std::iter::once("origin").chain(extra) {
            let err = format!("Could not fetch {r}, so no branch was created");
            still(format!("Checking {r}"), || {
                git::ok("fetch --no-prune", &[r])
            })
            .context(err)?;
        }
        let remote_ref = format!("refs/remotes/origin/{name}");
        let tracked = git::check_ref(&remote_ref);
        let all_branches = || {
            git::run("config --get-all remote.origin.fetch", &[]).is_ok_and(|s| {
                let wild = "refs/heads/*:refs/remotes/origin/*";
                s.lines().all(|l| !l.starts_with('^'))
                    && s.lines().any(|l| l.trim_start_matches('+') == wild)
            })
        };
        let on_origin = if tracked.is_none() && all_branches() {
            None
        } else {
            let err = format!("Could not ask origin about `{name}`, so no branch was created");
            still("Checking origin", || git::origin_branch_tip(name)).context(err)?
        };
        if let Some(tip) = on_origin {
            if git::check_ref(&remote_ref).as_deref() != Some(tip.as_str()) {
                let err = format!("Could not fetch `{name}` from origin, so no branch was created");
                let fetch = || git::ok("fetch origin", &[&local_ref]);
                still(format!("Fetching {name}"), fetch).context(err)?;
            }
            git::ok("switch --no-track -c", &[name, &tip])?;
            let up = format!("--set-upstream-to={remote_ref}");
            let src = git::ok("branch", &[&up, name]).map_or("from origin", |()| "tracking origin");
            say!(ok "Switched to {} {}", name.bold(), src.dimmed());
            return Ok(());
        }
        if let Some(leftover) = tracked {
            let s = git::short_sha(&leftover);
            bail!(
                "origin has no branch `{name}`, but this clone has `origin/{name}` at {s}. To continue from it, run `git switch -c {name} origin/{name}`. If it is left over from a branch deleted on origin and you want a fresh start, run `git branch -dr origin/{name}`, then `kt go {name}` again."
            );
        }
    }
    let default_base = || -> Result<(String, Option<String>)> {
        let b = git::get_default_branch(has_remote.then_some(base_remote.as_str()))?;
        let t = format!("refs/remotes/{base_remote}/{b}");
        Ok((b, (has_remote && git::check_ref(&t).is_some()).then_some(t)))
    };
    let mut start = default_base()?;
    if has_remote && start.1.is_none() && git::recorded_default_branch(&base_remote).is_some() {
        let set = || git::ok("remote set-head", &[&base_remote, "--auto"]);
        let _ = still(format!("Checking {base_remote}"), set);
        start = default_base()?;
    }
    let base = start.1.unwrap_or_else(|| format!("refs/heads/{}", start.0));
    git::ok("switch --no-track -c", &[name, &base])?;
    let base_name = base
        .strip_prefix("refs/remotes/")
        .or_else(|| base.strip_prefix("refs/heads/"))
        .unwrap_or(&base);
    say!(ok "Created {} {}", name.bold(), format!("from {base_name}").dimmed());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{check_ref, is_inside_git_repository};
    use crate::test_support::*;
    use std::fs;

    fn sv(p: impl AsRef<std::path::Path>) -> Result<()> {
        p.as_ref().in_cwd(save)
    }
    fn go_in(p: impl AsRef<std::path::Path>, name: &str) -> Result<()> {
        p.as_ref().in_cwd(|| go(name))
    }

    #[test]
    fn save_staging_and_edge_cases() {
        let _l = acquire_cwd_lock();
        let r = init_repo();
        let before = r.head();
        sv(&r).unwrap();
        assert_eq!(r.head(), before);
        r.write("tracked.txt", "staged change\n");
        r.write("other.txt", "left unstaged\n");
        r.g("add tracked.txt");
        sv(&r).unwrap();
        let files = r.g("show --name-only --pretty=format: HEAD");
        assert!(files.trim() == "tracked.txt" && r.status().contains(" M other.txt"));

        let r = init_repo();
        r.write("tracked.txt", "modified without staging\n");
        r.write("new.txt", "brand new file\n");
        sv(&r).unwrap();
        let f = r.g("show --name-only --pretty=format: HEAD");
        let has_line = |n| f.lines().any(|l| l == n);
        assert!(has_line("tracked.txt") && has_line("new.txt") && r.clean());

        let (r, nested) = (init_repo(), init_repo());
        r.clone_in(&nested, "nested");
        r.g("add nested");
        r.cm("chore: add nested repository");
        let before = r.head();
        r.write("nested/tracked.txt", "inner work\n");
        let msg = "Save changes inside a submodule from its own directory";
        ehas(sv(&r), msg);
        assert_eq!(r.head(), before);
        r.write("tracked.txt", "outer work\n");
        sv(&r).unwrap();
        let diff = r.g("diff --name-only HEAD~ HEAD");
        assert!(diff.trim() == "tracked.txt" && r.read("nested/tracked.txt") == "inner work\n");
        #[cfg(unix)]
        {
            let r = init_repo();
            r.sh("prepare-commit-msg", "exit 1");
            r.sh("post-commit", "touch post-commit-ran");
            r.write("tracked.txt", "saved work\n");
            sv(&r).unwrap();
            assert!(r.log1().starts_with(SAVE_PREFIX) && !r.join("post-commit-ran").exists());
        }
        let dir = TempDir::new("kite-test-whitespace");
        let repo = dir.join("repository ");
        fs::create_dir(&repo).unwrap();
        init_isolated_repo(&repo);
        repo.write("saved.txt", "work\n");
        sv(&repo).unwrap();
        assert!(repo.log1().starts_with(SAVE_PREFIX));
        let r = init_repo();
        r.cfg("status.showUntrackedFiles", "no");
        r.write("new.txt", "brand new\n");
        sv(&r).unwrap();
        assert_eq!(r.g("show --name-only --format= HEAD").trim(), "new.txt");
        let r = init_repo();
        r.g("checkout -q -b side");
        r.commit("tracked.txt", "side change\n", "feat: side");
        r.co("-");
        r.commit("tracked.txt", "main change\n", "feat: main");
        let mut c = std::process::Command::new("git");
        let _ = c.args(["merge", "side"]).current_dir(&r.path).output();
        ehas(sv(&r), "merge in progress");
    }

    #[test]
    fn save_leaves_out_an_untracked_list_until_git_tracks_it() {
        let _l = acquire_cwd_lock();
        let saved = |r: &TempDir| r.g("show --name-only --format= HEAD");
        let r = init_repo();
        let before = r.head();
        r.write("LIST.md", "- [ ] an idea\n");
        sv(&r).unwrap();
        assert!(r.head() == before && r.status() == "?? LIST.md\n");
        r.write("tracked.txt", "work\n");
        r.write("docs/LIST.md", "part of the docs\n");
        sv(&r).unwrap();
        assert_eq!(saved(&r), "docs/LIST.md\ntracked.txt\n");
        assert_eq!(r.status(), "?? LIST.md\n");
        r.g("add LIST.md");
        sv(&r).unwrap();
        assert_eq!(saved(&r), "LIST.md\n");
        r.write("LIST.md", "- [x] an idea\n");
        sv(&r).unwrap();
        assert!(saved(&r) == "LIST.md\n" && r.clean());

        let r = init_repo();
        r.commit("LIST.md/old.txt", "old\n", "docs: a folder of that name");
        fs::remove_dir_all(r.join("LIST.md")).unwrap();
        r.write("LIST.md", "- [ ] an idea\n");
        sv(&r).unwrap();
        assert!(saved(&r) == "LIST.md/old.txt\n" && r.status() == "?? LIST.md\n");
    }

    #[test]
    fn failed_saves_preserve_intent_to_add_marks_and_staging() {
        let _l = acquire_cwd_lock();
        let bad_gpg = || {
            let r = init_repo();
            r.cfg("gpg.program", "false");
            r.cfg("commit.gpgsign", "true");
            r
        };
        let r = bad_gpg();
        r.write("new.txt", "draft\n");
        r.write("unmarked.txt", "left alone\n");
        r.g("add -N new.txt");
        let exp = " A new.txt\n?? unmarked.txt\n";
        assert_eq!(r.status(), exp);
        sv(&r).unwrap_err();
        assert_eq!(r.status(), exp);
        r.g("reset -q");
        r.rm("new.txt");
        fs::rename(r.join("tracked.txt"), r.join("moved.txt")).unwrap();
        r.g("add -N moved.txt");
        let moved = " R tracked.txt -> moved.txt\n?? unmarked.txt\n";
        assert_eq!(r.status(), moved);
        sv(&r).unwrap_err();
        assert_eq!(r.status(), moved);

        let r = bad_gpg();
        r.rm("tracked.txt");
        r.write("tracked.txt/inside.txt", "now a directory\n");
        r.write("new.txt", "draft\n");
        r.g("add -N new.txt");
        let exp = " A new.txt\n D tracked.txt\n";
        assert_eq!(r.status(), exp);
        sv(&r).unwrap_err();
        assert_eq!(r.status(), exp);
        r.cfg("commit.gpgsign", "false");
        sv(&r).unwrap();
        assert_eq!(r.status(), "");

        let r = init_repo();
        r.write("kept/one.txt", "one\n");
        r.write("left-out/one.txt", "one\n");
        r.ca("chore: add directories");
        r.g("sparse-checkout set --cone kept");
        r.write("kept/one.txt", "edited\n");
        r.write("kept/loose.txt", "untracked\n");
        r.write("kept/new.txt", "marked\n");
        r.g("add -N kept/new.txt");
        r.write("left-out/new.txt", "new\n");
        let before = r.status();
        ehas(sv(&r), "left-out/new.txt");
        assert_eq!(r.status(), before);

        let r = bad_gpg();
        r.write("tracked.txt", "first attempt\n");
        r.write("new.txt", "first attempt\n");
        sv(&r).unwrap_err();
        assert_eq!(r.g("diff --cached --name-only"), "");
        r.cfg("commit.gpgsign", "false");
        r.write("tracked.txt", "newer edit\n");
        r.write("later.txt", "added since\n");
        sv(&r).unwrap();
        assert_eq!(r.status(), "");
        r.cfg("commit.gpgsign", "true");
        r.write("tracked.txt", "chosen\n");
        r.write("other.txt", "left out\n");
        r.g("add tracked.txt");
        sv(&r).unwrap_err();
        assert_eq!(r.g("diff --cached --name-only"), "tracked.txt\n");
    }

    #[test]
    fn go_local_detached_and_error_cases() {
        let _l = acquire_cwd_lock();
        let r = init_repo();
        let e = efmt(go_in(&r, "a..b"));
        has(&e, "Invalid branch name `a..b`");
        has(&e, "check-ref-format");
        ehas(go_in(&r, "HEAD"), "Invalid branch name `HEAD`");
        let def = r.branch();
        r.g("checkout -b existing-flow");
        r.commit("tracked.txt", "existing branch work\n", "feat: existing");
        let existing = r.head();
        r.co(&def);
        go_in(&r, "existing-flow").unwrap();
        assert!(r.branch() == "existing-flow" && r.head() == existing);

        let r = init_repo();
        let def = r.branch();
        r.g("checkout -q --detach");
        r.write("tracked.txt", "detached work\n");
        sv(&r).unwrap();
        let saved = r.head();
        for name in ["my-feature", def.as_str()] {
            ehas(go_in(&r, name), "git switch -c");
            assert_eq!(r.head(), saved);
        }
        assert_eq!(r.g("for-each-ref refs/heads/my-feature"), "");
        r.g(&format!("checkout -q --detach {def}"));
        go_in(&r, &def).unwrap();

        let r = TempDir::new("kite-test-unborn");
        init_isolated_repo(&r);
        let s = efmt(go_in(&r, "feature"));
        assert!(
            s.contains("No commits yet") && !s.contains("ambiguous argument"),
            "{s}"
        );
        let r = init_repo();
        let before = r.sym();
        r.add_remote("origin", &r.join("missing-remote"));
        ehas(go_in(&r, "new-work"), "Could not fetch origin");
        assert!(r.sym() == before && r.in_cwd(|| check_ref("refs/heads/new-work")).is_none());
    }

    #[test]
    fn go_remote_fork_and_default_branch_tracking() {
        let _l = acquire_cwd_lock();
        let (r, _rem) = init_repo_with_remote_branch("teammate-work");
        go_in(&r, "teammate-work").unwrap();
        let log = r.g("log --format=%s");
        assert!(r.branch() == "teammate-work" && log.lines().any(|l| l == "feat: teammate work"));
        let up = r.g("rev-parse --abbrev-ref --symbolic-full-name @{u}");
        assert_eq!(up.trim(), "origin/teammate-work");

        let (r, _rem) = init_repo_with_remote_branch("release/stable");
        r.g("fetch origin");
        r.cfg("remote.origin.followRemoteHEAD", "create");
        r.g("symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/release/stable");
        go_in(&r, "new-work").unwrap();
        let ohead = r.g("symbolic-ref refs/remotes/origin/HEAD");
        assert_eq!(ohead.trim(), "refs/remotes/origin/release/stable");
        let tip = r.rev("refs/remotes/origin/release/stable");
        assert!(r.head() == tip && r.branch() == "new-work");
        assert!(!r.g("config --list").contains("branch.new-work.remote"));

        let r = init_repo();
        let base = r.branch();
        let (origin, up) = (TempDir::new("kite-fork"), TempDir::new("kite-parent"));
        for (name, rem) in [("origin", &origin), ("upstream", &up)] {
            rem.g("init --bare -q");
            r.add_remote(name, rem);
        }
        r.push_to("origin", &base);
        r.ce("feat: parent moved on");
        r.push_to("upstream", "HEAD:refs/heads/release");
        up.g("symbolic-ref HEAD refs/heads/release");
        r.g("reset -q --hard HEAD~");
        go_in(&r, "new-work").unwrap();
        assert_eq!(r.log1(), "feat: parent moved on");

        let (r, _rem) = init_repo_with_remote_branch("teammate-work");
        let def = r.branch();
        r.g(&format!("remote set-branches origin {def}"));
        let refspec = r.g("config --get-all remote.origin.fetch");
        go_in(&r, "teammate-work").unwrap();
        assert!(r.branch() == "teammate-work" && r.log1() == "feat: teammate work");
        assert_eq!(r.g("config --get-all remote.origin.fetch"), refspec);
        r.g(&format!("switch -q {def}"));
        r.g("branch -q -D teammate-work");
        r.g("fetch -q origin teammate-work:refs/remotes/origin/teammate-work");
        go_in(&r, "teammate-work").unwrap();
        assert!(r.branch() == "teammate-work" && r.clean());

        let (r, remote) = init_repo_with_remote_branch("feature-x");
        let start = r.head();
        r.cfg("remote.origin.prune", "true");
        r.g("fetch -q origin");
        let leftover = r.rev("refs/remotes/origin/feature-x");
        remote.g("update-ref -d refs/heads/feature-x");
        let s = efmt(go_in(&r, "feature-x"));
        has(&s, "git switch -c feature-x origin/feature-x");
        has(&s, "git branch -dr origin/feature-x");
        assert!(r.head() == start && r.rev("refs/remotes/origin/feature-x") == leftover);
        assert!(r.g("branch --list feature-x").is_empty());

        let (r, remote) = init_repo_with_remote_branch("renamed");
        let old = r.branch();
        r.g("fetch -q origin");
        r.g(&format!("remote set-head origin {old}"));
        remote.g("symbolic-ref HEAD refs/heads/renamed");
        remote.g(&format!("update-ref -d refs/heads/{old}"));
        r.g("fetch -q --prune origin");
        go_in(&r, "new-work").unwrap();
        assert_eq!(r.head(), remote.rev("refs/heads/renamed"));
    }

    #[test]
    fn cli_parsing_dispatch_and_help() {
        let parse = |s: &str| Cli::parse_from(s.split_whitespace()).command;
        let ok = |s: &str| Cli::try_parse_from(s.split_whitespace()).is_ok();
        for s in ["kt land --push", "kt land -p"] {
            assert!(matches!(parse(s), Some(Commands::Land { push: true, .. })));
        }
        assert!(matches!(
            parse("kt land -y -t PROJ-1"),
            Some(Commands::Land { push: false, yes: true, commit, .. })
                if commit.tag.as_deref() == Some("PROJ-1")
        ));
        assert!(ok("kt ship --babysit") && ok("kt ship --babysit --claude"));
        assert!(ok("kt ship --babysit --codex") && !ok("kt ship --codex"));
        assert!(!ok("kt ship --babysit --claude --codex"));
        assert!(matches!(
            parse("kt ship --babysit --codex"),
            Some(Commands::Ship { babysit: true, agent, .. })
                if agent.chosen() == Some(crate::babysit::Agent::Codex)
        ));
        let g = |s: &str| match parse(s) {
            Some(Commands::Land { commit, .. } | Commands::Ship { commit, .. }) => {
                commit.granularity
            }
            _ => panic!(),
        };
        assert_eq!(g("kt land"), Granularity::Coarse);
        assert_eq!(g("kt land -g fine"), Granularity::Fine);
        assert_eq!(g("kt land --granularity per-save"), Granularity::PerSave);
        assert_eq!(g("kt ship"), Granularity::Coarse);
        assert_eq!(g("kt ship -g fine"), Granularity::Fine);
        assert!(!ok("kt land -g tiny"));
        for s in ["kt push", "kt publish"] {
            assert!(matches!(parse(s), Some(Commands::Publish)));
        }
        let help = Cli::command().render_help().to_string();
        has(&help, "[alias: push]");
        let _l = acquire_cwd_lock();
        let r = init_repo();
        let (head, branch) = (r.head(), r.branch());
        r.uref("refs/kite/pre_land", &head);
        r.cfg("kite.preland.branch", &branch);
        let run_in = |cmd| r.in_cwd(|| run(Cli { command: cmd }));
        let u = efmt(run_in(Some(Commands::Undo)));
        has_all(&u, &["cannot be undone safely", "refs/kite/land_state"]);
        r.write("tracked.txt", "must stay uncommitted\n");
        ehas(run_in(None), "rollback marker is incomplete");
        assert!(r.head() == head && r.status().contains("tracked.txt"));
        let dir = TempDir::new("kite-test-non-repo");
        assert!(!dir.in_cwd(is_inside_git_repository).unwrap());
        has(&help, "Fast quicksaves and inspectable AI-assisted landing");
        has_all(&help, &["Usage: kt [COMMAND]", "Everyday flow:"]);
    }
}
