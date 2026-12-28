//! Durable rollback records, atomic Git ref updates, undo, and crash recovery.

use std::{fmt::Write as _, path::Path};

use anyhow::{Context, Result, bail, ensure};
use colored::Colorize;
use serde::{Deserialize, Serialize};

use super::{remote_moved, stash, windows::remove_abandoned_checkout};
use crate::{
    clock,
    git::{self, DETACHED_TARGET, Head},
    ui::{confirm, flatten_error, pluralize, say, still, visible},
};

pub(super) const PRE_LAND_REF: &str = "refs/kite/pre_land";
pub(super) const PRE_LAND_BRANCH_KEY: &str = "kite.preland.branch";
pub(super) const PRE_LAND_HEAD_KEY: &str = "kite.preland.head";
pub(super) const PRE_LAND_WORKTREE_KEY: &str = "kite.preland.worktree";
pub(super) const LAND_STATE_REF: &str = "refs/kite/land_state";
pub(super) const TRANSACTION_REF_PREFIX: &str = "refs/heads/kite-landing-";
const KA_PREFIX: &str = "refs/kite/keepalive/";

#[cfg(test)]
pub(super) static FAIL_LANDED_HEAD_WRITE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct CompletedLand {
    pub(super) pre_land_sha: String,
    pub(super) target: String,
    pub(super) owner: Option<String>,
    pub(super) landed_head: String,
    pub(super) keepalive_ref: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StableLand {
    Empty,
    Completed { land: CompletedLand },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct LandingLand {
    pub(super) pre_land_sha: String,
    pub(super) target: String,
    pub(super) owner: String,
    pub(super) transaction_ref: String,
    pub(super) keepalive_ref: String,
    previous: StableLand,
}

#[derive(Clone, Serialize, Deserialize)]
struct AtomicLandRecord {
    version: u8,
    #[serde(flatten)]
    phase: AtomicLandPhase,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(super) enum AtomicLandPhase {
    Empty,
    Landing {
        land: Box<LandingLand>,
    },
    Completed {
        land: CompletedLand,
    },
    Undoing {
        land: CompletedLand,
        owner: String,
        from_head: String,
    },
}

pub(super) struct UndoTx {
    pub(super) state_oid: String,
    pub(super) land: CompletedLand,
    pub(super) owner: String,
    pub(super) from_head: String,
}

pub(super) enum PreLandState {
    Atomic(Option<String>, AtomicLandPhase),
    LegacyInProgress(String),
    Inconsistent(String),
}

use AtomicLandPhase as P;
use PreLandState as S;
use StableLand as St;

impl PreLandState {
    pub(super) fn recovery_owner(&self) -> Option<&str> {
        match self {
            S::Atomic(_, P::Landing { land }) => Some(&land.owner),
            S::Atomic(_, P::Undoing { owner, .. }) | S::LegacyInProgress(owner) => Some(owner),
            _ => None,
        }
    }
    fn owned(&self) -> Result<bool> {
        let cur = git::current_worktree_key()?;
        Ok(match self {
            S::Atomic(_, P::Landing { land: l }) => {
                l.owner == cur
                    || (!Path::new(&l.owner).exists()
                        && git::head_symbolic_ref().as_deref() == Some(&l.transaction_ref))
            }
            _ => self.recovery_owner() == Some(cur.as_str()),
        })
    }
}

struct RefTx(String);
impl RefTx {
    fn new() -> Self {
        Self("start\n".into())
    }
    fn set(&mut self, name: &str, new: &str, old: Option<&str>) {
        let _ = match old {
            Some(o) => writeln!(self.0, "update {name} {new} {o}"),
            None => writeln!(self.0, "create {name} {new}"),
        };
    }
    fn del(&mut self, name: &str, old: &str) {
        let _ = writeln!(self.0, "delete {name} {old}");
    }
    fn phase(&mut self, phase: AtomicLandPhase, old: Option<&str>) -> Result<String> {
        let rec = AtomicLandRecord { version: 1, phase };
        let json = serde_json::to_string(&rec).context("Could not serialize Kite's land marker")?;
        let oid = git::stdin("hash-object -w --stdin", json.as_bytes())?;
        let oid = oid.trim();
        let no_oid = "Git did not return an object id for Kite's land marker";
        ensure!(!oid.is_empty(), "{no_oid}");
        self.set(LAND_STATE_REF, oid, old);
        Ok(oid.into())
    }
    fn rollback_pre(&mut self, expected: &str, prev: Option<&str>, msg: &str) -> Result<()> {
        match (git::check_ref(PRE_LAND_REF).as_deref(), prev) {
            (Some(c), Some(p)) if c == expected || c == p => self.set(PRE_LAND_REF, p, Some(c)),
            (None, Some(p)) => self.set(PRE_LAND_REF, p, None),
            (Some(c), None) if c == expected => self.del(PRE_LAND_REF, c),
            (None, None) => {}
            _ => bail!("{msg}"),
        }
        Ok(())
    }
    fn commit(mut self, clear_legacy: bool) -> Result<()> {
        self.0.push_str("prepare\ncommit\n");
        git::stdin("update-ref --stdin", self.0.as_bytes())?;
        if clear_legacy && git::local_config_may_hold("kite") {
            let _ = git::ok("config --local --remove-section kite.preland", &[]);
        }
        Ok(())
    }
}
fn check_ref(r: &str, sha: &str, msg: &str) -> Result<()> {
    ensure!(git::check_ref(r).as_deref() == Some(sha), "{msg}");
    Ok(())
}
pub(super) fn legacy_marker() -> (Option<String>, Option<String>, Option<String>) {
    let (mut b, mut h, mut w) = (None, None, None);
    let raw = git::local_config_may_hold("kite")
        .then(|| git::run("config --local -z --get-regexp", &[r"^kite\.preland\."]).ok())
        .flatten()
        .unwrap_or_default();
    for (k, v) in raw.split('\0').filter_map(|e| e.split_once('\n')) {
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k {
            PRE_LAND_BRANCH_KEY => b = Some(v.into()),
            PRE_LAND_HEAD_KEY => h = Some(v.into()),
            PRE_LAND_WORKTREE_KEY => w = Some(v.into()),
            _ => {}
        }
    }
    (b, h, w)
}
pub(super) fn pre_land_state() -> PreLandState {
    match read_atomic_land_record() {
        Ok(Some((oid, phase))) => S::Atomic(Some(oid), phase),
        Ok(None) => match legacy_marker() {
            (None, None, None) => S::Atomic(None, P::Empty),
            (b, h, w) => match (git::check_ref(PRE_LAND_REF), b, h, w) {
                (Some(pre_land_sha), Some(target), Some(landed_head), owner) => {
                    let keepalive_ref = String::new();
                    let land = CompletedLand {
                        pre_land_sha,
                        target,
                        owner,
                        landed_head,
                        keepalive_ref,
                    };
                    S::Atomic(None, P::Completed { land })
                }
                (Some(_), Some(_), None, Some(owner)) => S::LegacyInProgress(owner),
                _ => S::Inconsistent("Kite's rollback marker is incomplete".into()),
            },
        },
        Err(e) => S::Inconsistent(format!("{e:#}")),
    }
}
fn read_atomic_land_record() -> Result<Option<(String, AtomicLandPhase)>> {
    let out = git::stdin("cat-file --batch", format!("{LAND_STATE_REF}\n").as_bytes())
        .context("Could not read Kite's atomic land marker")?;
    let (hdr, json) = out.split_once('\n').unwrap_or((&out, ""));
    if hdr.ends_with(" missing") {
        return Ok(None);
    }
    let mut f = hdr.split(' ');
    let (Some(oid), Some("blob")) = (f.next(), f.next()) else {
        bail!("Kite's atomic land marker is not a blob")
    };
    let rec: AtomicLandRecord =
        serde_json::from_str(json).context("Kite's atomic land marker is not valid JSON")?;
    let v = rec.version;
    let ver = format!(
        "Kite's rollback marker has version {v}, but this Kite reads version 1; use the Kite that wrote it"
    );
    ensure!(v == 1, "{ver}");
    let ne = |xs: &[&str]| xs.iter().all(|s| !s.is_empty());
    let ok_done = |l: &CompletedLand| {
        ne(&[&l.pre_land_sha, &l.target, &l.landed_head]) && l.keepalive_ref.starts_with(KA_PREFIX)
    };
    let ok = match &rec.phase {
        P::Empty => true,
        P::Completed { land } => ok_done(land),
        P::Undoing {
            land,
            owner,
            from_head,
        } => ok_done(land) && ne(&[owner, from_head]),
        P::Landing { land: l } => {
            let prev = match &l.previous {
                St::Empty => true,
                St::Completed { land } => ok_done(land),
            };
            ne(&[&l.pre_land_sha, &l.target, &l.owner])
                && l.transaction_ref.starts_with(TRANSACTION_REF_PREFIX)
                && l.keepalive_ref.starts_with(KA_PREFIX)
                && prev
        }
    };
    ensure!(ok, "Kite's rollback marker is incomplete");
    Ok(Some((oid.into(), rec.phase)))
}
pub(super) fn unique_kite_ref(prefix: &str) -> String {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let ns = since.map_or(0, |d| d.subsec_nanos());
    let ts = clock::now().strftime("%Y%m%d%H%M%S");
    format!("{prefix}{ts}-{}-{ns}", std::process::id())
}
pub(super) fn install_in_progress_marker(
    state: PreLandState,
    old_pre: Option<&str>,
    pre: &str,
    target: &str,
    owner: &str,
    tx_ref: &str,
) -> Result<(String, LandingLand)> {
    let (old_oid, recorded) = match state {
        S::Atomic(oid, P::Empty) => (oid, None),
        S::Atomic(oid, P::Completed { land }) => (oid, Some(land)),
        _ => bail!("Kite's rollback marker is not settled; no history changed"),
    };
    let bad = "Kite generated an invalid land transaction ref";
    let id = tx_ref.strip_prefix(TRANSACTION_REF_PREFIX).context(bad)?;
    let (ka, prev_ka) = (
        format!("{KA_PREFIX}{id}"),
        format!("{KA_PREFIX}{id}-previous"),
    );
    let (previous, create_prev) = match recorded {
        None => (St::Empty, None),
        Some(mut land) => {
            let c = land.keepalive_ref.is_empty().then(|| {
                land.keepalive_ref = prev_ka.clone();
                land.pre_land_sha.clone()
            });
            (St::Completed { land }, c)
        }
    };
    let l = LandingLand {
        pre_land_sha: pre.into(),
        target: target.into(),
        owner: owner.into(),
        transaction_ref: tx_ref.into(),
        keepalive_ref: ka.clone(),
        previous,
    };
    let mut tx = RefTx::new();
    let oid = tx.phase(
        P::Landing {
            land: Box::new(l.clone()),
        },
        old_oid.as_deref(),
    )?;
    tx.set(tx_ref, pre, None);
    tx.set(&ka, pre, None);
    if let Some(sha) = create_prev {
        tx.set(&prev_ka, &sha, None);
    }
    tx.set(PRE_LAND_REF, pre, old_pre);
    let err = "Could not install rollback state; no history changed";
    tx.commit(old_oid.is_none()).context(err)?;
    Ok((oid, l))
}
pub(super) fn record_landed_head(oid: &str, l: &LandingLand, landed_head: &str) -> Result<()> {
    #[cfg(test)]
    if FAIL_LANDED_HEAD_WRITE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        bail!("injected landed-head marker failure");
    }
    let land = CompletedLand {
        pre_land_sha: l.pre_land_sha.clone(),
        target: l.target.clone(),
        owner: Some(l.owner.clone()),
        landed_head: landed_head.into(),
        keepalive_ref: l.keepalive_ref.clone(),
    };
    let mut tx = RefTx::new();
    tx.phase(P::Completed { land }, Some(oid))?;
    tx.del(&l.transaction_ref, landed_head);
    if let St::Completed { land } = &l.previous {
        tx.del(&land.keepalive_ref, &land.pre_land_sha);
    }
    tx.commit(false)
}
pub(super) fn restore_previous_marker(oid: &str, l: &LandingLand) -> Result<()> {
    let (phase, prev_pre) = match &l.previous {
        St::Empty => (P::Empty, None),
        St::Completed { land } => {
            let m = "The previous land's keepalive ref moved; recovery stopped safely";
            check_ref(&land.keepalive_ref, &land.pre_land_sha, m)?;
            (
                P::Completed { land: land.clone() },
                Some(land.pre_land_sha.as_str()),
            )
        }
    };
    let m = "Kite's current land keepalive ref moved; recovery stopped safely";
    check_ref(&l.keepalive_ref, &l.pre_land_sha, m)?;
    let mut tx = RefTx::new();
    tx.phase(phase, Some(oid))?;
    if let Some(tip) = git::check_ref(&l.transaction_ref) {
        tx.del(&l.transaction_ref, &tip);
    }
    tx.del(&l.keepalive_ref, &l.pre_land_sha);
    let m = "Kite's rollback ref moved during recovery; it was left untouched";
    tx.rollback_pre(&l.pre_land_sha, prev_pre, m)?;
    tx.commit(false)
}
pub(crate) fn undo() -> Result<()> {
    git::ensure_no_git_operation("kt undo")?;
    let state = pre_land_state();
    match &state {
        S::LegacyInProgress(owner) => {
            let other = format!(
                "An interrupted `kt land` belongs to another worktree ({owner}). Run `kt undo` there instead."
            );
            ensure!(state.owned()?, "{other}");
            bail!(
                "This legacy interrupted land belongs to worktree {owner}, but has no exact transaction ref. Inspect `{PRE_LAND_REF}` before recovering it manually."
            );
        }
        S::Atomic(Some(oid), P::Landing { land: l }) => {
            let other = format!(
                "A `kt land` is running or was interrupted in another worktree ({}). Let it finish, or run `kt undo` there if it was interrupted; this worktree was not changed.",
                l.owner
            );
            ensure!(state.owned()?, "{other}");
            let target = if l.target == DETACHED_TARGET {
                Head::Detached(l.pre_land_sha.clone())
            } else {
                Head::Branch(l.target.clone())
            };
            remove_abandoned_checkout(&l.transaction_ref);
            let h = restore_head(&target, &l.pre_land_sha, &l.transaction_ref);
            h.context("Could not recover the interrupted land")?;
            let m =
                "The interrupted land was restored, but Kite could not clear its recovery marker";
            restore_previous_marker(oid, l).context(m)?;
            let desc = git::head_position().unwrap_or(target).describe();
            say!(ok "Recovered interrupted land - back on {desc} with every save intact");
            stash::restore()?;
            return Ok(());
        }
        S::Atomic(_, P::Undoing { .. }) => return undo_last_land(state),
        S::Inconsistent(p) => bail!(
            "{p}, so it cannot be undone safely. Inspect `{PRE_LAND_REF}` and `{LAND_STATE_REF}`."
        ),
        _ => {}
    }
    if stash::restore()? {
        return Ok(());
    }
    if git::check_ref("HEAD").is_none() {
        say!(note "Nothing to undo - no commits yet");
        return Ok(());
    }
    let subject = git::run("log -1 --pretty=%s", &[]).unwrap_or_default();
    if git::is_save_subject(&subject) {
        if let Some(parent) = git::check_ref("HEAD~1") {
            git::ok("reset --mixed", &[&parent])?;
        } else {
            git::ensure_root_commit("HEAD")?;
            let head = git::trim("rev-parse HEAD", &[])?;
            let Head::Branch(b) = git::head_position()? else {
                let s = git::short_sha(&head);
                bail!(
                    "{s} is the first commit in this repository and HEAD is detached, so there is nothing to move it back to. Run `git switch -c <name>` first, then `kt undo`."
                );
            };
            git::ok("read-tree --empty", &[])?;
            git::ok("update-ref -d", &[&format!("refs/heads/{b}"), &head])?;
        }
        say!(ok "Undid {} {}", visible(subject.trim()).bold(), "- your changes are back in the working tree".dimmed());
        return Ok(());
    }
    undo_last_land(state)
}
fn undo_last_land(state: PreLandState) -> Result<()> {
    let tx = match state {
        S::Atomic(_, P::Empty) => {
            say!(note "{}", "Nothing to undo - no quicksave on top and no land recorded".dimmed());
            return Ok(());
        }
        S::Atomic(oid, P::Completed { land }) => {
            let from = guard_undo_target(&git::head_position()?, &land)?;
            let dirty = "Working directory is not clean. Please `kt` your changes or stash them before undoing.";
            ensure!(git::is_clean()?, "{dirty}");
            begin_completed_undo(oid, land, &from)?
        }
        S::Atomic(
            Some(state_oid),
            P::Undoing {
                land,
                owner,
                from_head,
            },
        ) => {
            let other = format!(
                "An interrupted `kt undo` belongs to another worktree ({owner}). Finish it there instead."
            );
            ensure!(owner == git::current_worktree_key()?, "{other}");
            UndoTx {
                state_oid,
                land,
                owner,
                from_head,
            }
        }
        _ => bail!("Recover the interrupted land before undoing a completed one"),
    };
    restore_completed_land(&tx)?;
    let land = &tx.land;
    let m = "The completed land's keepalive ref moved; undo state was preserved";
    check_ref(&land.keepalive_ref, &land.pre_land_sha, m)?;
    let mut rtx = RefTx::new();
    rtx.phase(P::Empty, Some(&tx.state_oid))?;
    rtx.del(&land.keepalive_ref, &land.pre_land_sha);
    let m = "Kite's rollback ref moved; undo state was preserved";
    rtx.rollback_pre(&land.pre_land_sha, None, m)?;
    let err = "History was restored, but undo state could not be cleared";
    rtx.commit(false).context(err)?;
    say!(ok "Restored pre-land saves");
    if land.target != DETACHED_TARGET && git::has_remote() {
        revert_published_land(&land.target, land);
    }
    Ok(())
}
fn revert_published_land(branch: &str, land: &CompletedLand) {
    if git::is_ancestor(&land.landed_head, &land.pre_land_sha) {
        return;
    }
    let remote = match git::check_ref(&format!("refs/remotes/origin/{branch}")) {
        Some(t) => Ok(Some(t)),
        None => still(format!("Checking origin/{branch}"), || {
            git::origin_branch_tip(branch)
        }),
    };
    let remote = match remote {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(e) => {
            say!(warn "Could not check `origin/{branch}`, so it was left untouched: {}", flatten_error(&format!("{e:#}")));
            return;
        }
    };
    if remote != land.landed_head {
        if git::is_ancestor(&land.landed_head, &remote) {
            say!(warn "`origin/{branch}` has commits on top of the land, so it was left untouched");
        }
        return;
    }
    let lease = format!(
        "--force-with-lease=refs/heads/{branch}:{}",
        land.landed_head
    );
    let spec = format!("{}:refs/heads/{branch}", land.pre_land_sha);
    let push = || git::ok("push", &[&lease, "origin", &spec]);
    match still(format!("Restoring origin/{branch}"), push) {
        Ok(()) => say!(ok "Restored the saves on `origin/{branch}`"),
        Err(e) if remote_moved(&e) => {
            say!(warn "`origin/{branch}` moved since it was last fetched, so it was left untouched")
        }
        Err(e) => {
            say!(warn "Could not restore `origin/{branch}`: {}", flatten_error(&format!("{e:#}")))
        }
    }
}
fn guard_undo_target(head: &Head, rec: &CompletedLand) -> Result<String> {
    let landed = &rec.landed_head;
    let recover = || match rec.target.as_str() {
        DETACHED_TARGET => {
            format!("Check that commit out again with `git switch --detach {landed}`")
        }
        b => format!("Run `git switch {b}` first"),
    };
    if rec.target != head.land_key() {
        let exp = if rec.target == DETACHED_TARGET {
            "a detached HEAD".into()
        } else {
            format!("`{}`", rec.target)
        };
        let (h, hint) = (head.describe(), recover());
        bail!(
            "The last land was on {exp}, but you are on {h}. {hint} - undoing here would reset unrelated history."
        );
    }
    if matches!(head, Head::Detached(_)) {
        let owner = rec.owner.as_deref().with_context(|| {
            format!("The last detached land has no worktree recorded, so Kite cannot undo it safely. {} and inspect it before retrying.", recover())
        })?;
        let other = format!(
            "The last detached land belongs to another worktree. Run `kt undo` there instead; its landed commit is recorded at {landed}."
        );
        ensure!(owner == git::current_worktree_key()?, "{other}");
    }
    let cur = git::trim("rev-parse HEAD", &[])?;
    if cur == *landed {
        return Ok(cur);
    }
    let ok_hist = !matches!(head, Head::Detached(_)) || git::is_ancestor(landed, "HEAD");
    let gone = format!(
        "You are no longer on the history produced by the last detached land. Return to it with `git switch --detach {landed}`, then run `kt undo` again."
    );
    ensure!(ok_hist, "{gone}");
    let n = git::trim("rev-list --count", &[&format!("{landed}..HEAD")])?;
    let err = "Could not count the commits made since the land";
    let added: usize = n.parse().context(err)?;
    let (h, c) = (head.describe(), pluralize(added, "commit"));
    let msg = format!("{h} has moved since that land. Undo will discard {c} made since. Continue?");
    ensure!(confirm(&msg)?, "Undo cancelled - nothing changed");
    Ok(cur)
}
pub(super) fn begin_completed_undo(
    old_oid: Option<String>,
    mut land: CompletedLand,
    from_head: &str,
) -> Result<UndoTx> {
    let owner = git::current_worktree_key()?;
    let create_ka = land.keepalive_ref.is_empty();
    // Look on disk: Git hides an ignored file from its status, then overwrites it.
    let list_on_disk = git::repo_root()?
        .join(git::LIST_FILE)
        .symlink_metadata()
        .is_ok();
    if list_on_disk || !create_ka {
        let list = git::LIST_FILE;
        let saves = [&land.keepalive_ref, &land.pre_land_sha][usize::from(create_ka)];
        let ask = format!("{saves}\n{saves}:{list}\n{from_head}:{list}\n");
        let found = git::stdin("cat-file --batch-check=%(objectname)", ask.as_bytes())?;
        let found: Vec<&str> = found.lines().collect();
        let [tip, saved, landed] = found[..] else {
            bail!("Git did not say what the saves hold; undo stopped safely")
        };
        let m = "The completed land's keepalive ref moved; undo stopped safely";
        ensure!(tip == land.pre_land_sha, "{m}");
        let missing = |object: &str| object.ends_with(" missing");
        let in_the_way = "The saves to restore include `LIST.md`, and an untracked `LIST.md` is in its place. Move yours aside, then run `kt undo` again. Nothing was changed.";
        let replaces_list = list_on_disk && missing(landed) && !missing(saved);
        ensure!(!replaces_list, "{in_the_way}");
    }
    if create_ka {
        land.keepalive_ref = unique_kite_ref("refs/kite/keepalive/undo-");
    }
    let mut tx = RefTx::new();
    let phase = P::Undoing {
        land: land.clone(),
        owner: owner.clone(),
        from_head: from_head.into(),
    };
    let state_oid = tx.phase(phase, old_oid.as_deref())?;
    if create_ka {
        tx.set(&land.keepalive_ref, &land.pre_land_sha, None);
    }
    let err = "Could not reserve the completed land for undo";
    tx.commit(old_oid.is_none()).context(err)?;
    Ok(UndoTx {
        state_oid,
        land,
        owner,
        from_head: from_head.into(),
    })
}
pub(super) fn restore_completed_land(tx: &UndoTx) -> Result<()> {
    let other = "This undo transaction belongs to another worktree";
    ensure!(tx.owner == git::current_worktree_key()?, "{other}");
    let (pre, detached) = (
        tx.land.pre_land_sha.as_str(),
        tx.land.target == DETACHED_TARGET,
    );
    let branch_ref = format!("refs/heads/{}", tx.land.target);
    let label = format!("`{}`", tx.land.target);
    let (ref_name, label, expected_sym) = match detached {
        true => ("HEAD", "Detached HEAD", None),
        false => (
            branch_ref.as_str(),
            label.as_str(),
            Some(branch_ref.as_str()),
        ),
    };
    if git::head_symbolic_ref().as_deref() != expected_sym {
        let msg = if detached {
            "This detached undo is no longer on a detached HEAD; the current checkout was left untouched".into()
        } else {
            format!("This undo is no longer checked out on {label}; the branch was left untouched")
        };
        bail!("{msg}");
    }
    let miss = if detached {
        "The detached HEAD no longer resolves".into()
    } else {
        format!("{label} no longer exists")
    };
    let cur = git::check_ref(ref_name).context(miss)?;
    if cur != pre {
        let mv1 = format!("{label} moved after undo began; its newer value was left untouched");
        ensure!(cur == tx.from_head, "{mv1}");
        let cmd = ["update-ref", "update-ref --no-deref"][usize::from(detached)];
        let mv2 = if detached {
            "Detached HEAD moved during undo and was left untouched".into()
        } else {
            format!("{label} moved during undo and its newer value was left untouched")
        };
        git::ok(cmd, &[ref_name, pre, &tx.from_head]).context(mv2)?;
    }
    let m = "Could not restore the saved tree without overwriting local changes. Save them outside this worktree or stash them, then rerun `kt undo`";
    git::ok("read-tree -m -u", &[&tx.from_head, pre]).context(m)
}
pub(crate) fn recovery_blocks_commands() -> Result<bool> {
    let state = pre_land_state();
    if let S::Inconsistent(p) = &state {
        bail!("{p}. Run `kt undo` to inspect it before doing anything else.");
    }
    if state.owned()? {
        return Ok(true);
    }
    let st = "Uncommitted work that `kt land --allow-dirty` set aside is still stashed. Run `kt undo` to restore it before doing anything else.";
    ensure!(!stash::is_pending()?, "{st}");
    Ok(false)
}
pub(super) fn ensure_no_land_in_progress() -> Result<PreLandState> {
    let state = pre_land_state();
    if let S::Inconsistent(p) = &state {
        bail!("{p}. Inspect `{PRE_LAND_REF}` and `{LAND_STATE_REF}` before continuing.");
    }
    if let Some(owner) = state.recovery_owner() {
        let loc = ["another worktree", "this worktree"][usize::from(state.owned()?)];
        bail!(
            "An earlier `kt land` is still in progress in {loc} ({owner}). Run `kt undo` in its worktree before starting another land."
        );
    }
    Ok(state)
}
pub(super) fn restore_head(target: &Head, pre: &str, tx_ref: &str) -> Result<()> {
    let (tx_tip, sym, cur_head) = (
        git::check_ref(tx_ref),
        git::head_symbolic_ref(),
        git::check_ref("HEAD"),
    );
    let cur_branch = sym.as_deref().and_then(|h| h.strip_prefix("refs/heads/"));
    let on_tx = sym.as_deref() == Some(tx_ref);
    let detached = cur_branch.is_none()
        && cur_head
            .as_deref()
            .is_some_and(|h| h == pre || tx_tip.as_deref() == Some(h));
    let owned = on_tx
        || match target {
            Head::Branch(b) => cur_branch == Some(b.as_str()) || detached,
            Head::Detached(_) => detached,
        };
    let away = "This worktree moved away from Kite's recorded land transaction. Its current HEAD was left untouched.";
    ensure!(owned, "{away}");
    if let Head::Branch(b) = target {
        let r = format!("refs/heads/{b}");
        let cur = git::check_ref(&r).with_context(|| format!("`{b}` no longer exists"))?;
        if cur == pre {
            git::ok("update-ref", &[&r, pre, pre])?;
        } else if tx_tip.as_deref() == Some(cur.as_str()) {
            let mv = format!("`{b}` moved again during recovery and was left untouched");
            git::ok("update-ref", &[&r, pre, &cur]).context(mv)?;
        } else {
            bail!(
                "`{b}` moved to {cur} while Kite was landing. That newer value was left untouched."
            );
        }
    }
    if on_tx {
        let cmd = git::check_ref("HEAD").map_or("read-tree", |_| "reset --mixed");
        git::ok(cmd, &[pre])?;
    }
    let co = |args: &[&str]| git::ok("-c core.hooksPath=/dev/null checkout", args);
    match target {
        Head::Branch(b) if cur_branch == Some(b.as_str()) => git::ok("reset --mixed", &[pre]),
        Head::Branch(b) if branch_checked_out_elsewhere(b)? => {
            co(&["--detach", pre])?;
            say!(note "`{b}` is checked out in another worktree; recovery left this worktree detached at its saved commit");
            Ok(())
        }
        Head::Branch(b) => co(&[b]),
        Head::Detached(_) => {
            if !on_tx {
                git::ok("reset --mixed", &[pre])?;
            }
            co(&["--detach", pre])
        }
    }
}
pub(super) fn branch_checked_out_elsewhere(branch: &str) -> Result<bool> {
    let r = format!("refs/heads/{branch}");
    let out = git::run("worktree list --porcelain", &[])?;
    Ok(out
        .lines()
        .any(|l| l.strip_prefix("branch ") == Some(r.as_str())))
}
