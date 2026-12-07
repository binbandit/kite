//! Windowed history planning and private-checkout replay for `--granularity fine|per-save`.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use colored::Colorize;
use jiff::Timestamp;

use super::{
    Tip, create_commits, recovery::TRANSACTION_REF_PREFIX, saved_entries, verify_saved_tree,
};
use crate::{
    ai,
    babysit::launchable,
    clock,
    diff::{ChangedFiles, MAX_DIFF_BYTES},
    git::{self, Hooks, KiteBase, Save},
    synth::{
        CommitGroup, HistorySlice, commit_style_examples, describe_saves, normalize_groups,
        synthesize_slice,
    },
    ui::{Progress, Spinner, pluralize, visible},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum Granularity {
    /// Plan all saved changes together: the fewest commits
    #[default]
    Coarse,
    /// Plan each window of consecutive saves, landing the windows in order
    Fine,
    /// Keep every save as its own commit, with a written message
    PerSave,
}

const WINDOW_GAP_SECS: i64 = 30 * 60;
const MAX_WINDOW_SAVES: usize = 12;
const MAX_WINDOW_LINES: usize = 5_000;
const MAX_WINDOW_FILES: usize = 300;
const MAX_SAVES_PER_REQUEST: usize = 8;
const WITHOUT_THE_HOOK: &str =
    "Land with the default granularity to run it, or pass --no-verify to skip hooks.";

pub(super) type WindowPlan = (Range<usize>, String, Vec<CommitGroup>);
pub(super) type HistoryPlan = (Granularity, Vec<Save>, Vec<WindowPlan>, Vec<String>);
type WindowChanges = (Range<usize>, String, ChangedFiles);

pub(super) async fn plan_history(
    base: &KiteBase,
    save_count: usize,
    granularity: Granularity,
    hooks: Hooks,
) -> Result<HistoryPlan> {
    let saves = git::kite_saves(save_count)?;
    let ranges: Vec<_> = match granularity {
        Granularity::Coarse => std::iter::once(0..saves.len()).collect(),
        Granularity::Fine => split_into_windows(&saves),
        Granularity::PerSave => (0..saves.len()).map(|i| i..i + 1).collect(),
    };
    let spinner = Spinner::start(format!("Reading {}", pluralize(saves.len(), "save")));
    let (mut from, mut windows) = (base.tree_ish()?, Vec::with_capacity(ranges.len()));
    for range in ranges {
        spinner.set_message(format!("Reading {}", name_saves(&range)));
        let save = saves[range.end - 1].commit.clone();
        let (paths, diff) = git::changes_between(&from, &save)?;
        windows.push((range, save.clone(), ChangedFiles::new(paths, diff)));
        from = save;
    }
    spinner.stop();
    let commit_hooks = (hooks == Hooks::Run)
        .then(commit_hooks_to_carry)
        .transpose()?
        .unwrap_or_default();
    let non_empty: Vec<&WindowChanges> =
        windows.iter().filter(|w| !w.2.paths().is_empty()).collect();
    ensure_hooks_are_saved(&commit_hooks, &non_empty)?;
    let examples = Arc::new(commit_style_examples());
    let mut planned = match granularity {
        Granularity::Coarse | Granularity::Fine => {
            let jobs = non_empty.iter().enumerate().map(|(pos, w)| {
                let (files, ex, label) = (w.2.clone(), Arc::clone(&examples), name_saves(&w.0));
                let slice = HistorySlice {
                    position: pos + 1,
                    count: non_empty.len(),
                    saves: w.0.len(),
                };
                (w.0.len(), async move {
                    synthesize_slice(&files, &ex, slice)
                        .await
                        .map(|g| normalize_groups(g, &files))
                        .with_context(|| format!("AI planning failed for {label}"))
                })
            });
            run_requests(jobs.collect(), "Planning saves")
                .await?
                .into_iter()
        }
        Granularity::PerSave => {
            let jobs = batch_saves(&non_empty).into_iter().map(|b| {
                let files: Vec<_> = b.iter().map(|w| w.2.clone()).collect();
                let label = name_saves(&(b[0].0.start..b.last().unwrap().0.end));
                let ex = Arc::clone(&examples);
                (b.len(), async move {
                    describe_saves(&files, &ex)
                        .await
                        .with_context(|| format!("AI planning failed for {label}"))
                })
            });
            let mut msgs = run_requests(jobs.collect(), "Describing saves")
                .await?
                .into_iter()
                .flatten();
            let gs: Vec<_> = non_empty
                .iter()
                .map(|w| {
                    let (message, files) = (msgs.next().unwrap_or_default(), w.2.paths().to_vec());
                    vec![CommitGroup { message, files }]
                })
                .collect();
            gs.into_iter()
        }
    };
    let windows = windows
        .into_iter()
        .map(|(r, s, f)| {
            let gs = if f.paths().is_empty() {
                Vec::new()
            } else {
                planned.next().unwrap_or_default()
            };
            (r, s, gs)
        })
        .collect();
    Ok((granularity, saves, windows, commit_hooks))
}
fn split_into_windows(saves: &[Save]) -> Vec<Range<usize>> {
    let (mut windows, mut start, mut lines, mut files) = (Vec::new(), 0, 0, 0);
    for (i, s) in saves.iter().enumerate() {
        let split = s.time - saves[i.saturating_sub(1)].time >= WINDOW_GAP_SECS
            || i - start >= MAX_WINDOW_SAVES
            || lines + s.lines > MAX_WINDOW_LINES
            || files + s.files > MAX_WINDOW_FILES;
        if i > start && split {
            windows.push(start..i);
            (start, lines, files) = (i, 0, 0);
        }
        lines += s.lines;
        files += s.files;
    }
    if start < saves.len() {
        windows.push(start..saves.len());
    }
    windows
}
fn batch_saves<'a>(saves: &[&'a WindowChanges]) -> Vec<Vec<&'a WindowChanges>> {
    let (mut batches, mut size): (Vec<Vec<&WindowChanges>>, usize) = (Vec::new(), 0);
    for &s in saves {
        let fits = batches.last().is_some_and(|b| {
            b.len() < MAX_SAVES_PER_REQUEST && size + s.2.diff_len() <= MAX_DIFF_BYTES
        });
        match batches.last_mut() {
            Some(b) if fits => b.push(s),
            _ => {
                batches.push(vec![s]);
                size = 0;
            }
        }
        size += s.2.diff_len();
    }
    batches
}
async fn run_requests<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
    jobs: Vec<(usize, F)>,
    label: &str,
) -> Result<Vec<T>> {
    let limit = ai::concurrency()?;
    let mut progress = Progress::start(label, jobs.iter().map(|(n, _)| n).sum());
    let mut results: Vec<Option<T>> = std::iter::repeat_with(|| None).take(jobs.len()).collect();
    let (mut pending, mut running) = (jobs.into_iter().enumerate(), tokio::task::JoinSet::new());
    loop {
        while running.len() < limit
            && let Some((idx, (n, job))) = pending.next()
        {
            running.spawn(async move { (idx, n, job.await) });
        }
        let Some(done) = running.join_next().await else {
            break;
        };
        let (idx, n, res) = done.context("A planning request stopped unexpectedly")?;
        results[idx] = Some(res?);
        progress.advance(n);
    }
    let collected: Option<Vec<T>> = results.into_iter().collect();
    collected.context("A planning request never finished")
}
pub(super) fn describe_range(r: &Range<usize>) -> String {
    if r.len() <= 1 {
        format!("{}", r.start + 1)
    } else {
        format!("{}-{}", r.start + 1, r.end)
    }
}
fn name_saves(r: &Range<usize>) -> String {
    let w = if r.len() <= 1 { "save" } else { "saves" };
    format!("{w} {}", describe_range(r))
}
pub(super) fn render_history_plan(plan: &HistoryPlan) -> String {
    let commits: usize = plan.2.iter().map(|w| w.2.len()).sum();
    let tail = match plan.0 {
        Granularity::PerSave => ", one per save".into(),
        _ => format!(" in {}", pluralize(plan.2.len(), "window")),
    };
    let (svs, cms) = (
        pluralize(plan.1.len(), "save"),
        pluralize(commits, "commit"),
    );
    let mut out = format!("{} Plan: {svs} {} {cms}{tail}\n", "·".cyan(), "→".dimmed());
    let mut num = 0;
    for w in &plan.2 {
        let heading = if w.0.len() == 1 { "Save" } else { "Saves" };
        let times = describe_times(&plan.1[w.0.clone()]).dimmed();
        let _ = writeln!(out, "\n  {heading} {} {times}", describe_range(&w.0));
        if w.2.is_empty() {
            let _ = writeln!(out, "     {}", "changes cancel out; no commit".dimmed());
        }
        for c in &w.2 {
            num += 1;
            let subj = visible(c.message.lines().next().unwrap_or("").trim()).bold();
            let files = format!("({})", pluralize(c.files.len(), "file")).dimmed();
            let _ = writeln!(out, "  {num:>3}. {subj} {files}");
        }
    }
    out.push('\n');
    out
}
fn describe_times(saves: &[Save]) -> String {
    let local = |s: &Save| Timestamp::from_second(s.time).ok().map(clock::local);
    let (Some(a), Some(b)) = (saves.first().and_then(local), saves.last().and_then(local)) else {
        return String::new();
    };
    const F: &str = "%b %-d %H:%M";
    if saves.len() == 1 || a == b {
        a.strftime(F).to_string()
    } else if a.date() == b.date() {
        format!("{}-{}", a.strftime(F), b.strftime("%H:%M"))
    } else {
        format!("{} - {}", a.strftime(F), b.strftime(F))
    }
}
pub(super) fn land_windows(
    base: &KiteBase,
    pre: &str,
    tx_ref: &str,
    windows: &[WindowPlan],
    commit_hooks: &[String],
    hooks: Hooks,
) -> Result<HashSet<String>> {
    let mv = "Kite's reserved land transaction ref moved before rewriting began";
    ensure!(git::check_ref(tx_ref).as_deref() == Some(pre), "{mv}");
    git::ok("symbolic-ref HEAD", &[tx_ref])?;
    let (folder, path) = add_private_checkout(pre, tx_ref)?;
    let built = (|| -> Result<HashSet<String>> {
        let orig = std::env::current_dir().context("Failed to resolve current directory")?;
        let enter = format!("Could not enter {}", path.display());
        std::env::set_current_dir(&path).context(enter)?;
        let res = build_windows(base, pre, tx_ref, windows, commit_hooks, hooks);
        let back = format!("Could not return to {}", orig.display());
        std::env::set_current_dir(&orig).context(back)?;
        res
    })();
    remove_checkout(&path, &folder);
    let hook_changes = built?;
    if !hook_changes.is_empty() {
        let _ = git::ok("update-index -q --refresh", &[]);
        let err = "Could not update the files commit hooks changed";
        git::ok("read-tree -m -u", &[pre, "HEAD"]).context(err)?;
    }
    Ok(hook_changes)
}
fn commit_hooks_to_carry() -> Result<Vec<String>> {
    let Ok(cfg) = git::run("config --type=path --get core.hooksPath", &[]) else {
        return Ok(Vec::new());
    };
    let hp = cfg.trim_end_matches('\n');
    if !Path::new(hp).is_relative() {
        return Ok(Vec::new());
    }
    let here = git::repo_root()?.join(hp);
    let dir = hp.trim_end_matches('/').trim_start_matches("./");
    let names = [
        "pre-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
    ];
    Ok(names
        .into_iter()
        .filter(|h| launchable(&here.join(h)))
        .map(|h| format!("{dir}/{h}"))
        .collect())
}
fn ensure_hooks_are_saved(hooks: &[String], windows: &[&WindowChanges]) -> Result<()> {
    let (Some(first), false) = (hooks.first(), windows.is_empty()) else {
        return Ok(());
    };
    const SKIPPED: &str = "This granularity commits in a private checkout of the saved files, where Git would not find the hook and would commit without running it.";
    let out_err = format!(
        "The commit hook `{first}` (core.hooksPath) is not among the saved files. {SKIPPED} {WITHOUT_THE_HOOK} No history was rewritten."
    );
    ensure!(!first.starts_with("../"), "{out_err}");
    let names: String = hooks
        .iter()
        .flat_map(|h| windows.iter().map(move |w| format!("{}:{h}\n", w.1)))
        .collect();
    let raw = git::stdin("cat-file --batch-check --follow-symlinks", names.as_bytes())?;
    let (mut lines, mut held) = (raw.lines(), Vec::new());
    while let Some(ans) = lines.next() {
        held.push(match ans.split(' ').next() {
            Some("symlink") => lines.next().is_some_and(|t| Path::new(t).is_absolute()),
            Some("dangling" | "loop" | "notdir") => {
                lines.next();
                false
            }
            _ => !ans.ends_with(" missing"),
        });
    }
    let chk_err = "Git did not say whether the saves hold each commit hook";
    ensure!(held.len() == hooks.len() * windows.len(), "{chk_err}");
    for (hook, chunk) in hooks.iter().zip(held.chunks(windows.len())) {
        if let Some(pos) = chunk.iter().position(|ok| !ok) {
            let where_missing = match chunk.last() {
                Some(true) => format!("the files of {}", name_saves(&windows[pos].0)),
                _ => "the saved files".into(),
            };
            bail!(
                "The commit hook `{hook}` (core.hooksPath) is not among {where_missing}. {SKIPPED} {WITHOUT_THE_HOOK} No history was rewritten."
            );
        }
    }
    Ok(())
}
pub(super) fn remove_abandoned_checkout(tx_ref: &str) {
    let (Some(name), Ok(listed)) = (
        checkout_name(tx_ref),
        git::run("worktree list --porcelain", &[]),
    ) else {
        return;
    };
    for path in listed.lines().filter_map(|l| l.strip_prefix("worktree ")) {
        let p = Path::new(path);
        if let Some(f) = p
            .parent()
            .filter(|f| f.file_name().is_some_and(|n| n == name.as_str()))
        {
            remove_checkout(p, f);
        }
    }
}
fn checkout_name(tx_ref: &str) -> Option<String> {
    tx_ref
        .strip_prefix(TRANSACTION_REF_PREFIX)
        .map(|id| format!("kite-land-{id}"))
}
fn build_windows(
    base: &KiteBase,
    pre: &str,
    tx_ref: &str,
    windows: &[WindowPlan],
    commit_hooks: &[String],
    hooks: Hooks,
) -> Result<HashSet<String>> {
    git::ok("symbolic-ref HEAD", &[tx_ref])?;
    let mut tip: Tip = match base {
        KiteBase::Commit(sha) => {
            git::ok("-c submodule.recurse=false reset -q --hard", &[sha])?;
            let tree = git::trim("rev-parse", &[&format!("{sha}^{{tree}}")])?;
            (Some(sha.clone()), tree)
        }
        KiteBase::Root => {
            git::ok("update-ref -d", &[tx_ref, pre])?;
            (None, git::empty_tree()?)
        }
    };
    let mut prev_save = match base {
        KiteBase::Commit(sha) => sha.clone(),
        KiteBase::Root => tip.1.clone(),
    };
    let mut hook_changes = HashSet::new();
    let last = windows.len().saturating_sub(1);
    for (pos, w) in windows.iter().enumerate() {
        let (landed, changed) = land_window(&prev_save, w, hooks, commit_hooks, tip).with_context(|| {
            let mut msg = format!("Could not land {}", name_saves(&w.0));
            if pos < last {
                msg.push_str(". Earlier saves land exactly as they were made; if a hook rejects work a later save fixed, land with --no-verify or a coarser --granularity");
            }
            msg
        })?;
        tip = landed;
        hook_changes.extend(changed);
        prev_save = w.1.clone();
    }
    Ok(hook_changes)
}
fn land_window(
    prev: &str,
    w: &WindowPlan,
    hooks: Hooks,
    commit_hooks: &[String],
    tip: Tip,
) -> Result<(Tip, HashSet<String>)> {
    let entries = saved_entries(prev, &w.1)?;
    let target = apply_entries(&tip.1, &entries)?;
    git::ok(
        "-c submodule.recurse=false read-tree -u --reset",
        &[&target],
    )?;
    let reset =
        ["read-tree --empty", "-c submodule.recurse=false reset -q"][usize::from(tip.0.is_some())];
    git::ok(reset, &[])?;
    if !w.2.is_empty() {
        let root = git::repo_root()?;
        if let Some(hook) = commit_hooks.iter().find(|h| !launchable(&root.join(h))) {
            bail!(
                "The commit hook `{hook}` (core.hooksPath) is missing or not executable among these saved files. This granularity commits in a private checkout of them, where Git would commit without running it. {WITHOUT_THE_HOOK}"
            );
        }
    }
    let (tip, changed) = create_commits(&w.2, hooks, &entries, tip)?;
    let label = format!("save {}", git::short_sha(&w.1));
    verify_saved_tree(&target, &tip.1, &changed, &label)?;
    Ok((tip, changed))
}
fn apply_entries(tree: &str, entries: &HashMap<String, String>) -> Result<String> {
    if entries.is_empty() {
        return Ok(tree.into());
    }
    let mut paths: Vec<&String> = entries.keys().collect();
    paths.sort();
    let records: String = paths.into_iter().map(|p| entries[p].as_str()).collect();
    let index = PathBuf::from(git::current_worktree_key()?).join("kite-window-index");
    let idx = index
        .to_str()
        .context("Git's directory path must be valid UTF-8")?;
    let env = [("GIT_INDEX_FILE", idx)];
    let res = (|| -> Result<String> {
        git::with("read-tree", &[tree], &env, None)?;
        git::with(
            "update-index -z --index-info",
            &[],
            &env,
            Some(records.as_bytes()),
        )?;
        Ok(git::with("write-tree", &[], &env, None)?.trim().into())
    })();
    let _ = std::fs::remove_file(&index);
    res
}
fn add_private_checkout(pre: &str, tx_ref: &str) -> Result<(PathBuf, PathBuf)> {
    let name = checkout_name(tx_ref).context("Kite generated an invalid land transaction ref")?;
    let folder = std::env::temp_dir().join(name);
    #[allow(unused_mut)]
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    let err = format!("Could not create {}", folder.display());
    b.create(&folder).context(err)?;
    #[cfg(unix)]
    {
        let err = format!("Could not protect {}", folder.display());
        let p = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(&folder, p).context(err)?;
    }
    let path = folder.join("checkout");
    let arg = path
        .to_str()
        .context("The temporary directory path must be valid UTF-8")?;
    let cmd = "-c core.hooksPath=/dev/null worktree add --detach --no-checkout";
    if let Err(err) = git::ok(cmd, &[arg, pre]) {
        remove_checkout(&path, &folder);
        return Err(err.context("Could not create a private checkout to land the saves in"));
    }
    Ok((folder, path))
}
fn remove_checkout(path: &Path, folder: &Path) {
    let ok = path
        .to_str()
        .is_some_and(|p| git::ok("worktree remove --force --force", &[p]).is_ok());
    let _ = std::fs::remove_dir_all(folder);
    if !ok {
        let _ = git::ok("worktree prune", &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{has, sv as svec};

    #[test]
    fn windows_batching_ranges_and_rendering() {
        let sv = |time, lines, files| Save {
            commit: format!("{time:040x}"),
            time,
            files,
            lines,
        };
        let sz = |f, b| {
            let ps = (0..f).map(|i| format!("f{i}")).collect();
            (0..1, String::new(), ChangedFiles::new(ps, "x".repeat(b)))
        };
        let sp = split_into_windows;
        let g = WINDOW_GAP_SECS;
        let a = [
            sv(0, 10, 1),
            sv(60, 10, 1),
            sv(60 + g, 10, 1),
            sv(120 + g, 10, 1),
        ];
        assert_eq!(sp(&a), [0..2, 2..4]);
        let steady: Vec<_> = (0..30).map(|i| sv(i * 60, 1, 1)).collect();
        assert_eq!(sp(&steady), [0..12, 12..24, 24..30]);
        let b = [
            sv(0, 3_000, 10),
            sv(60, 3_000, 10),
            sv(120, 10, 280),
            sv(180, 10, 20),
        ];
        assert_eq!(sp(&b), [0..1, 1..3, 3..4]);
        let big = [sv(0, 10, 1), sv(60, 90_000, 900), sv(120, 10, 1)];
        assert!(sp(&big) == [0..1, 1..2, 2..3] && sp(&[]).is_empty());
        let lens = |v: &[WindowChanges]| {
            let refs: Vec<_> = v.iter().collect();
            batch_saves(&refs).iter().map(Vec::len).collect::<Vec<_>>()
        };
        let ten: Vec<_> = (0..10).map(|_| sz(1, 100)).collect();
        assert_eq!(lens(&ten), [MAX_SAVES_PER_REQUEST, 2]);
        let mb = [sz(1, 100), sz(1, MAX_DIFF_BYTES), sz(1, 100), sz(1, 100)];
        assert_eq!(lens(&mb), [1, 1, 2]);
        assert!(describe_range(&(0..1)) == "1" && describe_range(&(12..24)) == "13-24");
        assert!(name_saves(&(2..3)) == "save 3" && name_saves(&(2..9)) == "saves 3-9");
        let nm = checkout_name("refs/heads/kite-landing-20261020-1-2");
        assert_eq!(nm.as_deref(), Some("kite-land-20261020-1-2"));
        assert!(checkout_name("refs/heads/main").is_none());

        colored::control::set_override(false);
        let c = |m: &str, fs: &[&str]| CommitGroup {
            message: m.into(),
            files: svec(fs),
        };
        let w1 = vec![
            c("feat(api): add webhooks\n\nWith a body.", &["a", "b"]),
            c("docs: describe webhooks", &["c"]),
        ];
        let w3 = vec![c("fix(api): retry webhooks", &["a"])];
        let ws = vec![
            (0..3, String::new(), w1),
            (3..4, String::new(), vec![]),
            (4..5, String::new(), w3),
        ];
        let saves: Vec<_> = (0..5).map(|i| sv(i * 60, 1, 1)).collect();
        let r = render_history_plan(&(Granularity::Fine, saves, ws, Vec::new()));
        for s in [
            "Plan: 5 saves → 3 commits in 3 windows",
            "  Saves 1-3 ",
            "    1. feat(api): add webhooks (2 files)\n",
            "    2. docs: describe webhooks (1 file)\n",
            "  Save 4 ",
            "changes cancel out; no commit",
            "    3. fix(api): retry webhooks (1 file)\n",
        ] {
            has(&r, s);
        }
        assert!(!r.contains("With a body."), "{r}");
    }
}
