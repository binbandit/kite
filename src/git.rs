use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Mutex, PoisonError},
};

pub(crate) const SAVE_PREFIX: &str = "[kite] save";
pub(crate) const DETACHED_TARGET: &str = "(detached HEAD)";
/// Feedback and ideas kept at the repository root for agents. It is not part of the work unless Git tracks it.
pub(crate) const LIST_FILE: &str = "LIST.md";
/// The brackets make Git match that one path. Spelled plainly, it would match everything in a folder of that name too.
pub(crate) const ALL_BUT_LIST: [&str; 3] = ["--", ":/", ":(top,exclude,glob)LIST.m[d]"];
const DIFF_BASE: &str = "-c core.quotepath=false diff --no-ext-diff --no-textconv --ignore-submodules=none --no-renames";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KiteBase {
    Root,
    Commit(String),
}
impl KiteBase {
    pub(crate) fn tree_ish(&self) -> Result<String> {
        match self {
            Self::Commit(h) => Ok(h.clone()),
            Self::Root => empty_tree(),
        }
    }
}

pub(crate) struct StagedPath {
    pub(crate) path: Vec<u8>,
    pub(crate) added: bool,
    pub(crate) is_gitlink: bool,
}
pub(crate) type RawRecord<'a> = (&'a [u8], &'a [u8], &'a [u8]);
pub(crate) struct Save {
    pub(crate) commit: String,
    pub(crate) time: i64,
    pub(crate) files: usize,
    pub(crate) lines: usize,
}
pub(crate) type StatusEntry<'a> = (u8, u8, &'a [u8]);
type Checkout = (PathBuf, String, PathBuf);

fn current_checkout() -> Result<Option<Checkout>> {
    static CACHE: Mutex<Option<(PathBuf, Checkout)>> = Mutex::new(None);
    let cwd = std::env::current_dir().context("Failed to resolve current directory")?;
    let mut cached = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((c, co)) = cached.as_ref()
        && *c == cwd
    {
        return Ok(Some(co.clone()));
    }
    let ask = |flags: &[&str]| -> Result<Option<String>> {
        let miss = "Failed to run git. Is it installed and on your PATH?";
        let mut c = Command::new("git");
        let o = c
            .arg("rev-parse")
            .args(flags)
            .env("LC_ALL", "C")
            .output()
            .context(miss)?;
        if !o.status.success() {
            if String::from_utf8_lossy(&o.stderr).contains("not a git repository") {
                return Ok(None);
            }
            return Err(fail("rev-parse", flags, &o));
        }
        let s = String::from_utf8(o.stdout).context("The repository path must be valid UTF-8")?;
        Ok(Some(s.strip_suffix('\n').unwrap_or(&s).into()))
    };
    const F: [&str; 3] = ["--show-toplevel", "--absolute-git-dir", "--git-common-dir"];
    let Some(paths) = ask(&F)? else {
        return Ok(None);
    };
    let [root, dir, common] = match paths.split('\n').collect::<Vec<_>>()[..] {
        [a, b, c] => [a, b, c].map(str::to_string),
        _ => [
            ask(&[F[0]])?.unwrap_or_default(),
            ask(&[F[1]])?.unwrap_or_default(),
            ask(&[F[2]])?.unwrap_or_default(),
        ],
    };
    let ok = !root.is_empty() && !dir.is_empty() && !common.is_empty();
    ensure!(ok, "Could not identify the current Git worktree.");
    let co = (PathBuf::from(root), dir, cwd.join(common));
    *cached = Some((cwd, co.clone()));
    Ok(Some(co))
}
fn checkout() -> Result<Checkout> {
    current_checkout()?.context("Kite must be run inside a Git repository")
}
pub(crate) fn repo_root() -> Result<PathBuf> {
    Ok(checkout()?.0)
}
pub(crate) fn is_inside_git_repository() -> Result<bool> {
    Ok(current_checkout()?.is_some())
}
pub(crate) fn current_worktree_key() -> Result<String> {
    Ok(checkout()?.1)
}
pub(crate) fn local_config_may_hold(section: &str) -> bool {
    let Ok((_, _, common)) = checkout() else {
        return true;
    };
    let Ok(cfg) = std::fs::read(common.join("config")) else {
        return true;
    };
    let hdr = format!("[{section}");
    cfg.windows(hdr.len())
        .any(|w| w.eq_ignore_ascii_case(hdr.as_bytes()))
}
pub(crate) fn sparse_checkout_may_apply() -> bool {
    let Ok((_, d, _)) = checkout() else {
        return true;
    };
    Path::new(&d)
        .join("info/sparse-checkout")
        .try_exists()
        .unwrap_or(true)
}
pub(crate) fn lock_current_worktree() -> Result<File> {
    let p = PathBuf::from(current_worktree_key()?).join("kite-command.lock");
    let mut opt = OpenOptions::new();
    opt.read(true).write(true).create(true).truncate(false);
    let f = opt
        .open(&p)
        .with_context(|| format!("Could not open Kite's worktree lock at {}", p.display()))?;
    let busy = "Another Kite command is already running in this worktree. Wait for it to finish, then retry.";
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(TryLockError::WouldBlock) => bail!("{busy}"),
        Err(TryLockError::Error(e)) => Err(e)
            .with_context(|| format!("Could not lock Kite's worktree lock at {}", p.display())),
    }
}
fn fmt_cmd(cmd: &str, args: &[&str]) -> String {
    if args.is_empty() {
        format!("git {cmd}")
    } else {
        format!("git {cmd} {}", args.join(" "))
    }
}
pub(crate) fn exec(
    dir: Option<&Path>,
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    input: Option<&[u8]>,
    tty: bool,
) -> Result<Output> {
    let dir = dir.map_or_else(repo_root, |d| Ok(d.to_path_buf()))?;
    let label = || fmt_cmd(cmd, args);
    let stdin = match (input.is_some(), tty) {
        (true, _) => Stdio::piped(),
        (_, true) => Stdio::inherit(),
        _ => Stdio::null(),
    };
    let mut c = Command::new("git");
    c.current_dir(dir).args(["-c", "log.showSignature=false"]);
    c.args(cmd.split_whitespace())
        .args(args)
        .envs(envs.iter().copied());
    c.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(stdin);
    let mut child = c.spawn().with_context(|| format!("Failed '{}'", label()))?;
    std::thread::scope(|s| {
        let w = input.map(|data| {
            let mut pipe = child.stdin.take().unwrap();
            s.spawn(move || std::io::Write::write_all(&mut pipe, data))
        });
        let out = child
            .wait_with_output()
            .with_context(|| format!("Failed '{}'", label()))?;
        if let Some(w) = w
            && out.status.success()
            && let Ok(Err(e)) = w.join()
        {
            return Err(e).with_context(|| format!("Failed writing stdin to '{}'", label()));
        }
        Ok(out)
    })
}
fn fail(cmd: &str, args: &[&str], o: &Output) -> anyhow::Error {
    match String::from_utf8_lossy(&o.stderr).trim() {
        "" => anyhow!("`{}` failed ({})", fmt_cmd(cmd, args), o.status),
        s => anyhow!("Git error: {s}"),
    }
}
fn out_bytes(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    data: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let o = exec(None, cmd, args, envs, data, false)?;
    if !o.status.success() {
        return Err(fail(cmd, args, &o));
    }
    Ok(o.stdout)
}
pub(crate) fn bytes(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    out_bytes(cmd, args, &[], None)
}
pub(crate) fn run(cmd: &str, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy_owned(bytes(cmd, args)?))
}
pub(crate) fn ok(cmd: &str, args: &[&str]) -> Result<()> {
    bytes(cmd, args).map(|_| ())
}
pub(crate) fn trim(cmd: &str, args: &[&str]) -> Result<String> {
    Ok(run(cmd, args)?.trim().into())
}
pub(crate) fn stdin(cmd: &str, data: &[u8]) -> Result<String> {
    with(cmd, &[], &[], Some(data))
}
pub(crate) fn with(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    data: Option<&[u8]>,
) -> Result<String> {
    Ok(String::from_utf8_lossy_owned(out_bytes(
        cmd, args, envs, data,
    )?))
}
pub(crate) fn nul(cmd: &str, args: &[&str]) -> Result<Vec<String>> {
    let raw = run(cmd, args)?;
    Ok(raw
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}
pub(crate) fn is_staged(e: &StatusEntry<'_>) -> bool {
    !matches!(e.0, b' ' | b'?')
}
pub(crate) fn is_intent_to_add(e: &StatusEntry<'_>) -> bool {
    e.0 == b' ' && matches!(e.1, b'A' | b'R' | b'C')
}
/// The changes in `git status --porcelain -z`, and whether an untracked `LIST.md` was left out of them.
pub(crate) fn status_entries(status: &[u8]) -> (Vec<StatusEntry<'_>>, bool) {
    let (mut out, mut has_list) = (Vec::new(), false);
    let mut fields = status.split(|&b| b == 0);
    while let Some(f) = fields.next() {
        let &[i, w, b' ', ref path @ ..] = f else {
            continue;
        };
        if matches!(i, b'R' | b'C') || matches!(w, b'R' | b'C') {
            fields.next();
        }
        if (i, w, path) == (b'?', b'?', LIST_FILE.as_bytes()) {
            has_list = true;
        } else {
            out.push((i, w, path));
        }
    }
    (out, has_list)
}
pub(crate) fn is_clean() -> Result<bool> {
    Ok(status_entries(&bytes("status --porcelain -z", &[])?)
        .0
        .is_empty())
}
pub(crate) fn unstage_keeping_marks(
    marked: &HashSet<&[u8]>,
    staged: Option<&[StagedPath]>,
) -> Result<()> {
    let (Some(staged), false) = (staged, marked.is_empty()) else {
        return ok("reset -q", &[]);
    };
    let unmarked: Vec<u8> = staged
        .iter()
        .filter(|s| s.added && !marked.contains(s.path.as_slice()))
        .flat_map(|s| s.path.iter().copied().chain([0]))
        .collect();
    let keep =
        unmarked.is_empty() || stdin("update-index --force-remove -z --stdin", &unmarked).is_ok();
    ok(
        ["reset -q", "reset -q --intent-to-add"][usize::from(keep)],
        &[],
    )
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hooks {
    Run,
    Skip,
}
pub(crate) fn commit_git(message: &str, hooks: Hooks) -> Result<()> {
    let pref = ["", "-c core.hooksPath=/dev/null "][usize::from(hooks == Hooks::Skip)];
    let cmd = format!("{pref}commit --allow-empty --cleanup=whitespace -m");
    let o = exec(None, &cmd, &[message], &[], None, true)
        .with_context(|| format!("Failed 'git commit -m {message}'"))?;
    if !o.status.success() {
        let so = String::from_utf8_lossy(&o.stdout);
        let se = String::from_utf8_lossy(&o.stderr);
        let msg = render_commit_failure(message, &compact_command_output(&so, &se));
        bail!("{msg}");
    }
    Ok(())
}
fn compact_command_output(stdout: &str, stderr: &str) -> String {
    let lines: Vec<_> = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let omit = lines.len().saturating_sub(12);
    let vis = lines[omit..].join("\n");
    if omit > 0 {
        format!("... {omit} earlier line(s) omitted\n{vis}")
    } else {
        vis
    }
}
fn render_commit_failure(message: &str, details: &str) -> String {
    let lo = details.to_ascii_lowercase();
    let hooked = ["hook", "pre-commit", "commit-msg", "pre-push"]
        .iter()
        .any(|m| lo.contains(m));
    let summary = ["Git rejected the commit", "Git hook blocked the commit"][usize::from(hooked)];
    if details.is_empty() {
        return format!("{summary} for `{message}`.");
    }
    let body: Vec<_> = details.lines().map(|l| format!("  {l}")).collect();
    format!("{summary} for `{message}`.\n\n{}", body.join("\n"))
}
pub(crate) fn get_default_branch(base: Option<&str>) -> Result<String> {
    if let Some(base) = base {
        if let Some(b) = recorded_default_branch(base) {
            return Ok(b);
        }
        if base != "origin" {
            let adv = run("ls-remote --symref", &[base, "HEAD"])
                .with_context(|| format!("Could not determine the default branch of {base}"))?;
            let found = adv
                .lines()
                .find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"));
            return found
                .filter(|b| !b.is_empty())
                .map(str::to_string)
                .with_context(|| format!("{base} did not report a default branch"));
        }
    }
    for b in ["main", "master"] {
        if check_ref(&format!("refs/heads/{b}")).is_some() {
            return Ok(b.into());
        }
    }
    let no_c = "No commits yet - save your first files with `kt`, then try again.";
    ensure!(check_ref("HEAD").is_some(), "{no_c}");
    let cur = trim("rev-parse --abbrev-ref HEAD", &[])?;
    let no_def =
        "Could not determine a default branch. Expected a remote HEAD, `main`, or `master`.";
    ensure!(!cur.is_empty() && cur != "HEAD", "{no_def}");
    Ok(cur)
}
pub(crate) fn recorded_default_branch(remote: &str) -> Option<String> {
    let p = format!("refs/remotes/{remote}/");
    let sym = trim("symbolic-ref --quiet", &[&format!("{p}HEAD")]).ok()?;
    sym.strip_prefix(&p)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Head {
    Branch(String),
    Detached(String),
}
impl Head {
    pub(crate) fn land_key(&self) -> String {
        match self {
            Self::Branch(b) => b.clone(),
            Self::Detached(_) => DETACHED_TARGET.into(),
        }
    }
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Branch(b) => format!("`{b}`"),
            Self::Detached(s) => format!("the detached HEAD at {}", short_sha(s)),
        }
    }
}
pub(crate) fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}
pub(crate) fn head_position() -> Result<Head> {
    let sym = head_symbolic_ref();
    if let Some(b) = sym
        .as_deref()
        .and_then(|s| s.strip_prefix("refs/heads/"))
        .filter(|b| !b.is_empty())
    {
        return Ok(Head::Branch(b.into()));
    }
    let msg = "Could not resolve HEAD. Make an initial commit first.";
    Ok(Head::Detached(trim("rev-parse HEAD", &[]).context(msg)?))
}
pub(crate) fn head_symbolic_ref() -> Option<String> {
    trim("symbolic-ref --quiet HEAD", &[])
        .ok()
        .filter(|s| !s.is_empty())
}
pub(crate) fn branch_to_publish() -> Result<String> {
    match head_position()? {
        Head::Branch(b) => Ok(b),
        Head::Detached(s) => {
            let sh = short_sha(&s);
            bail!(
                "HEAD is detached at {sh}, so there is no branch to push. Create one with `git switch -c <name>`, then try again."
            );
        }
    }
}
pub(crate) fn ensure_no_git_operation(command: &str) -> Result<()> {
    let dir = PathBuf::from(current_worktree_key()?);
    let ops = [
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase or am"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_START", "bisect"),
        ("sequencer", "sequenced cherry-pick or revert"),
    ];
    for (p, op) in ops {
        let msg =
            format!("Git has a {op} in progress. Finish or abort it before running `{command}`.");
        ensure!(!dir.join(p).exists(), "{msg}");
    }
    Ok(())
}
pub(crate) fn is_conflict(i: u8, w: u8) -> bool {
    i == b'U' || w == b'U' || (i == w && matches!(i, b'A' | b'D'))
}
pub(crate) fn is_save_subject(s: &str) -> bool {
    let r = s.trim_start().strip_prefix(SAVE_PREFIX);
    r.is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace))
}
pub(crate) fn is_ancestor(a: &str, b: &str) -> bool {
    ok("merge-base --is-ancestor", &[a, b]).is_ok()
}
pub(crate) fn has_remote() -> bool {
    ok("remote get-url origin", &[]).is_ok()
}
pub(crate) fn check_ref(r: &str) -> Option<String> {
    trim("rev-parse --verify", &[r]).ok()
}
pub(crate) fn empty_tree() -> Result<String> {
    Ok(stdin("hash-object -w -t tree --stdin", b"")?.trim().into())
}
pub(crate) fn subjects_missing_from_head(r: &str) -> Result<Vec<String>> {
    let out = run("log --format=%s", &[&format!("HEAD..{r}")])?;
    let msg = |s: &str| match s.trim() {
        "" => "(no commit message)".into(),
        t => t.into(),
    };
    Ok(out.lines().map(msg).collect())
}
pub(crate) fn origin_branch_tip(branch: &str) -> Result<Option<String>> {
    let r = format!("refs/heads/{branch}");
    let out = run("ls-remote origin", &[&r])?;
    let pick = |l: &str| {
        l.split_once('\t')
            .and_then(|(s, n)| (n == r).then(|| s.into()))
    };
    Ok(out.lines().find_map(pick))
}
pub(crate) fn configured_base_remote() -> Result<Option<String>> {
    let raw = run("config --get-regexp", &[r"^remote\..+\.gh-resolved$"]).ok();
    let hit = raw.as_deref().and_then(|o| {
        o.lines().find_map(|l| {
            let (k, v) = l.split_once(' ')?;
            let r = k.strip_prefix("remote.")?.strip_suffix(".gh-resolved")?;
            Some((r.to_string(), v.trim().to_string()))
        })
    });
    if let Some((remote, choice)) = hit {
        if choice != "base" {
            return remote_for_repository(&remote, &choice).map(Some);
        }
        if ok("remote get-url", &[&remote]).is_ok() {
            return Ok(Some(remote));
        }
    }
    Ok(ok("remote get-url upstream", &[])
        .ok()
        .map(|_| "upstream".into()))
}
fn remote_for_repository(recorded_on: &str, repo: &str) -> Result<String> {
    fn split(url: &str) -> Option<(&str, &str)> {
        let p = url.trim_end_matches('/');
        let p = p.strip_suffix(".git").unwrap_or(p);
        let o = p[..p.rfind('/')?].rfind(['/', ':'])? + 1;
        Some((&p[..o], &p[o..]))
    }
    let listed = run("remote -v", &[])?;
    let urls: Vec<_> = listed
        .lines()
        .filter_map(|l| {
            let (r, rest) = l.split_once('\t')?;
            Some((r, rest.rsplit_once(" (fetch)")?.0))
        })
        .collect();
    if let Some((r, _)) = urls
        .iter()
        .find(|(_, u)| split(u).is_some_and(|(_, p)| p.eq_ignore_ascii_case(repo)))
    {
        return Ok((*r).into());
    }
    let ex = urls
        .iter()
        .find(|(r, _)| *r == recorded_on)
        .and_then(|(_, u)| {
            let (host, _) = split(u)?;
            let clean = match host.split_once("://") {
                Some((s, rest))
                    if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") =>
                {
                    let auth = &rest[..rest.find('/').unwrap_or(rest.len())];
                    auth.rfind('@')
                        .map_or_else(|| host.into(), |at| format!("{s}://{}", &rest[at + 1..]))
                }
                _ => host.into(),
            };
            Some(format!("{clean}{repo}"))
        })
        .unwrap_or_else(|| "<url>".into());
    bail!(
        "`gh repo set-default` chose `{repo}`, but no remote points to it. Add it with `git remote add upstream {ex}`, then try again."
    )
}
pub(crate) fn staged_paths() -> Result<Vec<StagedPath>> {
    let cmd = "diff --cached --raw --no-renames --ignore-submodules=none -z";
    let staged = bytes(cmd, &[])?;
    let (mut paths, mut rest) = (Vec::new(), staged.as_slice());
    while let Some((chg, path, next)) = raw_record(rest)? {
        let mut f = chg.split(|&b| b == b' ');
        let (mode, added) = (f.nth(1), f.nth(2) == Some(b"A"));
        paths.push(StagedPath {
            path: path.to_vec(),
            added,
            is_gitlink: added && mode == Some(b"160000"),
        });
        rest = next;
    }
    Ok(paths)
}
pub(crate) fn raw_record(out: &[u8]) -> Result<Option<RawRecord<'_>>> {
    let Some(rec) = out.strip_prefix(b":") else {
        return Ok(None);
    };
    let mut f = rec.splitn(3, |&b| b == 0);
    if let (Some(c), Some(p), Some(r)) = (f.next(), f.next(), f.next()) {
        return Ok(Some((c, p, r)));
    }
    let s = String::from_utf8_lossy(rec);
    let pre = &s[..s.floor_char_boundary(80)];
    bail!("Unexpected diff record {pre:?}")
}
fn exact_path(path: &[u8]) -> Result<String> {
    let bad = String::from_utf8_lossy(path);
    String::from_utf8(path.to_vec()).map_err(|_| anyhow!("`{bad}` has a name that is not valid UTF-8, which Kite cannot land. If these saves added it, rename it, save, and land with the default granularity. Otherwise commit this work with Git itself."))
}
pub(crate) fn changes_between(from: &str, to: &str) -> Result<(Vec<String>, String)> {
    let cmd = format!("{DIFF_BASE} --raw -z -p --no-color --src-prefix=a/ --dst-prefix=b/");
    let mut out = bytes(&cmd, &[from, to, "--"])?;
    let (mut paths, mut rest) = (Vec::new(), out.as_slice());
    while let Some((_, path, next)) = raw_record(rest)? {
        paths.push(exact_path(path)?);
        rest = next;
    }
    let start = out.len() - rest.strip_prefix(b"\0").unwrap_or(rest).len();
    out.drain(..start);
    Ok((paths, String::from_utf8_lossy_owned(out)))
}
pub(crate) fn changed_paths(from: &str, to: &str) -> Result<Vec<String>> {
    let raw = bytes(&format!("{DIFF_BASE} --name-only -z"), &[from, to, "--"])?;
    raw.split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(exact_path)
        .collect()
}
pub(crate) fn kite_saves(count: usize) -> Result<Vec<Save>> {
    let cmd = "log --first-parent --reverse --no-renames --numstat --format=%x00%H%x20%ct -n";
    let out = run(cmd, &[&count.to_string(), "HEAD", "--"])?;
    let mut saves = Vec::new();
    for rec in out.split('\0').filter(|r| !r.trim().is_empty()) {
        let mut ls = rec.lines();
        let hdr = ls.next().unwrap_or_default();
        let (commit, time) = hdr
            .split_once(' ')
            .with_context(|| format!("Unexpected save log entry {hdr:?}"))?;
        let time = time
            .trim()
            .parse()
            .with_context(|| format!("Unexpected save time in {hdr:?}"))?;
        let (mut files, mut lines) = (0, 0);
        for s in ls.filter(|l| !l.trim().is_empty()) {
            let mut c = s.splitn(3, '\t');
            let num = |v: Option<&str>| v.and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
            files += 1;
            lines += num(c.next()) + num(c.next());
        }
        saves.push(Save {
            commit: commit.into(),
            time,
            files,
            lines,
        });
    }
    let got = saves.len();
    let msg = format!("Expected {count} saves in history but found {got}");
    ensure!(got == count, "{msg}");
    Ok(saves)
}
pub(crate) fn recent_commit_style_examples(limit: usize) -> Vec<String> {
    let Ok(out) = run("log --format=%s -n 30", &[]) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let keep = |m: &&str| {
        !m.is_empty()
            && !is_save_subject(m)
            && !m.starts_with("Merge ")
            && seen.insert((*m).to_string())
    };
    out.lines()
        .map(str::trim)
        .filter(keep)
        .take(limit)
        .map(str::to_string)
        .collect()
}
pub(crate) fn ensure_root_commit(commit: &str) -> Result<()> {
    let obj = run("cat-file commit", &[commit])?;
    let has_parent = obj
        .lines()
        .take_while(|l| !l.is_empty())
        .any(|l| l.starts_with("parent "));
    let shallow = "The saves here run past the edge of this shallow clone, so Kite cannot see the commit they start from. Run `git fetch --unshallow`, then try again.";
    ensure!(!has_parent, "{shallow}");
    Ok(())
}
pub(crate) fn kite_save_stack() -> Result<Option<(KiteBase, usize)>> {
    save_stack_in_pages(100)
}
fn save_stack_in_pages(mut page: usize) -> Result<Option<(KiteBase, usize)>> {
    let (mut count, mut oldest) = (0, None::<String>);
    loop {
        let max = page.to_string();
        let mut args = vec![max.as_str()];
        if let Some(h) = &oldest {
            args.extend(["--skip", "1", h]);
        }
        args.push("--");
        let out = match run("log --first-parent --format=%H%x20%s -n", &args) {
            Ok(o) => o,
            Err(_) if oldest.is_none() && check_ref("HEAD").is_none() => return Ok(None),
            Err(e) => return Err(e),
        };
        let (mut seen, mut last) = (0, None);
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            seen += 1;
            let Some((h, subj)) = line.split_once(' ') else {
                continue;
            };
            if !is_save_subject(subj) {
                return Ok((count > 0).then(|| (KiteBase::Commit(h.into()), count)));
            }
            count += 1;
            last = Some(h);
        }
        if let Some(h) = last {
            oldest = Some(h.into());
        }
        if seen < page {
            break;
        }
        page *= 2;
    }
    let Some(oldest) = oldest else {
        return Ok(None);
    };
    ensure_root_commit(&oldest)?;
    Ok(Some((KiteBase::Root, count)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use std::fs;

    fn saved_in(r: &TempDir, base: &KiteBase) -> (Vec<String>, String) {
        r.in_cwd(|| changes_between(&base.tree_ish()?, "HEAD"))
            .unwrap()
    }
    fn base_of(r: &TempDir) -> KiteBase {
        KiteBase::Commit(r.rev("HEAD~1"))
    }

    #[test]
    fn output_status_and_worktree_guards() {
        let stderr: Vec<_> = (1..=14).map(|i| format!("stderr line {i}")).collect();
        let s = compact_command_output("", &stderr.join("\n"));
        has(&s, "... 2 earlier line(s) omitted");
        assert!(s.contains("stderr line 14") && !s.contains("stderr line 1\n"));
        let msg = "pre-commit: cargo fmt --check failed";
        let f = render_commit_failure("feat(cli): tighten hooks", msg);
        has(&f, "Git hook blocked the commit");
        has(&f, &format!("  {msg}"));
        assert!(!f.contains("left in place"));
        let raw = b" M edited.rs\0R  new.rs\0UU old.rs\0 R moved.rs\0M  was.rs\0?? scratch.rs\0";
        let es = status_entries(raw).0;
        let paths: Vec<_> = es.iter().map(|e| e.2).collect();
        let exp = [&b"edited.rs"[..], b"new.rs", b"moved.rs", b"scratch.rs"];
        assert_eq!(paths, exp);
        let staged: Vec<_> = es.iter().map(is_staged).collect();
        assert!(!es.iter().any(|e| is_conflict(e.0, e.1)) && staged == [false, true, false, false]);
        let chk = |raw: &[u8], exp| {
            let e = &status_entries(raw).0[0];
            let got = (is_staged(e), is_conflict(e.0, e.1), is_intent_to_add(e));
            assert_eq!(got, exp);
        };
        chk(b" A marked.rs\0", (false, false, true));
        chk(b" R moved.rs\0old.rs\0", (false, false, true));
        chk(b" D gone.rs\0", (false, false, false));
        chk(b"A  added.rs\0", (true, false, false));
        chk(b"MM both.rs\0", (true, false, false));
        chk(b"?? scratch.rs\0", (false, false, false));
        chk(b"AA theirs.rs\0", (true, true, false));
        chk(b"DU ours.rs\0", (true, true, false));
        let det = Head::Detached("0123456789abcdef".into());
        assert_eq!(Head::Branch("feat/x".into()).land_key(), "feat/x");
        assert!(det.land_key() == DETACHED_TARGET && DETACHED_TARGET.contains(' '));
        let _l = acquire_cwd_lock();
        let r = init_repo();
        r.write("marked.txt", "marked\n");
        r.write("loose.txt", "loose\n");
        r.g("add -N marked.txt");
        r.g("add -A");
        let marks = HashSet::from([b"marked.txt".as_slice()]);
        r.in_cwd(|| unstage_keeping_marks(&marks, None)).unwrap();
        assert_eq!(r.status(), "?? loose.txt\n?? marked.txt\n");
        let r = init_repo();
        let (_h, co) = r.worktree("HEAD");
        let may = |p: &Path| p.in_cwd(sparse_checkout_may_apply);
        assert!(!may(&r) && !may(&co));
        co.g("sparse-checkout set --cone kept");
        assert!(may(&co) && !may(&r));
        r.g("sparse-checkout set --no-cone /kept/");
        assert!(may(&r));
        let r = init_repo();
        let may = |p: &Path| p.in_cwd(|| local_config_may_hold("kite"));
        assert!(!may(&r));
        let cfg = r.join(".git/config");
        let cur = fs::read_to_string(&cfg).unwrap();
        let add = format!("{cur}  [KITE \"preland\"]\n\tbranch = main\n");
        fs::write(&cfg, add).unwrap();
        assert_eq!(r.g("config --local kite.preland.branch"), "main\n");
        fs::create_dir_all(r.join("deep/er")).unwrap();
        let (_h, co) = r.worktree("HEAD");
        for p in [&r.path, &r.join("deep/er"), &co] {
            assert!(may(p), "{}", p.display());
        }
        let r = init_repo();
        let first = r.in_cwd(lock_current_worktree).unwrap();
        ehas(r.in_cwd(lock_current_worktree), "Another Kite command");
        drop(first);
        r.in_cwd(lock_current_worktree).unwrap();
    }

    #[test]
    fn head_positions_and_remote_resolution() {
        let _l = acquire_cwd_lock();
        let r = init_repo();
        let (branch, sha) = (r.branch(), r.head());
        let hp = || r.in_cwd(head_position).unwrap();
        assert_eq!(hp(), Head::Branch(branch.clone()));
        assert_eq!(r.in_cwd(branch_to_publish).unwrap(), branch);
        r.g("checkout -q --detach");
        assert_eq!(hp(), Head::Detached(sha.clone()));
        let s = efmt(r.in_cwd(branch_to_publish));
        assert!(s.contains(&short_sha(&sha)) && s.contains("git switch -c"));
        let r = TempDir::new("kite-test-unborn");
        init_isolated_repo(&r);
        let exp = r.g("symbolic-ref --short HEAD").trim().to_string();
        assert_eq!(r.in_cwd(head_position).unwrap(), Head::Branch(exp));
        let r = init_repo();
        let base = || r.in_cwd(configured_base_remote).unwrap();
        r.g("remote add origin ../fork.git");
        assert_eq!(base(), None);
        r.g("remote add upstream ../parent.git");
        assert_eq!(base().as_deref(), Some("upstream"));
        r.cfg("remote.origin.gh-resolved", "base");
        assert_eq!(base().as_deref(), Some("origin"));
        let r = init_repo();
        r.g("remote add origin git@example.com:me/repo.git");
        r.cfg("remote.origin.gh-resolved", "Acme/Repo");
        let cmd = "git remote add upstream git@example.com:Acme/Repo";
        ehas(r.in_cwd(configured_base_remote), cmd);
        r.g("remote add parent https://example.com/acme/repo.git");
        r.cfg("remote.parent.promisor", "true");
        r.cfg("remote.parent.partialclonefilter", "blob:none");
        let got = r.in_cwd(configured_base_remote).unwrap();
        assert_eq!(got.as_deref(), Some("parent"));
        let r = init_repo();
        r.g("remote add origin https://alice:token@example.com/me/repo.git");
        r.cfg("remote.origin.gh-resolved", "Acme/Repo");
        let s = efmt(r.in_cwd(configured_base_remote));
        has(&s, "git remote add upstream https://example.com/Acme/Repo");
        assert!(!s.contains("token"), "{s}");
        let r = init_repo();
        let miss = r.in_cwd(|| subjects_missing_from_head("missing-ref"));
        assert!(miss.is_err());
        r.git(&["commit", "--allow-empty", "--allow-empty-message", "-m", ""]);
        let rem = r.head();
        r.g("reset --hard HEAD~");
        let miss = r.in_cwd(|| subjects_missing_from_head(&rem)).unwrap();
        assert_eq!(miss, ["(no commit message)"]);
    }

    #[test]
    fn saved_changes_handles_renames_roots_filters_and_invalid_utf8() {
        let _l = acquire_cwd_lock();
        let r = init_repo();
        r.commit("old.txt", "one\ntwo\nthree\nfour\nfive\n", "chore: add old");
        r.g("mv old.txt new.txt");
        r.cm("[kite] save 12:00:00");
        let (paths, diff) = saved_in(&r, &base_of(&r));
        assert!(
            paths == ["new.txt", "old.txt"] && !diff.contains("rename from"),
            "{diff}"
        );
        let r = init_root_kite_repo();
        let (paths, diff) = saved_in(&r, &KiteBase::Root);
        let hdr = "diff --git a/tracked.txt b/tracked.txt";
        assert!(paths == ["tracked.txt"] && diff.contains(hdr));
        r.commit("second.txt", "second save\n", "[kite] save 12:00:01");
        let (base, _) = r.in_cwd(kite_save_stack).unwrap().unwrap();
        assert_eq!(base, KiteBase::Root);
        let (paths, diff) = saved_in(&r, &base);
        assert!(paths == ["second.txt", "tracked.txt"] && diff.contains("+base"));
        has(&diff, "+second save");
        let r = init_repo();
        let (base, blob) = (r.head(), r.rev("HEAD:tracked.txt"));
        let mut entry = format!("100644 {blob}\t").into_bytes();
        entry.extend(b"caf\xe9.txt\0");
        let res = r.in_cwd(|| stdin("update-index -z --index-info", &entry));
        res.unwrap();
        let tree = r.g("write-tree");
        let t = tree.trim();
        let save = r.git(&["commit-tree", t, "-p", &base, "-m", "[kite] save 12:00:00"]);
        let save = save.trim();
        let errs = [
            efmt(r.in_cwd(|| changes_between(&base, save))),
            efmt(r.in_cwd(|| changed_paths(&base, save))),
        ];
        for s in errs {
            assert!(
                s.contains("not valid UTF-8") && s.contains("caf\u{fffd}.txt"),
                "{s}"
            );
        }
        let r = init_repo();
        let base = KiteBase::Commit(r.head());
        r.save("scratch.txt", "temporary\n");
        r.rm("scratch.txt");
        r.ca("[kite] save 12:00:01");
        let (paths, diff) = saved_in(&r, &base);
        assert!(paths.is_empty() && diff.is_empty());
        let r = init_repo();
        r.cfg("diff.external", "/bin/echo");
        r.save("tracked.txt", "changed\n");
        let (paths, diff) = saved_in(&r, &base_of(&r));
        assert!(paths == ["tracked.txt"] && diff.starts_with(hdr));
        has(&diff, "+changed");
        let r = init_repo();
        let first = r.head();
        let add = format!("update-index --add --cacheinfo 160000 {first} submodule");
        r.g(&add);
        r.cm("chore: add submodule");
        let base = r.head();
        r.g(&format!("update-index --cacheinfo 160000 {base} submodule"));
        r.cm("[kite] save 12:00:00");
        r.cfg("diff.ignoreSubmodules", "all");
        let (paths, diff) = saved_in(&r, &KiteBase::Commit(base));
        assert!(paths == ["submodule"] && diff.contains("Subproject commit"));
        let r = init_repo();
        r.cfg("diff.test.textconv", "/bin/echo");
        r.write(".gitattributes", "*.txt diff=test\n");
        r.write("tracked.txt", "saved text\n");
        r.ca("[kite] save 12:00:00");
        assert!(saved_in(&r, &base_of(&r)).1.contains("+saved text"));
    }

    #[test]
    fn save_stacks_pagination_signatures_and_style_examples() {
        let _l = acquire_cwd_lock();
        let r = init_repo();
        assert!(r.in_cwd(kite_save_stack).unwrap().is_none());
        r.ce("[kite] saver: preserve my commit");
        assert!(r.in_cwd(kite_save_stack).unwrap().is_none());
        assert!(!is_save_subject("[kite] saver: preserve my commit"));
        assert!(is_save_subject("[kite] save 12:00:00"));
        let base = r.head();
        r.save("tracked.txt", "first\n");
        r.commit("tracked.txt", "second\n", "[kite] save 12:00:01");
        let got = r.in_cwd(kite_save_stack).unwrap().unwrap();
        assert_eq!(got, (KiteBase::Commit(base), 2));
        let r = init_repo();
        let base = r.head();
        for i in 0..5 {
            r.ce(&format!("[kite] save {i}"));
        }
        let got = r.in_cwd(|| save_stack_in_pages(1)).unwrap().unwrap();
        assert_eq!(got, (KiteBase::Commit(base), 5));
        let root = TempDir::new("kite-root-saves");
        init_isolated_repo(&root);
        for i in 0..3 {
            root.ce(&format!("[kite] save {i}"));
        }
        let got = root.in_cwd(|| save_stack_in_pages(1)).unwrap().unwrap();
        assert_eq!(got, (KiteBase::Root, 3));
        let r = init_repo();
        r.commit("tracked.txt", "first\n", "fix(cli): tighten landing");
        r.save("tracked.txt", "second\n");
        r.commit("tracked.txt", "third\n", "fix(cli): tighten landing");
        r.commit("tracked.txt", "fourth\n", "docs: refresh usage");
        let ex = r.in_cwd(|| recent_commit_style_examples(6));
        let exp = [
            "docs: refresh usage",
            "fix(cli): tighten landing",
            "chore: initial",
        ];
        assert_eq!(ex, exp);
        #[cfg(unix)]
        {
            let r = init_repo();
            let base = r.head();
            let gpg = r.join(".git/fake-gpg");
            let sh = "#!/bin/sh\ncase \"$*\" in\n  *--verify*) echo \"fake-gpg: Good signature\" >&2; echo \"[GNUPG:] GOODSIG 0000000000000000 Kite Test\" ;;\n  *) cat >/dev/null; echo \"[GNUPG:] SIG_CREATED D\" >&2; printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nZmFrZQ==\\n-----END PGP SIGNATURE-----\\n' ;;\nesac\n";
            write_exec(&r.join(".git"), "fake-gpg", sh);
            r.cfg("gpg.program", gpg.to_str().unwrap());
            r.cfg("commit.gpgsign", "true");
            r.cfg("log.showSignature", "true");
            r.write("tracked.txt", "signed work\n");
            r.cam("[kite] save 12:00:00");
            assert!(r.g("log -1 --format=%H").starts_with("fake-gpg"));
            let got = r.in_cwd(kite_save_stack).unwrap().unwrap();
            assert_eq!(got, (KiteBase::Commit(base), 1));
        }
    }
}
