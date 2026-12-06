use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};

const MAX_COMMIT_FAILURE_LINES: usize = 12;
const FIRST_LOG_PAGE_SIZE: usize = 100;

pub(crate) const SAVE_PREFIX: &str = "[kite] save";

/// Where the contiguous run of Kite saves at the top of history begins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KiteBase {
    Root,
    Commit(String),
}

/// The contiguous `[kite] save` commits at the top of history.
#[derive(Clone, Debug)]
pub(crate) struct SaveStack {
    pub(crate) base: KiteBase,
    pub(crate) count: usize,
}

/// The checkout Git reports for the current directory.
#[derive(Clone)]
struct Checkout {
    root: PathBuf,
    /// The checkout's administrative directory, unique to each linked
    /// worktree even when several sit on detached commits.
    git_dir: String,
    /// The directory every worktree of the repository shares, which holds
    /// its config file.
    common_dir: PathBuf,
}

/// Asked once per directory, in one subprocess: every git call needs the
/// root, and most commands need the git directory several times. Keyed on the
/// cwd, so it stays correct when the process changes directories (a windowed
/// land's private checkout, test repositories). `Ok(None)` only outside a
/// repository; a repository Git refuses, such as one owned by another user,
/// is an error that says why.
fn current_checkout() -> Result<Option<Checkout>> {
    static CACHE: Mutex<Option<(PathBuf, Checkout)>> = Mutex::new(None);
    let cwd = std::env::current_dir().context("Failed to resolve current directory")?;
    let mut cached = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((cached_cwd, checkout)) = cached.as_ref()
        && *cached_cwd == cwd
    {
        return Ok(Some(checkout.clone()));
    }
    const PATHS: [&str; 3] = ["--show-toplevel", "--absolute-git-dir", "--git-common-dir"];
    let Some(paths) = rev_parse_paths(&PATHS)? else {
        return Ok(None);
    };
    // One line each, unless a path itself holds a newline; then ask for them
    // one at a time.
    let lines: Vec<&str> = paths.split('\n').collect();
    let [root, git_dir, common_dir] = match lines[..] {
        [root, git_dir, common_dir] => [root, git_dir, common_dir].map(str::to_string),
        _ => {
            let one =
                |path| -> Result<String> { Ok(rev_parse_paths(&[path])?.unwrap_or_default()) };
            [one(PATHS[0])?, one(PATHS[1])?, one(PATHS[2])?]
        }
    };
    if root.is_empty() || git_dir.is_empty() || common_dir.is_empty() {
        anyhow::bail!("Could not identify the current Git worktree.");
    }
    let checkout = Checkout {
        root: PathBuf::from(root),
        git_dir,
        // Git gives this one relative to where it was asked.
        common_dir: cwd.join(common_dir),
    };
    *cached = Some((cwd, checkout.clone()));
    Ok(Some(checkout))
}

/// `git rev-parse` paths from the current directory, without the final
/// newline only: a directory name may end in a space. `Ok(None)` outside a
/// repository. Git's message is matched in English whatever the locale.
fn rev_parse_paths(args: &[&str]) -> Result<Option<String>> {
    let output = Command::new("git")
        .arg("rev-parse")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .context("Failed to run git. Is it installed and on your PATH?")?;
    if !output.status.success() {
        if String::from_utf8_lossy(&output.stderr).contains("not a git repository") {
            return Ok(None);
        }
        return Err(git_failure(&["rev-parse"], &output));
    }
    let mut paths =
        String::from_utf8(output.stdout).context("The repository path must be valid UTF-8")?;
    if paths.ends_with('\n') {
        paths.pop();
    }
    Ok(Some(paths))
}

pub(crate) fn repo_root() -> Result<PathBuf> {
    Ok(checkout()?.root)
}

/// Whether the repository's own config file could hold a key of `section`,
/// which is all `git config --local` reads. Every such key sits under a
/// header that starts `[section`, so a file that never spells one holds none,
/// and finding that out costs no subprocess. An unreadable file is left for
/// Git to answer.
pub(crate) fn local_config_may_hold(section: &str) -> bool {
    let Ok(checkout) = checkout() else {
        return true;
    };
    let Ok(config) = std::fs::read(checkout.common_dir.join("config")) else {
        return true;
    };
    let header = format!("[{section}");
    config
        .windows(header.len())
        .any(|window| window.eq_ignore_ascii_case(header.as_bytes()))
}

/// Whether Git could be leaving files out of this checkout as a sparse one.
/// It reads the directories to keep from one file of its own, and without
/// that file leaves nothing out, so a "no" costs no subprocess.
pub(crate) fn sparse_checkout_may_apply() -> bool {
    let Ok(checkout) = checkout() else {
        return true;
    };
    Path::new(&checkout.git_dir)
        .join("info/sparse-checkout")
        .try_exists()
        .unwrap_or(true)
}

pub(crate) fn is_inside_git_repository() -> Result<bool> {
    Ok(current_checkout()?.is_some())
}

fn checkout() -> Result<Checkout> {
    current_checkout()?.context("Kite must be run inside a Git repository")
}

/// An advisory lock held for one complete Kite command in this worktree.
/// Atomic refs serialize repository-wide marker transitions, while this lock
/// closes the smaller race where a second `kt undo` could otherwise recover a
/// live land owned by the same worktree.
#[derive(Debug)]
pub(crate) struct WorktreeCommandLock(File);

impl Drop for WorktreeCommandLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock_current_worktree() -> Result<WorktreeCommandLock> {
    let lock_path = PathBuf::from(current_worktree_key()?).join("kite-command.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| {
            format!(
                "Could not open Kite's worktree lock at {}",
                lock_path.display()
            )
        })?;
    match file.try_lock() {
        Ok(()) => Ok(WorktreeCommandLock(file)),
        Err(TryLockError::WouldBlock) => anyhow::bail!(
            "Another Kite command is already running in this worktree. Wait for it to finish, then retry."
        ),
        Err(TryLockError::Error(error)) => Err(error).with_context(|| {
            format!(
                "Could not lock Kite's worktree lock at {}",
                lock_path.display()
            )
        }),
    }
}

fn git_command() -> Result<Command> {
    Ok(git_command_in(&repo_root()?))
}

/// Every git subprocess after the checkout is known is built here, so a
/// setting Kite depends on cannot be left off one call.
fn git_command_in(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(dir);
    // `log.showSignature` puts a verification line ahead of every signed
    // commit, even under `--format`, and each log parser would read it as a
    // commit.
    command.args(["-c", "log.showSignature=false"]);
    command
}

pub(crate) fn execute_git(args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy_owned(execute_git_bytes(args)?))
}

/// Git's output exactly as written, for the callers that must tell a path
/// that is not UTF-8 from one that is.
pub(crate) fn execute_git_bytes(args: &[&str]) -> Result<Vec<u8>> {
    run_git(git_command()?, args)
}

/// Like `execute_git`, but started in `dir` rather than the repository root.
/// Git refuses to delete the directory it was started in, so a command that
/// clears untracked files leaves the directory Kite was run from in place.
pub(crate) fn execute_git_from(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy_owned(run_git(
        git_command_in(dir),
        args,
    )?))
}

fn run_git(mut command: Command, args: &[&str]) -> Result<Vec<u8>> {
    let output = command
        .args(args)
        .output()
        .with_context(|| format!("Failed 'git {}'", args.join(" ")))?;

    if !output.status.success() {
        return Err(git_failure(args, &output));
    }

    Ok(output.stdout)
}

/// Git's own explanation, or which command failed when it printed none (as
/// `check-ref-format` does for an invalid name).
fn git_failure(args: &[&str], output: &Output) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    match stderr.trim() {
        "" => anyhow::anyhow!("`git {}` failed ({})", args.join(" "), output.status),
        stderr => git_reported(stderr),
    }
}

const GIT_ERROR: &str = "Git error: ";

/// The error for what Git reported on stderr.
pub(crate) fn git_reported(stderr: &str) -> anyhow::Error {
    anyhow::anyhow!("{GIT_ERROR}{}", stderr.trim())
}

/// Like `execute_git_with`, for a command that can exit zero without having
/// done all of it: what Git printed on stderr comes back on success, where
/// the other runners drop it.
pub(crate) fn execute_git_heeding(args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let output = git_command()?
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .with_context(|| format!("Failed 'git {}'", args.join(" ")))?;

    if !output.status.success() {
        return Err(git_failure(args, &output));
    }

    Ok(String::from_utf8_lossy_owned(output.stderr))
}

/// The lines Git printed for the failed command `failure` came from, for the
/// callers that must tell one refusal from another.
pub(crate) fn git_error_lines(failure: &anyhow::Error) -> Vec<String> {
    let text = failure.root_cause().to_string();
    text.strip_prefix(GIT_ERROR)
        .unwrap_or(&text)
        .lines()
        .map(str::to_string)
        .collect()
}

/// Like `execute_git`, but with extra environment variables and optional
/// stdin, for the ref transactions and index records that are too large or
/// too literal to pass as arguments.
pub(crate) fn execute_git_with(
    args: &[&str],
    envs: &[(&str, &str)],
    stdin_data: Option<&[u8]>,
) -> Result<String> {
    let mut command = git_command()?;
    command
        .args(args)
        .envs(envs.iter().copied())
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command
        .spawn()
        .with_context(|| format!("Failed 'git {}'", args.join(" ")))?;

    // Feed stdin from a scoped thread. Writing a multi-megabyte patch inline
    // and only then waiting would deadlock against any command that fills its
    // stdout or stderr pipe while we are still writing. Scoped so the patch is
    // borrowed rather than copied.
    let output = std::thread::scope(|scope| -> Result<std::process::Output> {
        let writer = stdin_data.map(|data| {
            use std::io::Write;
            let mut stdin = child.stdin.take().expect("stdin should be piped");
            scope.spawn(move || stdin.write_all(data))
        });

        let output = child
            .wait_with_output()
            .with_context(|| format!("Failed 'git {}'", args.join(" ")))?;

        // A failed write almost always means git exited early; its stderr says
        // why, and that beats reporting a broken pipe. Only surface the write
        // error when git itself claims success.
        if let Some(writer) = writer
            && output.status.success()
            && let Ok(Err(error)) = writer.join()
        {
            return Err(error)
                .with_context(|| format!("Failed writing stdin to 'git {}'", args.join(" ")));
        }

        Ok(output)
    })?;

    if !output.status.success() {
        return Err(git_failure(args, &output));
    }

    Ok(String::from_utf8_lossy_owned(output.stdout))
}

/// One entry of `git status --porcelain -z`: its two status codes, and the
/// path exactly as Git holds it.
pub(crate) struct StatusEntry<'a> {
    index: u8,
    worktree: u8,
    pub(crate) path: &'a [u8],
}

impl StatusEntry<'_> {
    /// Whether the index holds a change to it that is ready to commit.
    pub(crate) fn is_staged(&self) -> bool {
        !matches!(self.index, b' ' | b'?')
    }

    pub(crate) fn is_unmerged(&self) -> bool {
        is_conflict(self.index, self.worktree)
    }

    /// Whether `git add -N` marked it. Only a file the index merely intends
    /// to add can show in the working tree as added, or as the new name of a
    /// rename or copy: `mv old new && git add -N new` is listed as ` R`.
    pub(crate) fn is_intent_to_add(&self) -> bool {
        self.index == b' ' && matches!(self.worktree, b'A' | b'R' | b'C')
    }
}

/// The entries of `git status --porcelain -z` output.
pub(crate) fn status_entries(status: &[u8]) -> Vec<StatusEntry<'_>> {
    let mut entries = Vec::new();
    let mut fields = status.split(|&byte| byte == 0);
    while let Some(field) = fields.next() {
        let [index, worktree, b' ', path @ ..] = field else {
            continue;
        };
        // A rename or copy is followed by the path it came from, which is
        // not an entry and must not be read as one.
        if matches!(index, b'R' | b'C') || matches!(worktree, b'R' | b'C') {
            fields.next();
        }
        entries.push(StatusEntry {
            index: *index,
            worktree: *worktree,
            path,
        });
    }
    entries
}

/// Unstages everything, as `git reset` does, and leaves the `marked` paths
/// the way `git add -N` had them. `staged` is what the index holds staged.
/// Without that list the marks go as well: kept blind, every file Kite added
/// would come back as a mark beside them.
pub(crate) fn unstage_keeping_marks(
    marked: &HashSet<&[u8]>,
    staged: Option<&[StagedPath]>,
) -> Result<()> {
    let (Some(staged), false) = (staged, marked.is_empty()) else {
        return execute_git(&["reset", "-q"]).map(|_| ());
    };
    // The other added paths leave the index first. Left in, one inside what
    // `HEAD` holds as a file would stop the reset from putting that file
    // back, and it would stay staged as deleted.
    let unmarked = staged
        .iter()
        .filter(|path| path.added && !marked.contains(path.path.as_slice()))
        .flat_map(|path| [path.path.as_slice(), b"\0"])
        .collect::<Vec<_>>()
        .concat();
    // If they cannot be dropped the marks go as well: leaving nothing staged
    // matters more.
    let keep_marks = unmarked.is_empty()
        || execute_git_with(
            &["update-index", "--force-remove", "-z", "--stdin"],
            &[],
            Some(&unmarked),
        )
        .is_ok();
    // `--intent-to-add` leaves each path the reset drops from the index, by
    // now only the marked ones, as a mark. The working tree is not read, so
    // a mark comes back whatever has become of its file since.
    let reset: &[&str] = if keep_marks {
        &["reset", "-q", "--intent-to-add"]
    } else {
        &["reset", "-q"]
    };
    execute_git(reset).map(|_| ())
}

/// Whether a commit runs the repository's Git hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hooks {
    Run,
    Skip,
}

/// Commits the index. An empty commit is allowed: landing removes one a
/// formatter emptied, and a quicksave only commits once something is staged.
pub(crate) fn commit_git(message: &str, hooks: Hooks) -> Result<()> {
    let mut args = Vec::new();
    if hooks == Hooks::Skip {
        // --no-verify still runs prepare-commit-msg and post-commit.
        args.extend(["-c", "core.hooksPath=/dev/null"]);
    }
    // Stored as previewed: `commit.cleanup=strip` would drop `#` lines, such
    // as a Markdown heading or a line ahead of what then becomes a save subject.
    args.extend([
        "commit",
        "--allow-empty",
        "--cleanup=whitespace",
        "-m",
        message,
    ]);

    let output = git_command()?
        .args(&args)
        .stdin(Stdio::inherit())
        .output()
        .with_context(|| format!("Failed 'git commit -m {}'", message))?;

    if !output.status.success() {
        let rendered_output = compact_command_output(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
        anyhow::bail!("{}", render_commit_failure(message, &rendered_output));
    }

    Ok(())
}

fn compact_command_output(stdout: &str, stderr: &str) -> String {
    let lines: Vec<_> = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    let omitted = lines.len().saturating_sub(MAX_COMMIT_FAILURE_LINES);
    let visible = lines[omitted..].join("\n");
    if omitted > 0 {
        format!("... {omitted} earlier line(s) omitted\n{visible}")
    } else {
        visible
    }
}

fn render_commit_failure(message: &str, details: &str) -> String {
    let details_lower = details.to_ascii_lowercase();
    let summary = if ["hook", "pre-commit", "commit-msg", "pre-push"]
        .iter()
        .any(|marker| details_lower.contains(marker))
    {
        "Git hook blocked the commit"
    } else {
        "Git rejected the commit"
    };

    // Deliberately says nothing about what was left behind: the caller undoes
    // the whole attempt and is the only one that knows the resulting state.
    if details.is_empty() {
        return format!("{} for `{}`.", summary, message);
    }

    format!(
        "{} for `{}`.\n\n{}",
        summary,
        message,
        indent_block(details)
    )
}

fn indent_block(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {}", line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The branch new work starts from: `base`'s default when the repository has
/// a remote (`base_remote`), else `main`, `master`, or the current branch.
pub(crate) fn get_default_branch(base: Option<&str>) -> Result<String> {
    if let Some(base) = base {
        if let Some(branch) = recorded_default_branch(base) {
            return Ok(branch);
        }
        // `git remote add` only records the remote's HEAD from Git 2.48 on,
        // and a fork's own default can differ from its parent's, so ask.
        if base != "origin" {
            let advertised = execute_git(&["ls-remote", "--symref", base, "HEAD"])
                .with_context(|| format!("Could not determine the default branch of {base}"))?;
            return advertised
                .lines()
                .find_map(|line| {
                    line.strip_prefix("ref: refs/heads/")?
                        .strip_suffix("\tHEAD")
                })
                .filter(|branch| !branch.is_empty())
                .map(ToOwned::to_owned)
                .with_context(|| format!("{base} did not report a default branch"));
        }
    }

    for branch in ["main", "master"] {
        if check_ref(&format!("refs/heads/{branch}")).is_some() {
            return Ok(branch.to_string());
        }
    }

    // The branch exists in name only, so nothing can start from it yet.
    if !has_head_commit() {
        anyhow::bail!("No commits yet - save your first files with `kt`, then try again.");
    }
    let current = execute_git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let current = current.trim();
    if !current.is_empty() && current != "HEAD" {
        Ok(current.to_string())
    } else {
        anyhow::bail!(
            "Could not determine a default branch. Expected a remote HEAD, `main`, or `master`."
        )
    }
}

/// Whether a fetch of origin brings every branch, so that a branch with no
/// tracking ref afterwards is known to be absent there. Only the refspec
/// `git clone` writes counts. A narrowed one, as in a single-branch or
/// shallow clone, or a negative one leaves that unknown.
pub(crate) fn origin_fetches_every_branch() -> bool {
    execute_git(&["config", "--get-all", "remote.origin.fetch"]).is_ok_and(|refspecs| {
        refspecs.lines().all(|refspec| !refspec.starts_with('^'))
            && refspecs.lines().any(|refspec| {
                refspec.trim_start_matches('+') == "refs/heads/*:refs/remotes/origin/*"
            })
    })
}

pub(crate) fn recorded_default_branch(remote: &str) -> Option<String> {
    let prefix = format!("refs/remotes/{remote}/");
    let output = execute_git(&["symbolic-ref", "--quiet", &format!("{prefix}HEAD")]).ok()?;
    output
        .trim()
        .strip_prefix(&prefix)
        .filter(|branch| !branch.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn has_head_commit() -> bool {
    check_ref("HEAD").is_some()
}

/// A named branch or a detached commit. Publishing requires the former;
/// saving, landing, and undo support both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Head {
    Branch(String),
    Detached(String),
}

/// How a detached `HEAD` is recorded as a land's target. Ref names cannot
/// contain spaces, so this can never collide with a branch name.
pub(crate) const DETACHED_TARGET: &str = "(detached HEAD)";

impl Head {
    /// Stable kind of target recorded by a land. Deliberately excludes the
    /// commit: a land moves `HEAD`, so the sha is not stable. Detached targets
    /// are paired with `current_worktree_key` to identify the exact checkout.
    pub(crate) fn land_key(&self) -> String {
        match self {
            Head::Branch(branch) => branch.clone(),
            Head::Detached(_) => DETACHED_TARGET.to_string(),
        }
    }

    /// How this position reads in a message. A detached `HEAD` has no name of
    /// its own, so it is described by the commit it sits on.
    pub(crate) fn describe(&self) -> String {
        match self {
            Head::Branch(branch) => format!("`{branch}`"),
            Head::Detached(sha) => format!("the detached HEAD at {}", short_sha(sha)),
        }
    }
}

pub(crate) fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Where `HEAD` points, or an error when it cannot be resolved at all.
///
/// An unborn branch reads as `Head::Branch`: git knows the name, it just has
/// no commit yet, which is exactly what `kt undo` needs to unmake a root save.
pub(crate) fn head_position() -> Result<Head> {
    if let Some(symbolic_ref) = head_symbolic_ref()
        && let Some(branch) = symbolic_ref.strip_prefix("refs/heads/")
        && !branch.is_empty()
    {
        return Ok(Head::Branch(branch.to_string()));
    }

    let sha = execute_git(&["rev-parse", "HEAD"])
        .context("Could not resolve HEAD. Make an initial commit first.")?;
    Ok(Head::Detached(sha.trim().to_string()))
}

/// Whether `commit` has history that no branch, tag, or remote-tracking ref
/// holds, so that moving `HEAD` off it leaves the reflog as the only way back.
/// `refs/kite/*` does not count: it keeps commits from being collected, not
/// findable.
pub(crate) fn has_commits_no_ref_holds(commit: &str) -> Result<bool> {
    let unheld = execute_git(&[
        "rev-list",
        "-n",
        "1",
        commit,
        "--not",
        "--branches",
        "--tags",
        "--remotes",
    ])?;
    Ok(!unheld.trim().is_empty())
}

/// The exact ref to which `HEAD` is symbolic, including Kite's temporary
/// transaction branch. Ordinary callers should use `head_position`; recovery
/// needs the full ref so it can prove HEAD is still on the transaction it owns.
pub(crate) fn head_symbolic_ref() -> Option<String> {
    execute_git(&["symbolic-ref", "--quiet", "HEAD"])
        .ok()
        .map(|output| output.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// The checked-out branch, or an error when `HEAD` is detached.
///
/// Only for the commands that push. `git push` has to be told which remote ref
/// to write and a detached `HEAD` supplies no name, so `kt publish` and `kt pr`
/// need a real branch - and finding that out after a rewrite would leave the
/// user stranded. Everything else uses `head_position` and works detached.
pub(crate) fn branch_to_publish() -> Result<String> {
    match head_position()? {
        Head::Branch(branch) => Ok(branch),
        Head::Detached(sha) => anyhow::bail!(
            "HEAD is detached at {}, so there is no branch to push. Create one with `git switch -c <name>`, then try again.",
            short_sha(&sha)
        ),
    }
}

/// Stable identity for this checkout, including linked worktrees.
///
/// Atomic rollback metadata is repository-wide, so a detached marker needs
/// this extra identity to distinguish one linked worktree from another. Git
/// gives each worktree its own administrative directory even when several
/// point at detached commits.
pub(crate) fn current_worktree_key() -> Result<String> {
    Ok(checkout()?.git_dir)
}

/// Refuses to run `command` during an unfinished Git operation in this
/// worktree.
///
/// A clean index does not mean Git is idle: an interactive rebase, bisect, or
/// no-conflict cherry-pick can all leave `HEAD` detached without any unmerged
/// paths. Kite must not mistake that temporary checkout for an ordinary
/// detached worktree and start its own history rewrite on top of it.
pub(crate) fn ensure_no_git_operation(command: &str) -> Result<()> {
    let git_dir = PathBuf::from(current_worktree_key()?);
    let markers = [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase or am"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_START", "bisect"),
        ("sequencer", "sequenced cherry-pick or revert"),
    ];

    if let Some((_, operation)) = markers
        .into_iter()
        .find(|(path, _)| git_dir.join(path).exists())
    {
        anyhow::bail!(
            "Git has a {operation} in progress. Finish or abort it before running `{command}`."
        );
    }
    Ok(())
}

/// True when the repository is mid-merge, mid-rebase, or otherwise holding
/// unmerged index entries. Git's own message for this is a wall of hints.
pub(crate) fn has_unmerged_paths(status: &str) -> bool {
    status.lines().any(
        |line| matches!(line.as_bytes(), [index, worktree, ..] if is_conflict(*index, *worktree)),
    )
}

/// Whether a status entry's two codes are those of an unresolved conflict.
fn is_conflict(index: u8, worktree: u8) -> bool {
    index == b'U' || worktree == b'U' || (index == worktree && matches!(index, b'A' | b'D'))
}

pub(crate) fn is_save_subject(subject: &str) -> bool {
    subject
        .trim_start()
        .strip_prefix(SAVE_PREFIX)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// True when `ancestor` is reachable from `descendant`, i.e. pushing
/// `descendant` would fast-forward past `ancestor` rather than discard it.
pub(crate) fn is_ancestor(ancestor: &str, descendant: &str) -> bool {
    execute_git(&["merge-base", "--is-ancestor", ancestor, descendant]).is_ok()
}

/// Subjects of the commits `reference` has that `HEAD` does not - exactly
/// what a force-push would drop.
pub(crate) fn subjects_missing_from_head(reference: &str) -> Result<Vec<String>> {
    let output = execute_git(&["log", "--format=%s", &format!("HEAD..{reference}")])?;

    Ok(output
        .lines()
        .map(|subject| match subject.trim() {
            "" => "(no commit message)".to_string(),
            subject => subject.to_string(),
        })
        .collect())
}

/// Where origin has `branch` right now, asked of origin itself. A tracking
/// ref cannot always answer that: a fetch refspec limited to other branches
/// never creates one, and nothing removes one when the branch is deleted on
/// origin. An error means origin could not be asked, never that the branch
/// is absent.
pub(crate) fn origin_branch_tip(branch: &str) -> Result<Option<String>> {
    let branch_ref = format!("refs/heads/{branch}");
    let listed = execute_git(&["ls-remote", "origin", &branch_ref])?;
    // The pattern also matches longer names ending in it, so take the exact ref.
    Ok(listed.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == branch_ref).then(|| sha.to_string())
    }))
}

/// Kite publishes to origin, regardless of other remotes in the repository.
pub(crate) fn has_remote() -> bool {
    remote_exists("origin")
}

fn remote_exists(remote: &str) -> bool {
    execute_git(&["remote", "get-url", remote]).is_ok()
}

/// The remote new work starts from and pull requests target. Kite still
/// publishes to origin, so in a fork this is the parent repository.
pub(crate) fn base_remote() -> Result<String> {
    Ok(configured_base_remote()?.unwrap_or_else(|| "origin".to_string()))
}

/// The base remote when the repository names one: the remote chosen with
/// `gh repo set-default`, else one called `upstream` by fork convention.
pub(crate) fn configured_base_remote() -> Result<Option<String>> {
    if let Some((remote, choice)) = gh_default() {
        // gh records `base` on a chosen remote, but a fork's parent that has
        // no remote of its own is recorded by name on the fork's remote.
        if choice != "base" {
            return remote_for_repository(&remote, &choice).map(Some);
        }
        if remote_exists(&remote) {
            return Ok(Some(remote));
        }
    }
    Ok(remote_exists("upstream").then(|| "upstream".to_string()))
}

/// The remote carrying `gh repo set-default`'s choice, and that choice.
fn gh_default() -> Option<(String, String)> {
    let output = execute_git(&["config", "--get-regexp", r"^remote\..+\.gh-resolved$"]).ok()?;
    output.lines().find_map(|line| {
        let (key, choice) = line.split_once(' ')?;
        let remote = key.strip_prefix("remote.")?.strip_suffix(".gh-resolved")?;
        Some((remote.to_string(), choice.trim().to_string()))
    })
}

/// The remote whose URL points to `repository` (`owner/name`). Without one
/// there is nothing to fetch the chosen repository's branches from.
fn remote_for_repository(recorded_on: &str, repository: &str) -> Result<String> {
    // `name<TAB>url (fetch)` for every remote, with `insteadOf` rewrites
    // applied. A partial clone's line goes on to name its filter: ` [blob:none]`.
    let listed = execute_git(&["remote", "-v"])?;
    let fetch_urls: Vec<(&str, &str)> = listed
        .lines()
        .filter_map(|line| {
            let (remote, url) = line.split_once('\t')?;
            Some((remote, url.rsplit_once(" (fetch)")?.0))
        })
        .collect();
    if let Some((remote, _)) = fetch_urls.iter().find(|(_, url)| {
        split_repository_url(url).is_some_and(|(_, path)| path.eq_ignore_ascii_case(repository))
    }) {
        return Ok(remote.to_string());
    }

    let example = fetch_urls
        .iter()
        .find(|(remote, _)| *remote == recorded_on)
        .and_then(|(_, url)| {
            split_repository_url(url)
                .map(|(host, _)| format!("{}{repository}", without_credentials(host)))
        })
        .unwrap_or_else(|| "<url>".to_string());
    anyhow::bail!(
        "`gh repo set-default` chose `{repository}`, but no remote points to it. Add it with `git remote add upstream {example}`, then try again."
    )
}

/// Splits `https://host/owner/name.git` or `git@host:owner/name.git` into
/// everything before the owner and `owner/name`.
fn split_repository_url(url: &str) -> Option<(&str, &str)> {
    let path = url.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let name = path.rfind('/')?;
    let owner = path[..name].rfind(['/', ':'])? + 1;
    Some((&path[..owner], &path[owner..]))
}

/// Drops the `user:password@` of an `http(s)` URL, where either half can be a
/// token, before the URL is printed. The user of an SSH address is part of the
/// address and no secret.
fn without_credentials(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://")
        && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
    {
        let host_end = rest.find('/').unwrap_or(rest.len());
        if let Some(credentials_end) = rest[..host_end].rfind('@') {
            return format!("{scheme}://{}", &rest[credentials_end + 1..]);
        }
    }
    url.to_string()
}

pub(crate) fn check_ref(ref_name: &str) -> Option<String> {
    execute_git(&["rev-parse", "--verify", ref_name])
        .ok()
        .map(|output| output.trim().to_string())
}

/// A path the next commit will change.
pub(crate) struct StagedPath {
    /// Exactly as Git holds it, which need not be UTF-8.
    pub(crate) path: Vec<u8>,
    /// Not in `HEAD`.
    pub(crate) added: bool,
    /// Newly added as a pointer to another repository's commit. The commit
    /// records which commit that repository is on and none of its files.
    pub(crate) new_gitlink: bool,
}

/// Everything staged, submodule pointers included whatever the user's diff
/// configuration hides.
pub(crate) fn staged_paths() -> Result<Vec<StagedPath>> {
    let staged = execute_git_bytes(&[
        "diff",
        "--cached",
        "--raw",
        "--no-renames",
        "--ignore-submodules=none",
        "-z",
    ])?;
    let mut paths = Vec::new();
    let mut rest = staged.as_slice();
    while let Some(record) = RawRecord::first(rest)? {
        let mut fields = record.change.split(|&byte| byte == b' ');
        let new_mode = fields.nth(1);
        let status = fields.nth(2);
        let added = status == Some(b"A");
        paths.push(StagedPath {
            path: record.path.to_vec(),
            added,
            new_gitlink: added && new_mode == Some(b"160000"),
        });
        rest = record.rest;
    }
    Ok(paths)
}

/// One `:<change>\0<path>\0` record of a `--raw -z` diff.
struct RawRecord<'a> {
    /// `<old mode> <new mode> <old id> <new id> <status>`
    change: &'a [u8],
    path: &'a [u8],
    /// What follows the record: the next one, or whatever ends the list.
    rest: &'a [u8],
}

impl<'a> RawRecord<'a> {
    /// The record `output` starts with, or `None` once the records have ended.
    fn first(output: &'a [u8]) -> Result<Option<Self>> {
        let Some(record) = output.strip_prefix(b":") else {
            return Ok(None);
        };
        let mut fields = record.splitn(3, |&byte| byte == 0);
        match (fields.next(), fields.next(), fields.next()) {
            (Some(change), Some(path), Some(rest)) => Ok(Some(Self { change, path, rest })),
            _ => anyhow::bail!(
                "Unexpected diff record {:?}",
                elided(&String::from_utf8_lossy(record))
            ),
        }
    }
}

/// The empty tree, written to the object store so plumbing can read it.
pub(crate) fn empty_tree() -> Result<String> {
    Ok(execute_git_with(
        &["hash-object", "-w", "-t", "tree", "--stdin"],
        &[],
        Some(b""),
    )?
    .trim()
    .to_string())
}

impl KiteBase {
    /// What the saves are diffed against: the base commit, or the empty tree
    /// when they reach the root. diff-tree --root HEAD would compare only the
    /// final save with its parent, omitting earlier files.
    pub(crate) fn tree_ish(&self) -> Result<String> {
        match self {
            KiteBase::Commit(hash) => Ok(hash.clone()),
            KiteBase::Root => empty_tree(),
        }
    }
}

/// Runs one diff of `from` against `to`, with `format` deciding what the
/// output looks like.
///
/// `--no-renames` lives here rather than at the call sites so it cannot be
/// applied to one and not the other. With rename detection on, `--name-only`
/// reports a rename as the new path alone, and landing would stage that
/// addition while leaving the old file sitting in the landed tree.
fn diff_between(from: &str, to: &str, format: &[&str]) -> Result<Vec<u8>> {
    // core.quotepath=false keeps non-ASCII paths readable in the patch; `-z`
    // makes it moot for the path list.
    let mut args = vec![
        "-c",
        "core.quotepath=false",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        "--no-renames",
    ];
    args.extend(format);
    args.extend([from, to, "--"]);

    execute_git_bytes(&args)
}

/// A path from a diff, exactly as git wrote it. Paths are `String`s all the
/// way to the JSON the model reads, so a name that is not UTF-8 cannot be
/// carried: decoded lossily it would name a file that does not exist, and the
/// land would fail on it only after its plan was accepted.
fn exact_path(path: &[u8]) -> Result<String> {
    String::from_utf8(path.to_vec()).map_err(|_| {
        anyhow::anyhow!(
            "`{}` has a name that is not valid UTF-8, which Kite cannot land. If these saves added it, rename it, save, and land with the default granularity. Otherwise commit this work with Git itself.",
            String::from_utf8_lossy(path)
        )
    })
}

/// What a set of saves changed: the exact paths, and the diff explaining them.
pub(crate) fn saved_changes(base: &KiteBase) -> Result<(Vec<String>, String)> {
    changes_between(&base.tree_ish()?, "HEAD")
}

/// The exact paths that differ between two commits or trees, and the diff
/// explaining them.
///
/// One diff produces both, so they describe the same snapshot: landing stages
/// the paths while the model only reads the patch, and the paths are the half
/// that decides what lands. Its NUL-separated raw records name each file
/// exactly; git otherwise C-quotes any path holding a quote, a backslash, or a
/// newline, and escapes every non-ASCII one.
pub(crate) fn changes_between(from: &str, to: &str) -> Result<(Vec<String>, String)> {
    // Explicit prefixes and colour off keep the patch in the shape the model
    // expects whatever the user's diff configuration says.
    let mut output = diff_between(
        from,
        to,
        &[
            "--raw",
            "-z",
            "-p",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ],
    )?;
    // An empty field separates the records from the patch.
    let mut paths = Vec::new();
    let mut rest = output.as_slice();
    while let Some(record) = RawRecord::first(rest)? {
        paths.push(exact_path(record.path)?);
        rest = record.rest;
    }
    let patch_start = output.len() - rest.strip_prefix(b"\0").unwrap_or(rest).len();
    output.drain(..patch_start);
    // File contents are often not UTF-8, and the model only reads them.
    Ok((paths, String::from_utf8_lossy_owned(output)))
}

fn elided(text: &str) -> &str {
    &text[..text.floor_char_boundary(80)]
}

/// The exact paths that differ between two commits or trees.
pub(crate) fn changed_paths(from: &str, to: &str) -> Result<Vec<String>> {
    diff_between(from, to, &["--name-only", "-z"])?
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(exact_path)
        .collect()
}

/// One `[kite] save` commit, with enough about its size to plan around.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Save {
    pub(crate) commit: String,
    /// Committer time, in seconds since the Unix epoch.
    pub(crate) time: i64,
    pub(crate) files: usize,
    /// Added plus deleted lines; binary files count as none.
    pub(crate) lines: usize,
}

/// The newest `count` first-parent commits, oldest first: the save stack that
/// `kite_save_stack` counted, in the order the saves were made.
pub(crate) fn kite_saves(count: usize) -> Result<Vec<Save>> {
    let output = execute_git(&[
        "log",
        "--first-parent",
        "--reverse",
        "--no-renames",
        "--numstat",
        "--format=%x00%H %ct",
        "-n",
        &count.to_string(),
        "HEAD",
        "--",
    ])?;
    let saves = parse_save_log(&output)?;
    if saves.len() != count {
        anyhow::bail!(
            "Expected {count} saves in history but found {}",
            saves.len()
        );
    }
    Ok(saves)
}

/// Each record is `\0<sha> <time>` followed by numstat lines,
/// `added<TAB>deleted<TAB>path`, where binary files show `-` for both counts.
fn parse_save_log(output: &str) -> Result<Vec<Save>> {
    output
        .split('\0')
        .filter(|record| !record.trim().is_empty())
        .map(|record| {
            let mut lines = record.lines();
            let header = lines.next().unwrap_or_default();
            let (commit, time) = header
                .split_once(' ')
                .with_context(|| format!("Unexpected save log entry {header:?}"))?;
            let time = time
                .trim()
                .parse()
                .with_context(|| format!("Unexpected save time in {header:?}"))?;
            let mut save = Save {
                commit: commit.to_string(),
                time,
                files: 0,
                lines: 0,
            };
            for stat in lines.filter(|line| !line.trim().is_empty()) {
                let mut counts = stat.splitn(3, '\t');
                let added = counts.next().and_then(|count| count.parse::<usize>().ok());
                let deleted = counts.next().and_then(|count| count.parse::<usize>().ok());
                save.files += 1;
                save.lines += added.unwrap_or(0) + deleted.unwrap_or(0);
            }
            Ok(save)
        })
        .collect()
}

/// Best-effort style examples; an unreadable log just means no examples.
pub(crate) fn recent_commit_style_examples(limit: usize) -> Vec<String> {
    let Ok(output) = execute_git(&["log", "--format=%s", "-n", "30"]) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut examples = Vec::new();

    for line in output.lines() {
        let message = line.trim();
        if message.is_empty() || is_save_subject(message) || message.starts_with("Merge ") {
            continue;
        }

        let owned = message.to_string();
        if seen.insert(owned.clone()) {
            examples.push(owned);
        }

        if examples.len() >= limit {
            break;
        }
    }

    examples
}

/// Walks history from `HEAD` in pages until the first non-Kite commit, so
/// huge repositories never pay for a full `git log`. `--first-parent` keeps the
/// walk on the branch's own line of development: without it a merged-in side
/// branch can interleave by commit date and move the base onto an unrelated
/// commit, which would make `kt land` rewrite more history than the user's
/// saves.
pub(crate) fn kite_save_stack() -> Result<Option<SaveStack>> {
    save_stack_in_pages(FIRST_LOG_PAGE_SIZE)
}

/// Fails when `commit` only looks like the first commit of its history: a
/// shallow clone hides the parents of its oldest commits, so `git log` ends
/// there and `<commit>~1` does not resolve, exactly as at a root. Treating
/// that edge as a root would rewrite or unmake history Kite cannot see. The
/// commit object still names its parents, and that is exact where "is this
/// repository shallow" is not: an orphan branch in a shallow clone has a real
/// root.
pub(crate) fn ensure_root_commit(commit: &str) -> Result<()> {
    let object = execute_git(&["cat-file", "commit", commit])?;
    // Headers end at the first blank line; the message below is free text.
    if object
        .lines()
        .take_while(|line| !line.is_empty())
        .any(|line| line.starts_with("parent "))
    {
        anyhow::bail!(
            "The saves here run past the edge of this shallow clone, so Kite cannot see the commit they start from. Run `git fetch --unshallow`, then try again."
        );
    }
    Ok(())
}

/// Each page resumes from the oldest save already read and is twice the size
/// of the one before. Restarting every page at `HEAD` with `--skip` would
/// re-walk all the saves above it, which grows with the square of a tall stack
/// and costs a process per hundred saves.
fn save_stack_in_pages(first_page_size: usize) -> Result<Option<SaveStack>> {
    let mut count = 0;
    let mut page_size = first_page_size;
    let mut oldest_save: Option<String> = None;

    loop {
        let max = page_size.to_string();
        let mut args = vec!["log", "--first-parent", "--format=%H %s", "-n", &max];
        if let Some(hash) = &oldest_save {
            args.extend(["--skip", "1", hash]);
        }
        args.push("--");
        let output = match execute_git(&args) {
            Ok(output) => output,
            // Only an unborn branch means there are no saves; other failures
            // must not read as an empty stack.
            Err(_) if oldest_save.is_none() && !has_head_commit() => return Ok(None),
            Err(error) => return Err(error),
        };

        let mut page_lines = 0;
        let mut last_hash = None;
        for line in output.lines().filter(|line| !line.trim().is_empty()) {
            page_lines += 1;
            let Some((hash, subject)) = line.split_once(' ') else {
                continue;
            };

            if is_save_subject(subject) {
                count += 1;
                last_hash = Some(hash);
            } else if count == 0 {
                return Ok(None);
            } else {
                return Ok(Some(SaveStack {
                    base: KiteBase::Commit(hash.to_string()),
                    count,
                }));
            }
        }

        // Kept across pages: the page that finds the log has run out can be
        // an empty one.
        if let Some(hash) = last_hash {
            oldest_save = Some(hash.to_string());
        }
        if page_lines < page_size {
            break; // the log ran out
        }
        page_size *= 2;
    }

    let Some(oldest_save) = oldest_save else {
        return Ok(None);
    };
    ensure_root_commit(&oldest_save)?;
    Ok(Some(SaveStack {
        base: KiteBase::Root,
        count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        TempDir, acquire_cwd_lock, git, init_repo, with_repo_cwd, write_file,
    };

    #[test]
    fn compact_command_output_keeps_last_lines_and_truncates_noise() {
        let stderr = (1..=14)
            .map(|line| format!("stderr line {}", line))
            .collect::<Vec<_>>()
            .join("\n");

        let compacted = compact_command_output("", &stderr);

        assert!(compacted.contains("... 2 earlier line(s) omitted"));
        assert!(compacted.contains("stderr line 14"));
        assert!(!compacted.contains("stderr line 1\n"));
    }

    #[test]
    fn render_commit_failure_marks_hook_rejections() {
        let rendered = render_commit_failure(
            "feat(cli): tighten hooks",
            "pre-commit: cargo fmt --check failed",
        );

        assert!(rendered.contains("Git hook blocked the commit"));
        assert!(rendered.contains("  pre-commit: cargo fmt --check failed"));
        // The caller undoes the attempt, so this must not claim otherwise.
        assert!(!rendered.contains("left in place"));
    }

    /// The path a rename came from is its own field, and one that looks
    /// like an entry must not be taken for a conflict or a staged change.
    #[test]
    fn status_entries_skip_the_path_a_rename_came_from() {
        let status = b" M edited.rs\0R  new.rs\0UU old.rs\0 R moved.rs\0M  was.rs\0?? scratch.rs\0";
        let entries = status_entries(status);

        let paths: Vec<_> = entries.iter().map(|entry| entry.path).collect();
        assert_eq!(
            paths,
            [&b"edited.rs"[..], b"new.rs", b"moved.rs", b"scratch.rs"]
        );
        assert!(!entries.iter().any(StatusEntry::is_unmerged));
        let staged: Vec<_> = entries.iter().map(StatusEntry::is_staged).collect();
        assert_eq!(staged, [false, true, false, false]);
    }

    #[test]
    fn status_entries_tell_marks_conflicts_and_staged_changes_apart() {
        let codes = |status: &[u8]| {
            let entry = &status_entries(status)[0];
            (
                entry.is_staged(),
                entry.is_unmerged(),
                entry.is_intent_to_add(),
            )
        };
        assert_eq!(codes(b" A marked.rs\0"), (false, false, true));
        assert_eq!(codes(b" R moved.rs\0old.rs\0"), (false, false, true));
        assert_eq!(codes(b" D gone.rs\0"), (false, false, false));
        assert_eq!(codes(b"A  added.rs\0"), (true, false, false));
        assert_eq!(codes(b"MM both.rs\0"), (true, false, false));
        assert_eq!(codes(b"?? scratch.rs\0"), (false, false, false));
        assert_eq!(codes(b"AA theirs.rs\0"), (true, true, false));
        assert_eq!(codes(b"DU ours.rs\0"), (true, true, false));
    }

    #[test]
    fn unstaging_without_the_staged_list_leaves_no_file_marked() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        std::fs::write(repo.path.join("marked.txt"), "marked\n").unwrap();
        std::fs::write(repo.path.join("loose.txt"), "loose\n").unwrap();
        git(&repo.path, &["add", "-N", "marked.txt"]);
        git(&repo.path, &["add", "-A"]);

        let marked = HashSet::from([b"marked.txt".as_slice()]);
        with_repo_cwd(&repo.path, || unstage_keeping_marks(&marked, None)).unwrap();

        assert_eq!(
            git(&repo.path, &["status", "--porcelain"]),
            "?? loose.txt\n?? marked.txt\n"
        );
    }

    /// A land skips its check for files a stash took out of a sparse checkout
    /// on a "no", so a "no" where Git does leave files out would let it stage
    /// them as deleted.
    #[test]
    fn a_sparse_checkout_may_apply_only_in_the_worktree_that_set_one() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let linked = TempDir::new("kite-linked-sparse");
        let checkout = linked.path.join("checkout");
        git(
            &repo.path,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                checkout.to_str().unwrap(),
            ],
        );
        let may_apply = |from: &std::path::Path| with_repo_cwd(from, sparse_checkout_may_apply);
        assert!(!may_apply(&repo.path));
        assert!(!may_apply(&checkout));

        git(&checkout, &["sparse-checkout", "set", "--cone", "kept"]);
        assert!(may_apply(&checkout));
        assert!(!may_apply(&repo.path));

        git(
            &repo.path,
            &["sparse-checkout", "set", "--no-cone", "/kept/"],
        );
        assert!(may_apply(&repo.path));
    }

    /// The legacy marker lookup skips Git on a "no", so a "no" for a file
    /// that holds a key would hide an unfinished land.
    #[test]
    fn local_config_may_hold_a_section_once_its_header_is_written() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let may_hold =
            |from: &std::path::Path| with_repo_cwd(from, || local_config_may_hold("kite"));
        assert!(!may_hold(&repo.path));

        // However the header is spelled, Git reads the key the same way.
        let config = repo.path.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("  [KITE \"preland\"]\n\tbranch = main\n");
        std::fs::write(&config, text).unwrap();
        assert_eq!(
            git(&repo.path, &["config", "--local", "kite.preland.branch"]),
            "main\n"
        );

        // One file for the whole repository, wherever it is asked from.
        std::fs::create_dir_all(repo.path.join("deep/er")).unwrap();
        let linked = TempDir::new("kite-linked-config");
        let checkout = linked.path.join("checkout");
        git(
            &repo.path,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                checkout.to_str().unwrap(),
            ],
        );
        for from in [&repo.path, &repo.path.join("deep/er"), &checkout] {
            assert!(may_hold(from), "{}", from.display());
        }
    }

    #[test]
    fn worktree_command_lock_rejects_a_second_live_command() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        let first = with_repo_cwd(&repo.path, lock_current_worktree)
            .expect("first command should acquire the worktree lock");
        let error = with_repo_cwd(&repo.path, lock_current_worktree)
            .expect_err("a second live command must be rejected");
        assert!(format!("{error:#}").contains("Another Kite command"));

        drop(first);
        with_repo_cwd(&repo.path, lock_current_worktree)
            .expect("the lock should be released when the command exits");
    }

    #[test]
    fn head_position_names_a_branch_and_reports_a_detached_commit() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let branch = git(&repo.path, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string();
        let sha = git(&repo.path, &["rev-parse", "HEAD"]).trim().to_string();

        assert_eq!(
            with_repo_cwd(&repo.path, head_position).expect("HEAD should resolve"),
            Head::Branch(branch.clone())
        );
        assert_eq!(
            with_repo_cwd(&repo.path, branch_to_publish).expect("a branch should be publishable"),
            branch
        );

        git(&repo.path, &["checkout", "-q", "--detach"]);

        assert_eq!(
            with_repo_cwd(&repo.path, head_position).expect("a detached HEAD should resolve"),
            Head::Detached(sha.clone())
        );

        // Nothing to name in a `git push`, and the message has to say which
        // commit the user is sitting on to be worth anything.
        let err = with_repo_cwd(&repo.path, branch_to_publish)
            .expect_err("a detached HEAD has no branch to push");
        let rendered = format!("{err:#}");
        assert!(rendered.contains(&short_sha(&sha)));
        assert!(rendered.contains("git switch -c"));
    }

    /// Git knows the branch name before the first commit exists, and `kt undo`
    /// relies on that to make a branch unborn again after a root save.
    #[test]
    fn head_position_reads_an_unborn_branch_as_a_branch() {
        let _lock = acquire_cwd_lock();
        let repo = crate::test_support::TempDir::new("kite-test-unborn");
        crate::test_support::init_isolated_repo(&repo.path);

        let expected = git(&repo.path, &["symbolic-ref", "--short", "HEAD"])
            .trim()
            .to_string();

        assert_eq!(
            with_repo_cwd(&repo.path, head_position).expect("an unborn HEAD should resolve"),
            Head::Branch(expected)
        );
    }

    #[test]
    fn a_detached_land_key_cannot_be_mistaken_for_a_branch() {
        assert_eq!(Head::Branch("feat/x".to_string()).land_key(), "feat/x");
        assert_eq!(
            Head::Detached("0123456789abcdef".to_string()).land_key(),
            DETACHED_TARGET
        );
        // Ref names cannot contain spaces, which is the whole reason this marker
        // is safe to store in the same config key as a branch name.
        assert!(DETACHED_TARGET.contains(' '));
    }

    fn base_of(repo: &std::path::Path) -> KiteBase {
        KiteBase::Commit(git(repo, &["rev-parse", "HEAD~1"]).trim().to_string())
    }

    /// The flag the whole file-level design rests on. With rename detection
    /// on, `--name-only` reports only the new path, landing would never stage
    /// the deletion, and the old file would survive into the landed tree.
    #[test]
    fn saved_changes_lists_both_paths_of_a_rename() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        write_file(&repo.path, "old.txt", "one\ntwo\nthree\nfour\nfive\n");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-m", "chore: add old"]);

        git(&repo.path, &["mv", "old.txt", "new.txt"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);

        let (paths, diff) =
            with_repo_cwd(&repo.path, || saved_changes(&base_of(&repo.path))).expect("diff");

        assert_eq!(paths, ["new.txt", "old.txt"]);
        assert!(!diff.contains("rename from"), "{diff}");
    }

    #[test]
    fn saved_changes_reads_a_root_commit() {
        let _lock = acquire_cwd_lock();
        let repo = crate::test_support::init_root_kite_repo();

        let (paths, diff) =
            with_repo_cwd(&repo.path, || saved_changes(&KiteBase::Root)).expect("diff");

        assert_eq!(paths, ["tracked.txt"]);
        assert!(diff.contains("diff --git a/tracked.txt b/tracked.txt"));
    }

    /// Paths are `String`s all the way to the JSON the model reads, so a name
    /// that is not UTF-8 cannot be staged exactly. Decoded lossily it names a
    /// file that does not exist, and the land fails after its plan with advice
    /// that cannot help.
    #[test]
    fn changed_paths_that_are_not_utf8_are_refused_by_name() {
        use std::io::Write;

        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base = git(&repo.path, &["rev-parse", "HEAD"]);
        let blob = git(&repo.path, &["rev-parse", "HEAD:tracked.txt"]);
        // Written straight into the index, then committed without a checkout:
        // some filesystems refuse to hold such a name at all.
        let mut entry = format!("100644 {}\t", blob.trim()).into_bytes();
        entry.extend(b"caf\xe9.txt\0");
        let mut update_index = Command::new("git")
            .args(["update-index", "-z", "--index-info"])
            .current_dir(&repo.path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        update_index
            .stdin
            .take()
            .unwrap()
            .write_all(&entry)
            .unwrap();
        assert!(update_index.wait().unwrap().success());
        let tree = git(&repo.path, &["write-tree"]);
        let save = git(
            &repo.path,
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                base.trim(),
                "-m",
                "[kite] save 12:00:00",
            ],
        );

        for error in [
            with_repo_cwd(&repo.path, || changes_between(base.trim(), save.trim())).err(),
            with_repo_cwd(&repo.path, || changed_paths(base.trim(), save.trim())).err(),
        ] {
            let rendered = format!("{:#}", error.expect("the path cannot be carried exactly"));
            assert!(rendered.contains("not valid UTF-8"), "{rendered}");
            assert!(rendered.contains("caf\u{fffd}.txt"), "{rendered}");
        }
    }

    #[test]
    fn saved_changes_includes_every_file_across_an_initial_save_stack() {
        let _lock = acquire_cwd_lock();
        let repo = crate::test_support::init_root_kite_repo();
        write_file(&repo.path, "second.txt", "second save\n");
        git(&repo.path, &["add", "second.txt"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:01"]);

        let stack = with_repo_cwd(&repo.path, kite_save_stack).unwrap().unwrap();
        assert_eq!(stack.base, KiteBase::Root);
        let (paths, diff) = with_repo_cwd(&repo.path, || saved_changes(&stack.base)).unwrap();

        assert_eq!(paths, ["second.txt", "tracked.txt"]);
        assert!(
            diff.contains("+base"),
            "the first save must be included: {diff}"
        );
        assert!(diff.contains("+second save"));
    }

    #[test]
    fn a_similar_human_subject_is_not_a_kite_save() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(
            &repo.path,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "[kite] saver: preserve my commit",
            ],
        );

        assert!(
            with_repo_cwd(&repo.path, kite_save_stack)
                .unwrap()
                .is_none()
        );
        assert!(!is_save_subject("[kite] saver: preserve my commit"));
        assert!(is_save_subject("[kite] save 12:00:00"));
    }

    #[test]
    fn base_remote_prefers_the_gh_default_then_upstream_then_origin() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base = || {
            with_repo_cwd(&repo.path, || {
                (configured_base_remote().unwrap(), base_remote().unwrap())
            })
        };

        git(&repo.path, &["remote", "add", "origin", "../fork.git"]);
        assert_eq!(base(), (None, "origin".to_string()));

        git(&repo.path, &["remote", "add", "upstream", "../parent.git"]);
        assert_eq!(
            base(),
            (Some("upstream".to_string()), "upstream".to_string())
        );

        git(&repo.path, &["config", "remote.origin.gh-resolved", "base"]);
        assert_eq!(base(), (Some("origin".to_string()), "origin".to_string()));
    }

    /// `gh repo set-default owner/name` on a fork whose parent has no remote
    /// records the name on the fork's remote instead of `base`.
    #[test]
    fn a_gh_default_named_by_repository_resolves_to_its_remote() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(
            &repo.path,
            &["remote", "add", "origin", "git@example.com:me/repo.git"],
        );
        git(
            &repo.path,
            &["config", "remote.origin.gh-resolved", "Acme/Repo"],
        );

        let error = with_repo_cwd(&repo.path, configured_base_remote)
            .expect_err("a chosen repository without a remote cannot be fetched");
        assert!(
            format!("{error:#}").contains("git remote add upstream git@example.com:Acme/Repo"),
            "{error:#}"
        );

        git(
            &repo.path,
            &[
                "remote",
                "add",
                "parent",
                "https://example.com/acme/repo.git",
            ],
        );
        // A partial clone is listed as `url (fetch) [blob:none]`.
        git(&repo.path, &["config", "remote.parent.promisor", "true"]);
        git(
            &repo.path,
            &["config", "remote.parent.partialclonefilter", "blob:none"],
        );
        assert_eq!(
            with_repo_cwd(&repo.path, configured_base_remote).unwrap(),
            Some("parent".to_string())
        );
    }

    /// Stderr ends up in CI logs and agent transcripts, and a token can sit in
    /// either half of a URL's credentials.
    #[test]
    fn the_suggested_remote_url_leaves_out_credentials() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(
            &repo.path,
            &[
                "remote",
                "add",
                "origin",
                "https://alice:token@example.com/me/repo.git",
            ],
        );
        git(
            &repo.path,
            &["config", "remote.origin.gh-resolved", "Acme/Repo"],
        );

        let error = with_repo_cwd(&repo.path, configured_base_remote)
            .expect_err("a chosen repository without a remote cannot be fetched");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("git remote add upstream https://example.com/Acme/Repo"),
            "{rendered}"
        );
        assert!(!rendered.contains("token"), "{rendered}");
    }

    #[test]
    fn missing_remote_history_is_an_error_instead_of_permission_to_discard_it() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        assert!(with_repo_cwd(&repo.path, || subjects_missing_from_head("missing-ref")).is_err());
    }

    #[test]
    fn remote_commits_without_messages_still_require_review() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(
            &repo.path,
            &["commit", "--allow-empty", "--allow-empty-message", "-m", ""],
        );
        let remote = git(&repo.path, &["rev-parse", "HEAD"]);
        git(&repo.path, &["reset", "--hard", "HEAD~"]);

        let missing =
            with_repo_cwd(&repo.path, || subjects_missing_from_head(remote.trim())).unwrap();

        assert_eq!(missing, ["(no commit message)"]);
    }

    #[test]
    fn saved_changes_omits_a_file_added_and_deleted_across_saves() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base = KiteBase::Commit(git(&repo.path, &["rev-parse", "HEAD"]).trim().to_string());

        write_file(&repo.path, "scratch.txt", "temporary\n");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);

        std::fs::remove_file(repo.path.join("scratch.txt")).expect("file should be removed");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:01"]);

        let (paths, diff) = with_repo_cwd(&repo.path, || saved_changes(&base)).expect("diff");

        assert!(paths.is_empty(), "{paths:?}");
        assert!(diff.is_empty(), "{diff}");
    }

    /// Users of difftastic and friends have `diff.external` set globally.
    /// Without `--no-ext-diff` the model would be handed that tool's output
    /// instead of a diff.
    #[test]
    fn saved_changes_ignores_a_configured_external_differ() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(&repo.path, &["config", "diff.external", "/bin/echo"]);

        write_file(&repo.path, "tracked.txt", "changed\n");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);

        let (paths, diff) =
            with_repo_cwd(&repo.path, || saved_changes(&base_of(&repo.path))).expect("diff");

        assert_eq!(paths, ["tracked.txt"]);
        assert!(
            diff.starts_with("diff --git a/tracked.txt b/tracked.txt"),
            "{diff}"
        );
        assert!(diff.contains("+changed"), "{diff}");
    }

    #[test]
    fn saved_changes_includes_submodules_hidden_by_diff_configuration() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let first = git(&repo.path, &["rev-parse", "HEAD"]);
        git(
            &repo.path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                first.trim(),
                "submodule",
            ],
        );
        git(&repo.path, &["commit", "-m", "chore: add submodule"]);
        let base = git(&repo.path, &["rev-parse", "HEAD"]);
        git(
            &repo.path,
            &[
                "update-index",
                "--cacheinfo",
                "160000",
                base.trim(),
                "submodule",
            ],
        );
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);
        git(&repo.path, &["config", "diff.ignoreSubmodules", "all"]);

        let (paths, diff) = with_repo_cwd(&repo.path, || {
            saved_changes(&KiteBase::Commit(base.trim().to_string()))
        })
        .unwrap();

        assert_eq!(paths, ["submodule"]);
        assert!(diff.contains("Subproject commit"));
    }

    #[test]
    fn saved_changes_does_not_run_text_conversion_filters() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        git(&repo.path, &["config", "diff.test.textconv", "/bin/echo"]);
        write_file(&repo.path, ".gitattributes", "*.txt diff=test\n");
        write_file(&repo.path, "tracked.txt", "saved text\n");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);

        let (_, diff) = with_repo_cwd(&repo.path, || saved_changes(&base_of(&repo.path))).unwrap();

        assert!(
            diff.contains("+saved text"),
            "the model must see the actual saved contents: {diff}"
        );
    }

    #[test]
    fn kite_save_stack_counts_contiguous_saves_above_base() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base_sha = git(&repo.path, &["rev-parse", "HEAD"]);

        write_file(&repo.path, "tracked.txt", "first\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);

        write_file(&repo.path, "tracked.txt", "second\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:01"]);

        let stack = with_repo_cwd(&repo.path, kite_save_stack)
            .expect("stack should resolve")
            .expect("saves should be found");

        assert_eq!(stack.count, 2);
        assert_eq!(stack.base, KiteBase::Commit(base_sha.trim().to_string()));
    }

    /// `log.showSignature` prints a verification line ahead of every signed
    /// commit, even under `--format`. Read as a commit, it hides the saves.
    #[test]
    #[cfg(unix)]
    fn signed_saves_are_found_when_the_log_shows_signatures() {
        use std::os::unix::fs::PermissionsExt;

        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base = git(&repo.path, &["rev-parse", "HEAD"]);
        // Stands in for gpg: signs and verifies anything, with no keyring.
        let gpg = repo.path.join(".git/fake-gpg");
        std::fs::write(
            &gpg,
            r#"#!/bin/sh
case "$*" in
  *--verify*) echo "fake-gpg: Good signature" >&2; echo "[GNUPG:] GOODSIG 0000000000000000 Kite Test" ;;
  *) cat >/dev/null; echo "[GNUPG:] SIG_CREATED D" >&2; printf -- '-----BEGIN PGP SIGNATURE-----\n\nZmFrZQ==\n-----END PGP SIGNATURE-----\n' ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gpg, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &repo.path,
            &["config", "gpg.program", gpg.to_str().unwrap()],
        );
        git(&repo.path, &["config", "commit.gpgsign", "true"]);
        git(&repo.path, &["config", "log.showSignature", "true"]);
        write_file(&repo.path, "tracked.txt", "signed work\n");
        git(&repo.path, &["commit", "-qam", "[kite] save 12:00:00"]);
        assert!(
            git(&repo.path, &["log", "-1", "--format=%H"]).starts_with("fake-gpg"),
            "the stand-in should put a signature line in the user's own log"
        );

        let stack = with_repo_cwd(&repo.path, kite_save_stack)
            .expect("stack should resolve")
            .expect("the signed save should be found");

        assert_eq!(stack.count, 1);
        assert_eq!(stack.base, KiteBase::Commit(base.trim().to_string()));
    }

    #[test]
    fn save_stack_pages_resume_without_recounting_saves() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let base_sha = git(&repo.path, &["rev-parse", "HEAD"]);
        for save in 0..5 {
            git(
                &repo.path,
                &[
                    "commit",
                    "--allow-empty",
                    "-m",
                    &format!("[kite] save {save}"),
                ],
            );
        }

        // Pages of 1, 2 and 4 cross two resumptions before reaching the base.
        let stack = with_repo_cwd(&repo.path, || save_stack_in_pages(1))
            .unwrap()
            .unwrap();
        assert_eq!(stack.count, 5);
        assert_eq!(stack.base, KiteBase::Commit(base_sha.trim().to_string()));

        // A stack down to the root fills its pages exactly, so the last page
        // resumes from the root commit and finds nothing past it.
        let root = TempDir::new("kite-root-saves");
        crate::test_support::init_isolated_repo(&root.path);
        for save in 0..3 {
            git(
                &root.path,
                &[
                    "commit",
                    "--allow-empty",
                    "-m",
                    &format!("[kite] save {save}"),
                ],
            );
        }
        let stack = with_repo_cwd(&root.path, || save_stack_in_pages(1))
            .unwrap()
            .unwrap();
        assert_eq!(stack.count, 3);
        assert_eq!(stack.base, KiteBase::Root);
    }

    #[test]
    fn kite_save_stack_is_none_without_saves_on_top() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        let stack = with_repo_cwd(&repo.path, kite_save_stack).expect("stack should resolve");
        assert!(stack.is_none());
    }

    #[test]
    fn recent_commit_style_examples_skip_kite_saves_and_deduplicate() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();

        write_file(&repo.path, "tracked.txt", "first\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "fix(cli): tighten landing"]);

        write_file(&repo.path, "tracked.txt", "second\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "[kite] save 12:00:00"]);

        write_file(&repo.path, "tracked.txt", "third\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "fix(cli): tighten landing"]);

        write_file(&repo.path, "tracked.txt", "fourth\n");
        git(&repo.path, &["add", "tracked.txt"]);
        git(&repo.path, &["commit", "-m", "docs: refresh usage"]);

        let examples = with_repo_cwd(&repo.path, || recent_commit_style_examples(6));

        assert_eq!(
            examples,
            vec![
                "docs: refresh usage".to_string(),
                "fix(cli): tighten landing".to_string(),
                "chore: initial".to_string()
            ]
        );
    }
}
