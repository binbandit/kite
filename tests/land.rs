#[path = "../src/test_support.rs"]
#[allow(dead_code)]
mod support;

use std::{
    fs,
    io::Write,
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use support::*;

#[cfg(unix)]
const FMT_HOOK: &str = "printf 'formatted\\n' > tracked.txt\ngit add tracked.txt";
#[cfg(unix)]
const SED_HOOK: &str = "sed 's/^8$/eight/' tracked.txt > tracked.tmp && mv tracked.tmp tracked.txt && git add tracked.txt";
#[cfg(unix)]
const LOGGING_HOOK: &str = "#!/bin/sh\necho ran >> \"$HOOK_LOG\"\n";
#[cfg(unix)]
const REJECT_HOOK: &str = "#!/bin/sh\necho 'lint failed' >&2\nexit 1\n";

fn kt(repo: impl AsRef<Path>, args: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_kt"));
    c.args(args.split_whitespace()).current_dir(repo.as_ref());
    c
}
fn ai_cmd(repo: impl AsRef<Path>, args: &str, url: &str) -> Command {
    let mut c = kt(repo, args);
    c.env("KITE_OPENAI_URL", url)
        .env("KITE_OPENAI_API_KEY", "local-test-key");
    c.env("KITE_OPENAI_TIMEOUT_SECS", "10");
    c
}
fn run(repo: impl AsRef<Path>, args: &str) -> Output {
    kt(repo, args).output().unwrap()
}
fn ok(repo: impl AsRef<Path>, args: &str) -> String {
    let o = run(repo, args);
    assert_ok(&o);
    out(&o)
}
fn err(repo: impl AsRef<Path>, args: &str) -> String {
    let o = run(repo, args);
    assert!(!o.status.success(), "{}", out(&o));
    err_str(&o)
}
fn feed(mut cmd: Command, input: &[u8]) -> Output {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut c = cmd.spawn().unwrap();
    c.stdin.take().unwrap().write_all(input).unwrap();
    c.wait_with_output().unwrap()
}
fn no_ai(repo: impl AsRef<Path>, args: &str) -> Output {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    ai_cmd(repo, args, &url)
        .env("KITE_OPENAI_TIMEOUT_SECS", "1")
        .output()
        .unwrap()
}
fn save(r: &TempDir) {
    r.save("tracked.txt", "saved\n");
}
fn pending(r: &TempDir) -> bool {
    r.join(".git/kite-pending-work.json").exists()
}
fn has2(s: &str, a: &str, b: &str) {
    has_all(s, &[a, b]);
}
fn send_plan(s: TcpStream, msg: &str) {
    let v = serde_json::json!({"groups": [{"message": msg, "files": ["tracked.txt"]}]});
    respond_with_model_output(s, &v);
}
fn land_msg(
    r: impl AsRef<Path>,
    dirty: bool,
    msg: &'static str,
    during: impl FnOnce() + Send + 'static,
) -> Output {
    let args = ["land --yes", "land --yes --allow-dirty"][usize::from(dirty)];
    serve_ai(
        move |l| {
            let s = accept_ai_request(&l);
            during();
            send_plan(s, msg);
        },
        |url| ai_cmd(r, args, &url).output().unwrap(),
    )
}
fn land(r: impl AsRef<Path>, dirty: bool, during: impl FnOnce() + Send + 'static) -> Output {
    land_msg(r, dirty, "feat: landed", during)
}
fn land_ok(r: &TempDir, dirty: bool) -> String {
    let o = land(r, dirty, || {});
    assert_ok(&o);
    out(&o)
}
fn land_err(r: &TempDir, dirty: bool) -> String {
    let o = land(r, dirty, || {});
    assert!(!o.status.success(), "{}", out(&o));
    err_str(&o)
}
#[cfg(unix)]
fn hooked(h: &str) -> TempDir {
    let r = saved_repo();
    r.sh("pre-commit", h);
    r
}
#[cfg(unix)]
fn lines10(a: &str, b: &str) -> String {
    format!("1\n2\n3\n4\n5\n6\n7\n{a}\n9\n{b}\n")
}
/// Stage an edit to the line `SED_HOOK` rewrites, then take it back in the file: only the staging conflicts.
#[cfg(unix)]
fn stage_edit_hook_overrides(r: &TempDir) {
    r.stage("tracked.txt", &lines10("mine", "10"));
    r.write("tracked.txt", &lines10("8", "ten"));
}
#[cfg(unix)]
fn git_wrapper(script: &str) -> (TempDir, std::ffi::OsString, std::path::PathBuf) {
    let env_path = std::env::var_os("PATH").unwrap();
    let real = std::env::split_paths(&env_path)
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    let dir = TempDir::new("kite-git-wrap");
    write_exec(&dir, "git", script);
    let paths = std::iter::once(dir.path.clone()).chain(std::env::split_paths(&env_path));
    (dir, std::env::join_paths(paths).unwrap(), real)
}
fn make_dirty(r: &TempDir) -> String {
    r.stage("other.txt", "staged work\n");
    r.write("other.txt", "unstaged work\n");
    r.write("pending.txt", "untracked work\n");
    r.status()
}
fn assert_dirty_intact(r: &TempDir, status: &str) {
    assert!(r.status() == status && r.show(":other.txt") == "staged work\n");
    assert!(
        r.read("other.txt") == "unstaged work\n" && r.read("pending.txt") == "untracked work\n"
    );
}
fn cancelled(r: &TempDir) -> String {
    r.write("tracked.txt", "temporary work\n");
    ok(r, "");
    r.write("tracked.txt", "base\n");
    ok(r, "");
    r.head()
}
fn single_branch_repo() -> (TempDir, TempDir) {
    let (r, remote) = (init_repo(), TempDir::new("kite-single-branch"));
    remote.g("init --bare");
    let (base, p) = (r.branch(), remote.to_str().unwrap());
    r.git(&["remote", "add", "-t", &base, "origin", p]);
    r.push_to("origin", &base);
    r.g("switch -c feature");
    save(&r);
    (r, remote)
}
fn save_at(repo: &Path, minute: i64, name: &str) -> String {
    repo.g("add -A");
    let date = format!("@{} +0000", 1_790_000_000 + minute * 60);
    let msg = format!("[kite] save {name}");
    let mut c = Command::new("git");
    c.args(["commit", "-qm", &msg]).current_dir(repo);
    c.env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_DATE", &date);
    assert_ok(&c.output().unwrap());
    repo.head()
}
fn timed_saves(repo: &Path, minutes: &[i64]) -> Vec<String> {
    minutes
        .iter()
        .enumerate()
        .map(|(i, &m)| {
            repo.write(&format!("work/step_{i:02}.txt"), "done\n");
            repo.write("shared.txt", &format!("after step {i}\n"));
            save_at(repo, m, &i.to_string())
        })
        .collect()
}
fn landed_trees(r: &TempDir, base: &str) -> Vec<String> {
    let log = r.g(&format!("log --reverse --format=%T {base}..HEAD"));
    log.lines().map(str::to_string).collect()
}

struct FakeModel(String, Arc<AtomicBool>, std::thread::JoinHandle<usize>);
impl FakeModel {
    fn start(status: u16) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            let mut hs = Vec::new();
            while !stopping.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((s, _)) => hs.push(std::thread::spawn(move || answer(s, status))),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            let n = hs.len();
            hs.into_iter().for_each(|h| h.join().unwrap());
            n
        });
        Self(url, stop, srv)
    }
    fn land(&self, r: impl AsRef<Path>, args: &str) -> Output {
        self.cfg(kt(r, args)).output().unwrap()
    }
    fn cfg(&self, mut cmd: Command) -> Command {
        cmd.env("KITE_OPENAI_URL", &self.0)
            .env("KITE_OPENAI_API_KEY", "local-test-key");
        cmd.env("KITE_OPENAI_TIMEOUT_SECS", "10")
            .stdin(Stdio::null());
        cmd
    }
    fn finish(self) -> usize {
        self.1.store(true, Ordering::SeqCst);
        self.2.join().unwrap()
    }
}
fn fake_land(r: impl AsRef<Path>, status: u16, args: &str) -> (Output, usize) {
    let m = FakeModel::start(status);
    let o = m.land(r, args);
    (o, m.finish())
}
fn answer(mut stream: TcpStream, status: u16) {
    let req: serde_json::Value = serde_json::from_slice(&read_ai_request(&stream)).unwrap();
    let ctx: serde_json::Value = serde_json::from_str(req["input"].as_str().unwrap()).unwrap();
    let reply = if let Some(saves) = ctx["saves"].as_array() {
        let msgs: Vec<_> = saves
            .iter()
            .map(|s| {
                let f = s["changed_files"][0].as_str().unwrap();
                serde_json::json!({"id": s["id"], "message": format!("feat: change {f}")})
            })
            .collect();
        serde_json::json!({ "messages": msgs })
    } else {
        let p = ctx["history_slice"]["position"].as_u64();
        let msg = p.map_or_else(|| "feat: landed".into(), |p| format!("feat: window {p}"));
        serde_json::json!({"groups": [{"message": msg, "files": ctx["changed_files"]}]})
    };
    let body = match status {
        200 => serde_json::json!({ "output_text": reply.to_string() }).to_string(),
        _ => serde_json::json!({ "error": { "message": "Incorrect API key." } }).to_string(),
    };
    write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

#[cfg(unix)]
fn wait_and_kill_pg<T>(
    mut cmd: Command,
    ready: Option<&Path>,
    on_start: impl FnOnce() -> T + std::panic::UnwindSafe,
) -> Output {
    use std::os::unix::process::CommandExt;
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let child = cmd.spawn().unwrap();
    let reached = std::panic::catch_unwind(|| {
        let held = on_start();
        if let Some(p) = ready {
            let dl = std::time::Instant::now() + Duration::from_secs(20);
            while !p.exists() && std::time::Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(p.exists(), "CLI never reached the commit hook");
        }
        held
    });
    let pid = format!("-{}", child.id());
    let mut k = Command::new("/bin/kill");
    let killed = k.args(["-KILL", "--", &pid]).output().unwrap();
    let out = child.wait_with_output().unwrap();
    let _held = reached.unwrap();
    assert_ok(&killed);
    out
}

#[cfg(unix)]
fn kill_dirty_land(r: &TempDir, in_hook: bool) {
    let ready = r.join(".git/kite-test-hook-ready");
    let h = ": > .git/kite-test-hook-ready\nwhile :; do sleep 1; done";
    if in_hook {
        r.sh("pre-commit", h);
    }
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let cmd = ai_cmd(r, "land --allow-dirty --yes", &url);
    let o = wait_and_kill_pg(cmd, in_hook.then_some(ready.as_path()), || {
        let s = accept_ai_request(&l);
        if in_hook {
            send_plan(s, "feat: landed");
            None
        } else {
            Some(s)
        }
    });
    assert!(!o.status.success());
    if in_hook {
        r.rm(".git/hooks/pre-commit");
    }
}

#[test]
fn basic_land_undo_and_planning_guards() {
    let r = TempDir::new("kite-root-save");
    init_isolated_repo(&r);
    r.write("first.txt", "first snapshot\n");
    ok(&r, "");
    ok(&r, "undo");
    assert_eq!(r.g("ls-files --stage"), "");
    r.write("first.txt", "latest work\n");
    r.write("second.txt", "new file\n");
    ok(&r, "");
    assert_eq!(r.show("HEAD:first.txt"), "latest work\n");
    assert_eq!(r.show("HEAD:second.txt"), "new file\n");
    assert!(r.clean());
    let r = init_repo();
    let (base, saves, branch) = (r.head(), cancelled(&r), r.sym());
    assert_ok(&no_ai(&r, "land --yes"));
    assert!(r.head() == base && r.sym() == branch && r.clean());
    ok(&r, "undo");
    assert!(r.head() == saves && r.clean());
    let r = init_root_kite_repo();
    r.rm("tracked.txt");
    ok(&r, "");
    let (saves, branch) = (r.head(), r.sym());
    assert_ok(&no_ai(&r, "land --yes --tag PROJ-123"));
    assert_eq!(r.g("rev-list --count HEAD").trim(), "1");
    assert_eq!(r.log1(), "chore: empty initial snapshot [PROJ-123]");
    assert!(r.g("ls-tree --name-only HEAD").is_empty() && r.sym() == branch);
    ok(&r, "undo");
    assert!(r.head() == saves && r.clean());
    let r = init_repo();
    let status = make_dirty(&r);
    has(&ok(&r, "land --allow-dirty"), "nothing to land");
    assert_dirty_intact(&r, &status);
    assert_eq!(r.g("stash list"), "");
    let r = saved_repo();
    let (saved, status) = (r.head(), make_dirty(&r));
    let mut cmd = kt(&r, "land --allow-dirty");
    clear_ai_env(&mut cmd, false);
    let o = feed(cmd, b"feat: manual\nn\n");
    assert_ok(&o);
    has(&out(&o), "Aborted");
    assert!(r.head() == saved && r.g("stash list").is_empty());
    assert_dirty_intact(&r, &status);
    let r = saved_repo();
    let (head, p) = (r.head(), r.path.clone());
    let o = land(&r, false, move || p.write("tracked.txt", "unsaved\n"));
    assert!(!o.status.success() && r.head() == head && r.read("tracked.txt") == "unsaved\n");
    has(&err_str(&o), "worktree changed");
    let r = saved_repo();
    let p = r.path.clone();
    let o = land(&r, false, move || {
        p.commit("other.txt", "new commit\n", "feat: new work")
    });
    assert!(!o.status.success() && r.log1() == "feat: new work" && r.clean());
    has(&err_str(&o), "HEAD changed");
    let r = saved_repo();
    let status = make_dirty(&r);
    let s = land_ok(&r, true);
    assert_dirty_intact(&r, &status);
    has(&r.g("stash list"), "kt land temporary work");
    has(&s, "Backup retained in `git stash`");
    for base_url in [None, Some("https://api.openai.com/v1")] {
        let r = saved_repo();
        let mut cmd = kt(&r, "land --yes");
        clear_ai_env(&mut cmd, true);
        if let Some(u) = base_url {
            cmd.env("OPENAI_BASE_URL", u);
        }
        cmd.env("AI_GATEWAY_API_KEY", "gateway-key")
            .env("HTTPS_PROXY", "http://127.0.0.1:9");
        let o = cmd.output().unwrap();
        assert!(!o.status.success(), "{base_url:?}");
        let msg = "AI_GATEWAY_API_KEY is only used together with a base URL";
        has(&out(&o), msg);
    }
    let r = init_repo();
    r.cfg("commit.cleanup", "strip");
    save(&r);
    let msg = "# tracked.txt\n[kite] save 12:00:00\n\n# Why\n\nThe body.";
    assert_ok(&land_msg(&r, false, msg, || {}));
    assert_eq!(r.g("log -1 --format=%B").trim_end(), msg);
    let r = saved_repo();
    let status = make_dirty(&r);
    let o = serve_ai(
        |l| send_plan(accept_ai_request(&l), "feat: landed"),
        |url| {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            let mut c = ai_cmd(&r, "land --yes --allow-dirty", &url);
            c.stdout(writer).output().unwrap()
        },
    );
    assert_ok(&o);
    assert_eq!(r.log1(), "feat: landed");
    assert_dirty_intact(&r, &status);
    let r = saved_repo();
    land_ok(&r, false);
    let blob = r.g("cat-file blob refs/kite/land_state");
    let mut rec: serde_json::Value = serde_json::from_str(&blob).unwrap();
    rec["phase"] = "undoing".into();
    rec["from_head"] = r.head().into();
    rec["owner"] = rec["land"]["owner"].clone();
    r.uref("refs/kite/land_state", &r.hash(rec.to_string().as_bytes()));
    r.write("tracked.txt", "work after crash\n");
    ok(&r, "undo");
    assert_eq!(r.read("tracked.txt"), "work after crash\n");
}

#[test]
fn repo_safety_checks() {
    let r = init_repo();
    r.write("tracked.txt", "work\n");
    let mut c = kt(&r, "");
    c.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let o = c.env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(!o.status.success() && !out(&o).contains("Usage:"));
    has(&err_str(&o), "dubious ownership");
    let (origin, shallow) = (saved_repo(), TempDir::new("kite-shallow"));
    let url = format!("file://{}", origin.display());
    shallow.git(&["clone", "-q", "--depth", "1", &url, "clone"]);
    let clone = shallow.join("clone");
    let head = clone.head();
    for cmd in ["land --yes", "undo"] {
        let o = no_ai(&clone, cmd);
        assert!(!o.status.success(), "kt {cmd} should refuse");
        has(&err_str(&o), "git fetch --unshallow");
        assert!(clone.head() == head && clone.clean());
    }
    ok(&clone, "");
    let (lib, r) = (init_repo(), init_repo());
    lib.ce("feat: second");
    r.clone_in(&lib, "vendor/lib");
    has(&ok(&r, ""), "`vendor/lib` is a Git repository of its own");
    assert!(r.g("ls-tree HEAD vendor/lib").starts_with("160000 commit"));
    r.join("vendor/lib").co("HEAD~1");
    assert!(!ok(&r, "").contains("vendor/lib"));
    r.clone_in(&lib, "chosen");
    r.g("add chosen");
    assert!(!ok(&r, "").contains("chosen"));
}

#[test]
fn remote_publish_and_undo_interactions() {
    let dead_ai = |r: &TempDir, a| {
        let mut c = kt(r, a);
        assert_ok(
            &c.env("KITE_OPENAI_URL", "http://127.0.0.1:9")
                .output()
                .unwrap(),
        );
    };
    let local_undo = |r: &TempDir| {
        let s = ok(r, "undo");
        assert_eq!(s.lines().count(), 1, "{s}");
        has(&s, "Restored pre-land saves");
    };
    let (r, remote, branch) = origin_repo();
    save(&r);
    let saved = r.head();
    land_ok(&r, false);
    let landed = r.head();
    r.push_to("origin", &branch);
    r.commit("other.txt", "teammate work\n", "feat: teammate work");
    r.push_to("origin", &branch);
    let newer = r.head();
    r.g(&format!("reset --hard {landed}"));
    has(&ok(&r, "undo"), "left untouched");
    assert!(r.head() == saved && remote.rev(&branch) == newer);
    let (r, remote, branch) = origin_repo();
    let published = remote.rev(&branch);
    save(&r);
    let saved = r.head();
    land_ok(&r, false);
    local_undo(&r);
    assert_eq!(remote.rev(&branch), published);
    land_ok(&r, false);
    ok(&r, "publish");
    has(&ok(&r, "undo"), "Restored the saves on `origin/");
    assert!(r.head() == saved && remote.rev(&branch) == saved);
    let (r, remote) = single_branch_repo();
    let saved = r.head();
    land_ok(&r, false);
    local_undo(&r);
    land_ok(&r, false);
    ok(&r, "publish");
    assert_eq!(r.g("for-each-ref refs/remotes/origin/feature"), "");
    has(&ok(&r, "undo"), "Restored the saves on `origin/feature`");
    assert_eq!(remote.rev("feature"), saved);
    let (r, remote) = single_branch_repo();
    r.push_to("origin", "feature");
    assert_eq!(r.g("for-each-ref refs/remotes/origin/feature"), "");
    land_ok(&r, false);
    ok(&r, "publish");
    assert_eq!(remote.rev("feature"), r.head());
    let (r, remote) = single_branch_repo();
    r.push_to("origin", "feature");
    let other = TempDir::new("kite-other-machine");
    let clone = other.join("clone");
    let (u, d) = (remote.to_str().unwrap(), clone.to_str().unwrap());
    other.git(&["clone", "-q", "--template=", "--branch", "feature", u, d]);
    clone.stage("other.txt", "work from another machine\n");
    clone.cfg("user.name", "Other");
    clone.cfg("user.email", "other@example.com");
    clone.cfg("commit.gpgsign", "false");
    clone.cm("[kite] save 13:00:00");
    clone.push_to("origin", "feature");
    let theirs = remote.rev("feature");
    land_ok(&r, false);
    let o = feed(kt(&r, "publish"), b"n\n");
    assert!(!o.status.success() && remote.rev("feature") == theirs);
    has(&out(&o), "Publishing will discard them");
    let (r, remote, _) = origin_repo();
    r.g("switch -q -c feature");
    let base = r.head();
    r.commit("human.txt", "a teammate's work\n", "feat: human work");
    save(&r);
    r.g("push -q -u origin feature");
    let published = remote.rev("feature");
    land_ok(&r, false);
    r.g(&format!("reset -q --hard {base}"));
    let o = feed(kt(&r, "publish"), b"n\n");
    assert!(!o.status.success() && remote.rev("feature") == published);
    has(&out(&o), "feat: human work");
    let (r, remote, branch) = origin_repo();
    let (published, saves) = (remote.rev(&branch), cancelled(&r));
    dead_ai(&r, "land --yes");
    assert_eq!(r.head(), published);
    local_undo(&r);
    assert!(r.head() == saves && remote.rev(&branch) == published);
    let (r, remote, branch) = origin_repo();
    let (base, saves) = (remote.rev(&branch), cancelled(&r));
    ok(&r, "publish");
    dead_ai(&r, "land --yes --push");
    assert_eq!(remote.rev(&branch), base);
    ok(&r, "undo");
    assert!(r.head() == saves && remote.rev(&branch) == base);
    ok(&r, "publish");
    assert_eq!(remote.rev(&branch), saves);
    let (r, remote, branch) = origin_repo();
    let base = remote.rev(&branch);
    r.write("tracked.txt", "temporary work\n");
    ok(&r, "");
    r.push_to("origin", &branch);
    remote.uref(&format!("refs/heads/{branch}"), &base);
    r.g("fetch -q origin");
    r.write("tracked.txt", "base\n");
    ok(&r, "");
    let saves = r.head();
    dead_ai(&r, "land --yes");
    ok(&r, "undo");
    assert!(r.head() == saves && remote.rev(&branch) == base);
    ok(&r, "publish");
    assert_eq!(remote.rev(&branch), saves);
    let (r, remote, base) = origin_repo();
    let base_tip = remote.rev(&base);
    r.g("fetch -q origin");
    r.cfg("push.default", "upstream");
    r.g(&format!("switch -q -c feature --track origin/{base}"));
    r.g("tag feature");
    save(&r);
    land_ok(&r, false);
    ok(&r, "publish");
    assert!(remote.rev("refs/heads/feature") == r.head() && remote.rev(&base) == base_tip);
    let (r, remote, _) = origin_repo();
    r.g("switch -q -c feature");
    save(&r);
    ok(&r, "publish");
    remote.g("update-ref -d refs/heads/feature");
    land_ok(&r, false);
    has(&err(&r, "publish"), "`git fetch --prune origin`");
    r.g("fetch -q --prune origin");
    ok(&r, "publish");
    assert_eq!(remote.rev("feature"), r.head());
}

#[test]
fn windowed_and_per_save_lands() {
    let r = init_repo();
    let base = r.head();
    let mins: Vec<i64> = (0..10).chain((0..20).map(|m| 130 + m)).collect();
    let (saves, branch) = (timed_saves(&r, &mins), r.sym());
    let (o, reqs) = fake_land(&r, 200, "land --yes --granularity fine");
    assert_ok(&o);
    has2(
        &out(&o),
        "Plan: 30 saves → 3 commits in 3 windows",
        "Saves 11-22",
    );
    assert_eq!(reqs, 3);
    let log = r.g(&format!("log --reverse --format=%s {base}..HEAD"));
    assert_eq!(log, "feat: window 1\nfeat: window 2\nfeat: window 3\n");
    let exp = [&saves[9], &saves[21], &saves[29]].map(|s| r.tree_of(s));
    assert!(landed_trees(&r, &base) == exp && r.sym() == branch && r.clean());
    assert_eq!(r.g("worktree list").lines().count(), 1);
    ok(&r, "undo");
    assert_eq!(r.head(), saves[29]);
    let r = init_repo();
    let (base, saves) = (r.head(), timed_saves(&r, &(0..10).collect::<Vec<_>>()));
    r.write("pending.txt", "uncommitted work\n");
    let (o, reqs) = fake_land(&r, 200, "land -y -g per-save --allow-dirty --tag PROJ-7");
    assert_ok(&o);
    has(&out(&o), "Plan: 10 saves → 10 commits, one per save");
    assert_eq!(reqs, 2);
    let exp: Vec<_> = saves.iter().map(|s| r.tree_of(s)).collect();
    assert_eq!(landed_trees(&r, &base), exp);
    let subs = r.g(&format!("log --reverse --format=%s {base}..HEAD"));
    assert_eq!(
        subs.lines().next(),
        Some("feat: change shared.txt [PROJ-7]")
    );
    assert!(!subs.contains("[kite] save") && r.read("pending.txt") == "uncommitted work\n");
    let r = init_repo();
    let saves = timed_saves(&r, &[0, 1, 2]);
    for args in ["land -g fine", "land --yes -g per-save"] {
        let (o, _) = fake_land(&r, 401, args);
        assert!(!o.status.success() && !out(&o).contains("commit message"));
        has2(
            &err_str(&o),
            "AI planning failed for saves",
            "check the API key",
        );
        assert!(r.head() == saves[2] && r.clean());
    }
    let (lib, r) = (init_repo(), init_repo());
    let mut commits = Vec::new();
    for l in ["second", "third"] {
        lib.ce(&format!("feat: {l}"));
        commits.push(lib.head());
    }
    r.clone_in(&lib, "module");
    let module = r.join("module");
    module.co("HEAD~2");
    r.g("add module");
    r.cm("chore: add module");
    let base = r.head();
    module.co(&commits[0]);
    r.write("notes.txt", "moved the module\n");
    let s0 = save_at(&r, 0, "1");
    module.co(&commits[1]);
    r.clone_in(&lib, "extra");
    let s1 = save_at(&r, 120, "2");
    r.g("rm -q --cached extra");
    fs::remove_dir_all(r.join("extra")).unwrap();
    r.write("notes.txt", "dropped the extra module\n");
    let saves = [s0, s1, save_at(&r, 121, "3")];
    let trees: Vec<_> = saves.iter().map(|s| r.tree_of(s)).collect();
    for (g, exp) in [
        ("fine", vec![trees[0].clone(), trees[2].clone()]),
        ("per-save", trees),
    ] {
        assert_ok(&fake_land(&r, 200, &format!("land --yes -g {g}")).0);
        assert_eq!(landed_trees(&r, &base), exp, "{g}");
        assert!(r.clean(), "{g}");
        ok(&r, "undo");
        assert_eq!(r.head(), saves[2]);
    }
    let r = init_repo();
    timed_saves(&r, &[0, 1]);
    r.cfg("core.hooksPath", ".githooks");
    assert_ok(&fake_land(&r, 200, "land --yes -g fine").0);
}

#[test]
fn dirty_restore_untracking_and_submodules() {
    let r = init_repo();
    r.write("config.txt", "committed\n");
    r.write("dir/inner.txt", "committed\n");
    r.ca("chore: add config");
    save(&r);
    r.g("rm -q --cached config.txt");
    r.write("config.txt", "kept and edited\n");
    fs::remove_dir_all(r.join("dir")).unwrap();
    r.write("dir", "now a file\n");
    let status = r.status();
    has(&land_err(&r, true), "\"config.txt\" and 1 other path");
    assert!(pending(&r));
    r.rm("config.txt");
    fs::remove_dir_all(r.join("dir")).unwrap();
    let s = ok(&r, "undo");
    has2(
        &s,
        "Restored your uncommitted work and staging",
        "left `config.txt` as it found it",
    );
    assert!(r.status() == status && r.read("config.txt") == "kept and edited\n");
    assert!(r.read("dir") == "now a file\n" && !pending(&r));
    let (lib, r) = (init_repo(), init_repo());
    lib.ce("feat: second");
    let (tip, url) = (lib.head(), lib.to_str().unwrap());
    let add_sub = |n| {
        r.git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            url,
            n,
        ])
    };
    add_sub("lib");
    r.join("lib").co("HEAD~1");
    r.g("add lib");
    r.cm("chore: add lib");
    save(&r);
    r.join("lib").co(&tip);
    r.g("add lib");
    add_sub("added");
    r.write("pending.txt", "untracked work\n");
    let status = r.status();
    let o = land(&r, true, || {});
    assert!(!err_str(&o).contains("remain in stash") && r.status() == status && !pending(&r));
}

#[test]
fn sparse_checkout_lands() {
    let setup = |r: &TempDir| {
        r.write("kept/in.txt", "base\n");
        r.write("left-out/out.txt", "base\n");
        r.ca("chore: add directories");
    };
    let save_outside = |r: &TempDir| {
        setup(r);
        r.g("sparse-checkout set --cone kept");
        r.write("left-out/out.txt", "saved\n");
        r.g("add --sparse left-out/out.txt");
        r.cm("[kite] save 12:00:00");
        let saved = r.head();
        r.write("left-out/out.txt", "saved\nedited since\n");
        r.write("kept/in.txt", "edited\n");
        r.write("left-out/loose.txt", "untracked\n");
        (saved, r.status())
    };
    let check_outside = |r: &TempDir, status: &str| {
        assert!(r.status() == status && r.read("kept/in.txt") == "edited\n");
        assert_eq!(r.read("left-out/out.txt"), "saved\nedited since\n");
        assert_eq!(r.read("left-out/loose.txt"), "untracked\n");
    };
    let r = init_repo();
    setup(&r);
    r.write("kept/in.txt", "saved\n");
    r.write("left-out/out.txt", "saved\n");
    r.cam("[kite] save 12:00:00");
    let saved = r.head();
    r.g("sparse-checkout set --cone kept");
    let o = no_ai(&r, "land --yes");
    assert!(!o.status.success());
    has2(&err_str(&o), "\"left-out/out.txt\"", "--granularity fine");
    assert!(r.head() == saved && r.clean());
    let r = init_repo();
    let (saved, status) = save_outside(&r);
    let m = FakeModel::start(200);
    let o = m.land(&r, "land --yes --allow-dirty");
    assert!(!o.status.success() && r.head() == saved);
    has(&err_str(&o), "\"left-out/out.txt\"");
    check_outside(&r, &status);
    r.g("sparse-checkout add left-out");
    let landed = m.land(&r, "land --yes --allow-dirty");
    m.finish();
    assert_ok(&landed);
    assert_eq!(r.log1(), "feat: landed");
    check_outside(&r, &status);
    let r = init_repo();
    let (_, status) = save_outside(&r);
    assert_ok(&fake_land(&r, 200, "land --yes --allow-dirty -g fine").0);
    assert_eq!(r.log1(), "feat: window 1");
    check_outside(&r, &status);
    let r = init_repo();
    setup(&r);
    r.g("sparse-checkout set --cone kept");
    r.write("kept/in.txt", "saved\n");
    r.cam("[kite] save 12:00:00");
    r.write("left-out/out.txt", "staged\n");
    r.g("add --sparse left-out/out.txt");
    r.write("left-out/out.txt", "staged\nnot staged\n");
    let (o, _) = fake_land(&r, 200, "land --yes --allow-dirty");
    assert!(r.log1() == "feat: landed" && r.show(":left-out/out.txt") == "staged\n");
    let got = fs::read_to_string(r.join("left-out/out.txt")).ok();
    if got.as_deref() == Some("staged\nnot staged\n") {
        assert_ok(&o);
    } else {
        assert!(!o.status.success());
        has_all(&err_str(&o), &["\"left-out/out.txt\"", "not staged"]);
        let spec = format!("{}:left-out/out.txt", r.g("stash list --format=%H").trim());
        assert_eq!(r.show(&spec), "staged\nnot staged\n");
        ok(&r, "");
    }
}

#[cfg(unix)]
#[test]
fn dirty_interruption_worktrees_and_subdir() {
    let r = saved_repo();
    let (saved, status) = (r.head(), make_dirty(&r));
    kill_dirty_land(&r, false);
    assert!(r.head() == saved && r.g("stash list").is_empty());
    assert_dirty_intact(&r, &status);
    ok(&r, "");
    let r = saved_repo();
    let (saved, branch, status) = (r.head(), r.sym(), make_dirty(&r));
    kill_dirty_land(&r, true);
    has(&err(&r, ""), "kt undo");
    ok(&r, "undo");
    assert!(r.sym() == branch && r.head() == saved);
    assert_dirty_intact(&r, &status);
    has(&r.g("stash list"), "kt land temporary work");
    let (r, holder) = (saved_repo(), TempDir::new("kite-peer-worktree"));
    let peer = holder.join("checkout");
    r.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "peer",
        peer.to_str().unwrap(),
    ]);
    peer.write("precious.txt", "unrelated work\n");
    r.write("pending.txt", "my pending work\n");
    let (_w, path, real) = git_wrapper(
        "#!/bin/sh\ncase \" $* \" in *\" stash list \"*) ;; *) exec \"$KITE_TEST_REAL_GIT\" \"$@\" ;; esac\n\"$KITE_TEST_REAL_GIT\" \"$@\" || exit $?\n\"$KITE_TEST_REAL_GIT\" -C \"$KITE_TEST_PEER\" stash push -u -m 'concurrent peer backup' >/dev/null || exit $?\n",
    );
    let o = serve_ai(
        |l| send_plan(accept_ai_request(&l), "feat: landed"),
        |url| {
            let mut c = ai_cmd(&r, "land --yes --allow-dirty", &url);
            c.env("PATH", path).env("KITE_TEST_REAL_GIT", real);
            c.env("KITE_TEST_PEER", &peer).output().unwrap()
        },
    );
    assert_ok(&o);
    let stashes = r.g("stash list --format=%gs");
    let subs: Vec<_> = stashes.lines().collect();
    assert!(
        matches!(subs[..], [p, k] if p.ends_with(": concurrent peer backup") && k.contains("kt land temporary work")),
        "{stashes}"
    );
    assert_eq!(r.show("stash@{0}^3:precious.txt"), "unrelated work\n");
    assert_eq!(r.read("pending.txt"), "my pending work\n");
    let (lib, r) = (init_repo(), init_repo());
    r.clone_in(&lib, "odd\rname");
    has(&ok(&r, ""), "`odd\\rname` is a Git repository of its own");
    let (r, _remote, _) = origin_repo();
    let (w, path, real) = git_wrapper(
        "#!/bin/sh\nfor word in \"$@\"; do\n  case \"$word\" in fetch|ls-remote|set-head) echo \"$word\" >> \"$KITE_TEST_LOG\"; break ;; esac\ndone\nexec \"$KITE_TEST_REAL_GIT\" \"$@\"\n",
    );
    let log = w.join("network");
    let mut c = kt(&r, "go new-work");
    c.env("PATH", path)
        .env("KITE_TEST_REAL_GIT", real)
        .env("KITE_TEST_LOG", &log);
    assert_ok(&c.output().unwrap());
    assert!(fs::read_to_string(&log).unwrap() == "fetch\n" && r.branch() == "new-work");
    let r = saved_repo();
    r.write("newfeature/notes.txt", "work in progress\n");
    let m = FakeModel::start(200);
    let mut sh = Command::new("/bin/sh");
    let (sh_c, bin) = (
        "\"$0\" land --yes --allow-dirty && cat notes.txt",
        env!("CARGO_BIN_EXE_kt"),
    );
    sh.args(["-c", sh_c, bin]).current_dir(r.join("newfeature"));
    let o = m.cfg(sh).output().unwrap();
    m.finish();
    assert_ok(&o);
    assert!(out(&o).ends_with("work in progress\n"), "{}", out(&o));
    assert!(r.log1() == "feat: landed" && !pending(&r));
}

#[cfg(unix)]
#[test]
fn formatter_and_commit_hooks() {
    let r = init_repo();
    r.write("tracked.txt", "editor formatting\n");
    r.sh("pre-commit", FMT_HOOK);
    ok(&r, "");
    let (saved, branch) = (r.head(), r.sym());
    land_ok(&r, false);
    assert!(r.sym() == branch && r.show("HEAD:tracked.txt") == "formatted\n");
    assert!(r.clean() && r.read("tracked.txt") == "formatted\n");
    ok(&r, "undo");
    assert!(r.head() == saved && r.show("HEAD:tracked.txt") == "editor formatting\n");
    let r = hooked(FMT_HOOK);
    let status = make_dirty(&r);
    land_ok(&r, true);
    assert_eq!(r.show("HEAD:tracked.txt"), "formatted\n");
    assert_dirty_intact(&r, &status);
    let r = init_repo();
    let base = r.head();
    save(&r);
    let saved = r.head();
    let h = "printf 'base\\n' > tracked.txt\ngit add tracked.txt";
    r.sh("pre-commit", h);
    land_ok(&r, false);
    assert!(r.head() == base && r.clean());
    ok(&r, "undo");
    assert_eq!(r.head(), saved);
    let r = hooked(FMT_HOOK);
    r.stage("tracked.txt", "pending work\n");
    land_ok(&r, true);
    assert!(
        r.show("HEAD:tracked.txt") == "formatted\n"
            && r.show("stash@{0}:tracked.txt") == "pending work\n"
    );
    has(&r.read("tracked.txt"), "pending work\n");
    assert!(!pending(&r) && !err_str(&run(&r, "")).contains("kt undo"));
    let h = "printf 'formatted\\n' > tracked.txt\nprintf 'unrelated\\n' > other.txt\ngit add tracked.txt other.txt";
    let r = hooked(h);
    let saved = r.head();
    has(&land_err(&r, false), "outside this commit's planned files");
    assert!(r.head() == saved && r.read("other.txt") == "unrelated\n");
    assert!(r.g("diff --cached --name-only").is_empty());
    let r = saved_repo();
    let saved = r.head();
    let h = "printf 'too late\\n' > tracked.txt\ngit add tracked.txt";
    r.sh("post-commit", h);
    has(&land_err(&r, false), "left staged changes");
    assert!(r.head() == saved && r.read("tracked.txt") == "too late\n");
    assert!(r.g("diff --cached --name-only").is_empty());
    let r = init_root_kite_repo();
    r.g("rm tracked.txt");
    ok(&r, "");
    let saved = r.head();
    let h = "printf 'too late\\n' > unrelated.txt\ngit add unrelated.txt";
    r.sh("post-commit", h);
    has(&err(&r, "land --yes"), "left staged changes");
    assert!(r.head() == saved && r.read("unrelated.txt") == "too late\n");
    assert!(r.g("diff --cached --name-only").is_empty());
    let r = saved_repo();
    let (saved, branch) = (r.head(), r.sym());
    r.write(".git/info/exclude", "node_modules/\n");
    r.write("node_modules/installed.txt", "installed dependencies\n");
    write_exec(&r.join(".git/hooks"), "pre-commit", REJECT_HOOK);
    has(&land_err(&r, false), "lint failed");
    assert!(r.sym() == branch && r.head() == saved && r.clean());
    assert!(r.g("branch --list kite-landing-*").is_empty());
    assert_eq!(
        r.read("node_modules/installed.txt"),
        "installed dependencies\n"
    );
    r.rm(".git/hooks/pre-commit");
    land_ok(&r, false);
    assert!(r.sym() == branch && r.g("branch --list kite-landing-*").is_empty());
    assert!(r.join("node_modules/installed.txt").is_file());
}

#[cfg(unix)]
#[test]
fn windowed_interruption_and_private_checkout() {
    let r = init_repo();
    let (saves, branch) = (timed_saves(&r, &[0, 1, 2, 3]), r.sym());
    let ready = r.join(".git/kite-test-hook-ready");
    let h = ": > \"$KITE_TEST_READY\"\nwhile :; do sleep 1; done";
    r.sh("pre-commit", h);
    let m = FakeModel::start(200);
    let mut cmd = ai_cmd(&r, "land --yes -g fine", &m.0);
    cmd.env("KITE_TEST_READY", &ready);
    wait_and_kill_pg(cmd, Some(&ready), || {});
    m.finish();
    r.rm(".git/hooks/pre-commit");
    assert_eq!(r.g("worktree list").lines().count(), 2);
    has(&err(&r, ""), "kt undo");
    ok(&r, "undo");
    assert!(r.sym() == branch && r.head() == saves[3] && r.clean());
    assert_eq!(r.g("worktree list").lines().count(), 1);
    assert!(r.g("branch --list kite-landing-*").is_empty());
    let r = init_repo();
    chmod(&r, 0o700);
    timed_saves(&r, &[0, 1, 2]);
    let shared = TempDir::new("kite-shared-temp");
    chmod(&shared, 0o777);
    let modes = r.join(".git/kite-test-modes");
    r.sh("pre-commit", "ls -ld .. \"$PWD\" > \"$KITE_TEST_MODES\"");
    let m = FakeModel::start(200);
    let mut cmd = Command::new("/bin/sh");
    let (sh_c, bin) = ("umask 000 && exec \"$0\" \"$@\"", env!("CARGO_BIN_EXE_kt"));
    cmd.args(["-c", sh_c, bin, "land", "--yes", "-g", "fine"]);
    cmd.current_dir(&r.path)
        .env("TMPDIR", &shared.path)
        .env("KITE_TEST_MODES", &modes);
    let o = m.cfg(cmd).output().unwrap();
    m.finish();
    assert_ok(&o);
    let listed = fs::read_to_string(&modes).unwrap();
    let mut lines = listed.lines();
    assert!(lines.next().unwrap().starts_with("drwx------"), "{listed}");
    has(lines.next().unwrap(), "kite-land-");
    assert_eq!(fs::read_dir(&shared.path).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn windowed_hook_rules() {
    let assert_refused = |r: &TempDir, hp: &str| {
        let saves = timed_saves(r, &[0, 1]);
        r.cfg("core.hooksPath", hp);
        let (o, reqs) = fake_land(r, 200, "land --yes -g fine");
        assert!(reqs == 0 && !o.status.success(), "{}", out(&o));
        let e = err_str(&o);
        has_all(&e, &[&format!("`{hp}/pre-commit`"), "--no-verify"]);
        assert_eq!(r.head(), saves[1]);
        e
    };
    let run_logging = |r: &TempDir| {
        let (log, m) = (TempDir::new("kite-hook-log"), FakeModel::start(200));
        let mut c = m.cfg(kt(r, "land --yes -g fine"));
        let o = c.env("HOOK_LOG", log.join("log")).output().unwrap();
        m.finish();
        (o, log.join("log").exists())
    };
    let r = init_repo();
    r.write(".husky/_/.gitignore", "*\n");
    write_exec(&r, ".husky/_/pre-commit", REJECT_HOOK);
    assert_refused(&r, ".husky/_");
    let (skipped, reqs) = fake_land(&r, 200, "land --yes -g fine --no-verify");
    assert_ok(&skipped);
    assert!(reqs == 1 && r.log1() == "feat: window 1");
    let r = init_repo();
    timed_saves(&r, &[-60]);
    write_exec(&r, ".githooks/pre-commit", REJECT_HOOK);
    has(&assert_refused(&r, ".githooks"), "the files of save 1.");
    let r = init_repo();
    r.commit(".githooks/README.md", "Run `make hooks`.\n", "chore: hooks");
    r.write(".git/info/exclude", ".githooks/pre-commit\n");
    write_exec(&r, ".githooks/pre-commit", REJECT_HOOK);
    assert_refused(&r, ".githooks");
    let r = init_repo();
    r.write("tools/hooks/README.md", "Run `make hooks`.\n");
    std::os::unix::fs::symlink("tools/hooks", r.join(".githooks")).unwrap();
    r.ca("chore: describe the hooks");
    r.write(".git/info/exclude", "tools/hooks/pre-commit\n");
    write_exec(&r, "tools/hooks/pre-commit", REJECT_HOOK);
    assert_refused(&r, ".githooks");
    let (r, shared) = (init_repo(), TempDir::new("kite-shared-hooks"));
    write_exec(&shared, "pre-commit", REJECT_HOOK);
    let rel = format!("../{}", shared.file_name().unwrap().to_str().unwrap());
    assert_refused(&r, &rel);
    let r = init_repo();
    r.write(".git/info/exclude", ".githooks/\n");
    r.write(".githooks/pre-commit", REJECT_HOOK);
    chmod(&r.join(".githooks/pre-commit"), 0o644);
    timed_saves(&r, &[0, 1]);
    r.cfg("core.hooksPath", ".githooks");
    assert_ok(&fake_land(&r, 200, "land --yes -g fine").0);
    let r = init_repo();
    r.write(".githooks/pre-commit", LOGGING_HOOK);
    timed_saves(&r, &[-60]);
    chmod(&r.join(".githooks/pre-commit"), 0o755);
    let saves = timed_saves(&r, &[0, 1]);
    r.cfg("core.hooksPath", ".githooks");
    let (o, ran) = run_logging(&r);
    assert!(!o.status.success() && !ran && r.head() == saves[1]);
    let exp = ["`.githooks/pre-commit`", "not executable", "--no-verify"];
    has_all(&err_str(&o), &exp);
    let r = init_repo();
    r.write("scratch.txt", "an idea\n");
    save_at(&r, -120, "try an idea");
    r.rm("scratch.txt");
    save_at(&r, -119, "drop it");
    write_exec(&r, ".githooks/pre-commit", LOGGING_HOOK);
    timed_saves(&r, &[0, 1]);
    r.cfg("core.hooksPath", ".githooks");
    let (o, ran) = run_logging(&r);
    assert_ok(&o);
    assert!(ran, "the hook never ran");
    for hp in [".githooks", "./tools/../tools/hooks"] {
        let r = init_repo();
        write_exec(&r, "tools/hooks/pre-commit", LOGGING_HOOK);
        std::os::unix::fs::symlink("tools/hooks", r.join(".githooks")).unwrap();
        r.ca("chore: add hooks");
        timed_saves(&r, &[0, 1]);
        r.cfg("core.hooksPath", hp);
        let (o, ran) = run_logging(&r);
        assert_ok(&o);
        assert!(ran, "the hook never ran for {hp}");
    }
}

#[cfg(unix)]
#[test]
fn dirty_restore_hook_and_conflict_edge_cases() {
    let r = hooked(FMT_HOOK);
    r.write("tracked.txt", "pending work\n");
    let s = land_ok(&r, true);
    has_all(&s, &["with conflicts", "Git staged every other change"]);
    assert!(r.show("HEAD:tracked.txt") == "formatted\n" && r.status() == "UU tracked.txt\n");
    assert!(r.show("stash@{0}:tracked.txt") == "pending work\n" && !pending(&r));
    has(&r.read("tracked.txt"), "pending work\n");
    let e = err(&r, "");
    has(&e, "unresolved conflicts");
    assert!(!e.contains("kt undo"), "{e}");
    let r = hooked("echo formatted >> tracked.txt");
    r.write("tracked.txt", "pending work\n");
    r.write("notes.txt", "untracked work\n");
    let status = r.status();
    has2(&land_err(&r, true), "overwritten by merge", "tracked.txt");
    assert!(r.read("notes.txt") == "untracked work\n" && pending(&r));
    r.g("checkout tracked.txt");
    ok(&r, "undo");
    assert!(r.status() == status && r.read("tracked.txt") == "pending work\n");
    assert_eq!(r.read("notes.txt"), "untracked work\n");
    let r = init_repo();
    r.save("tracked.txt", &lines10("8", "10"));
    r.sh("pre-commit", SED_HOOK);
    stage_edit_hook_overrides(&r);
    has(&land_ok(&r, true), "not what you had staged");
    assert_eq!(r.read("tracked.txt"), lines10("eight", "ten"));
    assert!(r.status() == " M tracked.txt\n" && !pending(&r));
    let r = hooked("echo from-hook > pending.txt");
    let status = make_dirty(&r);
    has(&land_err(&r, true), "\"pending.txt\"");
    assert_eq!(r.status(), "?? pending.txt\n");
    has2(&err(&r, ""), "is still stashed", "kt undo");
    r.rm("pending.txt");
    ok(&r, "undo");
    assert_dirty_intact(&r, &status);
    let r = hooked("echo from-hook > new.txt\necho from-hook > notes");
    r.stage("new.txt", "staged new file\n");
    r.write("notes/today.txt", "untracked work\n");
    r.write("other.txt", "unstaged work\n");
    let status = r.status();
    has2(&land_err(&r, true), "\"notes\"", "apply the stash yourself");
    assert_eq!(r.status(), "?? new.txt\n?? notes\n");
    r.rm("notes");
    has(&err(&r, "undo"), "new.txt");
    assert!(r.read("notes/today.txt") == "untracked work\n" && pending(&r));
    r.rm("new.txt");
    ok(&r, "undo");
    assert!(r.status() == status && r.show(":new.txt") == "staged new file\n");
    let r = hooked("echo from-hook > pending.txt");
    let status = make_dirty(&r);
    land_err(&r, true);
    r.rm("pending.txt");
    r.stage("tracked.txt", "staged meanwhile\n");
    let e = err(&r, "undo");
    has_all(&e, &["\"tracked.txt\"", "Unstage it", "`git reset`"]);
    assert!(!e.contains("Commit") && r.status() == "M  tracked.txt\n");
    r.g("reset -q");
    r.g("checkout -q tracked.txt");
    ok(&r, "undo");
    assert_dirty_intact(&r, &status);
    let r = hooked("printf 'untracked work\\n' > pending.txt");
    r.write("pending.txt", "untracked work\n");
    has(&land_ok(&r, true), "already in place");
    assert_eq!(r.read("pending.txt"), "untracked work\n");
    ok(&r, "");
    let r = init_repo();
    r.write("tracked.txt", &lines10("8", "10"));
    r.write("config.txt", "committed\n");
    r.ca("[kite] save 12:00:00");
    r.sh("pre-commit", SED_HOOK);
    stage_edit_hook_overrides(&r);
    r.g("rm -q --cached config.txt");
    r.write("config.txt", "SECRET=local\n");
    r.write(".gitignore", "config.txt\n");
    has(&land_ok(&r, true), "not what you had staged");
    assert!(r.g("ls-files config.txt").is_empty() && r.read("config.txt") == "SECRET=local\n");
    r.rm(".git/hooks/pre-commit");
    ok(&r, "");
    assert_eq!(r.g("ls-tree HEAD config.txt"), "");
    let r = init_repo();
    r.commit("config.txt", "committed\n", "chore: add config");
    save(&r);
    r.g("rm -q --cached config.txt");
    r.write("config.txt", "kept and edited\n");
    r.write("odd\nname.txt", "untracked work\n");
    std::os::unix::fs::symlink("tracked.txt", r.join("link")).unwrap();
    let status = r.status();
    land_err(&r, true);
    let aside = TempDir::new("kite-aside");
    fs::rename(r.join("config.txt"), aside.join("config.txt")).unwrap();
    let msg = "Restored your uncommitted work and staging";
    has(&ok(&r, "undo"), msg);
    assert!(r.status() == status && !pending(&r));
}

#[cfg(unix)]
#[test]
fn dirty_restore_permission_errors() {
    let locked_land = |r: &TempDir, dir: &str| {
        let o = land(r, true, || {});
        chmod(&r.join(dir), 0o755);
        assert!(!o.status.success());
        let e = err_str(&o);
        has(&e, "only part");
        e
    };
    let r = init_repo();
    r.commit("config.txt", "committed\n", "chore: add config");
    save(&r);
    let h = format!("{FMT_HOOK}\nmkdir -p notes && chmod 555 notes");
    r.sh("pre-commit", &h);
    r.write("tracked.txt", "pending work\n");
    r.write("notes/local.txt", "untracked work\n");
    r.g("rm -q --cached config.txt");
    r.write("config.txt", "local only\n");
    r.write(".gitignore", "config.txt\n");
    locked_land(&r, "notes");
    has(&r.status(), "UU tracked.txt");
    assert!(!r.join("notes/local.txt").exists() && !pending(&r));
    assert_eq!(r.show("stash@{0}^3:notes/local.txt"), "untracked work\n");
    assert!(r.g("ls-files config.txt").is_empty());
    let locked_repo = |file: &str| {
        let r = init_repo();
        r.write("other.txt", "committed\n");
        r.write(file, "committed\n");
        r.ca("chore: add files");
        save(&r);
        r
    };
    let r = locked_repo("locked/held.txt");
    r.sh("pre-commit", "chmod 555 locked");
    r.write("other.txt", "pending work\n");
    r.write("locked/held.txt", "pending work\n");
    locked_land(&r, "locked");
    let (h, s) = (
        r.read("locked/held.txt"),
        r.show("stash@{0}:locked/held.txt"),
    );
    assert!(h == "committed\n" && s == "pending work\n");
    for conflicting in [false, true] {
        let r = locked_repo("locked/old.txt");
        let h = if conflicting {
            format!("{FMT_HOOK}\nchmod 555 locked")
        } else {
            "chmod 555 locked".into()
        };
        r.sh("pre-commit", &h);
        r.rm("locked/old.txt");
        r.write("other.txt", "pending work\n");
        if conflicting {
            r.write("tracked.txt", "pending work\n");
        }
        has(&locked_land(&r, "locked"), "unable to unlink");
        assert!(r.join("locked/old.txt").exists());
    }
}

#[cfg(unix)]
#[test]
fn an_untracked_list_does_not_hold_up_land_or_undo() {
    let r = hooked("echo '- [ ] added by a hook' >> LIST.md");
    r.write("LIST.md", "- [ ] an idea\n");
    let saves = r.head();
    has(&land_ok(&r, false), "Landed");
    ok(&r, "undo");
    assert_eq!(r.head(), saves);
    let list = "- [ ] an idea\n- [ ] added by a hook\n";
    assert_eq!(r.read("LIST.md"), list);
    r.rm(".git/hooks/pre-commit");
    assert!(!land_ok(&r, true).contains("Restored your uncommitted work"));
    r.save("tracked.txt", "saved again\n");
    let dirty = make_dirty(&r);
    has(
        &land_ok(&r, true),
        "Restored your uncommitted work and staging",
    );
    assert_dirty_intact(&r, &dirty);
    assert_eq!(r.read("LIST.md"), list);
    r.g("reset -q");
    let mut literal = kt(&r, "");
    literal.env("GIT_LITERAL_PATHSPECS", "1");
    assert_ok(&literal.output().unwrap());
    assert_eq!(r.status(), "?? LIST.md\n");
}

#[cfg(unix)]
#[test]
fn a_list_the_saves_or_a_hook_untracked_stays_private() {
    let r = init_repo();
    r.commit("LIST.md", "- [ ] shared\n", "docs: add list");
    r.g("rm -q --cached LIST.md");
    r.write("LIST.md", "- [ ] private\n");
    ok(&r, "");
    let saves = r.head();
    r.sh("pre-commit", "git add -A");
    let mut by_hand = kt(&r, "land");
    clear_ai_env(&mut by_hand, true);
    let refused = feed(by_hand, b"chore: untrack list\ny\n");
    assert!(!refused.status.success());
    has2(&err_str(&refused), "would have landed", "every save intact");
    assert!(r.head() == saves && r.status() == "?? LIST.md\n");
    assert_eq!(r.read("LIST.md"), "- [ ] private\n");

    let r = init_repo();
    r.save("LIST.md", "- [ ] shared\n");
    save(&r);
    let saves = r.head();
    r.sh("pre-commit", "git rm -q -f --ignore-unmatch LIST.md");
    land_ok(&r, false);
    let landed = r.head();
    r.write("LIST.md", "- [ ] private\n");
    has2(&err(&r, "undo"), "Move yours aside", "Nothing was changed");
    assert!(r.head() == landed && r.status() == "?? LIST.md\n");
    has(&ok(&r, ""), "LIST.md left out");
    r.write(".git/info/exclude", "LIST.md\n");
    has(&err(&r, "undo"), "Nothing was changed");
    assert!(r.head() == landed && r.read("LIST.md") == "- [ ] private\n");
    r.rm("LIST.md");
    ok(&r, "undo");
    assert!(r.head() == saves && r.read("LIST.md") == "- [ ] shared\n");
}
