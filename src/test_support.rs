use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    ops::Deref,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) fn acquire_cwd_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) struct TempDir {
    pub(crate) path: PathBuf,
}
impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}
impl Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let (pid, id) = (std::process::id(), NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{ns}-{id}"));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

pub(crate) trait RepoExt {
    fn r(&self) -> &Path;
    fn git(&self, args: &[&str]) -> String {
        git(self.r(), args)
    }
    fn g(&self, cmd: &str) -> String {
        git(self.r(), &cmd.split_whitespace().collect::<Vec<_>>())
    }
    fn write(&self, path: &str, body: &str) {
        let p = self.r().join(path);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    }
    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.r().join(path)).unwrap()
    }
    fn rm(&self, path: &str) {
        fs::remove_file(self.r().join(path)).unwrap()
    }
    fn cm(&self, msg: &str) {
        self.git(&["commit", "-qm", msg]);
    }
    fn cam(&self, msg: &str) {
        self.git(&["commit", "-qam", msg]);
    }
    fn ce(&self, msg: &str) {
        self.git(&["commit", "-q", "--allow-empty", "-m", msg]);
    }
    fn cfg(&self, k: &str, v: &str) {
        self.git(&["config", "--local", k, v]);
    }
    fn uref(&self, r: &str, s: &str) {
        self.git(&["update-ref", r, s]);
    }
    fn co(&self, rev: &str) {
        self.git(&["checkout", "-q", rev]);
    }
    fn add_remote(&self, n: &str, p: &Path) {
        self.git(&["remote", "add", n, p.to_str().unwrap()]);
    }
    fn push_to(&self, rem: &str, spec: &str) {
        self.git(&["push", "-q", rem, spec]);
    }
    fn clone_in(&self, src: &Path, dst: &str) {
        self.git(&["clone", "-q", src.to_str().unwrap(), dst]);
    }
    fn stage(&self, path: &str, body: &str) {
        self.write(path, body);
        self.git(&["add", path]);
    }
    fn commit(&self, file: &str, body: &str, msg: &str) {
        self.stage(file, body);
        self.cm(msg);
    }
    fn ca(&self, msg: &str) {
        self.g("add -A");
        self.cm(msg);
    }
    fn save(&self, file: &str, body: &str) {
        self.commit(file, body, "[kite] save 12:00:00")
    }
    fn show(&self, spec: &str) -> String {
        self.git(&["show", spec])
    }
    fn rev(&self, r: &str) -> String {
        self.git(&["rev-parse", r]).trim().into()
    }
    fn head(&self) -> String {
        self.rev("HEAD")
    }
    fn tree_of(&self, rev: &str) -> String {
        self.rev(&format!("{rev}^{{tree}}"))
    }
    fn tree(&self) -> String {
        self.tree_of("HEAD")
    }
    fn status(&self) -> String {
        self.g("status --porcelain")
    }
    fn clean(&self) -> bool {
        self.status().trim().is_empty()
    }
    fn branch(&self) -> String {
        self.g("rev-parse --abbrev-ref HEAD").trim().into()
    }
    fn sub(&self, rev: &str) -> String {
        self.git(&["log", "-1", "--format=%s", rev]).trim().into()
    }
    fn log1(&self) -> String {
        self.sub("HEAD")
    }
    fn sym(&self) -> String {
        self.g("symbolic-ref HEAD")
    }
    fn in_cwd<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                std::env::set_current_dir(&self.0).unwrap();
            }
        }
        let _r = Restore(std::env::current_dir().unwrap());
        std::env::set_current_dir(self.r()).unwrap();
        f()
    }
    fn hash(&self, data: &[u8]) -> String {
        let mut c = Command::new("git");
        c.args(["hash-object", "-w", "--stdin"])
            .current_dir(self.r());
        let mut h = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        h.stdin.take().unwrap().write_all(data).unwrap();
        let o = h.wait_with_output().unwrap();
        assert_ok(&o);
        out(&o).trim().into()
    }
    fn sh(&self, name: &str, body: &str) {
        let p = format!(".git/hooks/{name}");
        self.write(&p, &format!("#!/bin/sh\n{body}\n"));
        #[cfg(unix)]
        chmod(&self.r().join(p), 0o755);
    }
    fn worktree(&self, rev: &str) -> (TempDir, PathBuf) {
        let h = TempDir::new("kite-linked-wt");
        let co = h.join("checkout");
        let p = co.to_str().unwrap();
        self.git(&["worktree", "add", "-q", "--detach", p, rev]);
        (h, co)
    }
}
impl RepoExt for Path {
    fn r(&self) -> &Path {
        self
    }
}

pub(crate) fn sv(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| (*s).into()).collect()
}
pub(crate) fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
pub(crate) fn err_str(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}
pub(crate) fn efmt<T, E: std::fmt::Display>(r: Result<T, E>) -> String {
    let Err(e) = r else { panic!("expected Err") };
    format!("{e:#}")
}
pub(crate) fn ehas<T, E: std::fmt::Display>(r: Result<T, E>, n: &str) {
    has(&efmt(r), n);
}
pub(crate) fn clear_ai_env(cmd: &mut Command, urls: bool) {
    let mut keys = "KITE_OPENAI_API_KEY OPENAI_API_KEY KITE_API_KEY OPENAI_KEY AI_GATEWAY_API_KEY";
    for _ in 0..1 + usize::from(urls) {
        keys.split(' ').for_each(|k| _ = cmd.env_remove(k));
        keys = "KITE_OPENAI_URL KITE_OPENAI_BASE_URL OPENAI_URL OPENAI_BASE_URL";
    }
}
#[cfg(unix)]
pub(crate) fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
}
#[cfg(unix)]
pub(crate) fn write_exec(dir: &Path, name: &str, script: &str) {
    dir.write(name, script);
    chmod(&dir.join(name), 0o755);
}
pub(crate) fn has(s: &str, needle: &str) {
    assert!(s.contains(needle), "missing {needle:?} in:\n{s}");
}
pub(crate) fn has_all(s: &str, needles: &[&str]) {
    needles.iter().for_each(|n| has(s, n));
}
pub(crate) fn git(repo: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git");
    assert!(
        o.status.success(),
        "git {}: {}",
        args.join(" "),
        err_str(&o)
    );
    out(&o)
}
pub(crate) fn assert_ok(o: &Output) {
    assert!(o.status.success(), "{}\n{}", out(o), err_str(o));
}
pub(crate) fn accept_ai_request(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let dl = Instant::now() + Duration::from_secs(10);
    let s = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < dl, "the CLI never called the AI");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("{e}"),
        }
    };
    read_ai_request(&s);
    s
}
pub(crate) fn read_ai_request(stream: &TcpStream) -> Vec<u8> {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (mut reader, mut len, mut line) = (BufReader::new(stream), 0, String::new());
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    body
}
pub(crate) fn respond_json(mut stream: TcpStream, body: &serde_json::Value) {
    let body = body.to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}
pub(crate) fn respond_with_model_output(stream: TcpStream, reply: &serde_json::Value) {
    let v = serde_json::json!({ "output_text": reply.to_string() });
    respond_json(stream, &v);
}
pub(crate) fn serve_ai<T>(
    server: impl FnOnce(TcpListener) + Send + 'static,
    client: impl FnOnce(String) -> T,
) -> T {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let h = std::thread::spawn(move || server(l));
    let res = client(url);
    h.join().unwrap();
    res
}
pub(crate) fn init_isolated_repo(path: &Path) {
    git(path, &["init", "-q", "--template="]);
    let hooks = path.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let h = hooks.display().to_string();
    let h = h.replace('\\', "\\\\").replace('"', "\\\"");
    let cfg = format!(
        "[user]\n\tname = Kite Test\n\temail = kite@example.com\n[commit]\n\tgpgsign = false\n[tag]\n\tgpgsign = false\n[gpg]\n\tformat = openpgp\n[core]\n\thooksPath = \"{h}\"\n"
    );
    let p = path.join(".git/config");
    let old = fs::read_to_string(&p).unwrap();
    fs::write(p, old + &cfg).unwrap();
}
pub(crate) fn init_repo() -> TempDir {
    let r = TempDir::new("kite-test");
    init_isolated_repo(&r);
    r.write("tracked.txt", "base\n");
    r.write("other.txt", "base\n");
    r.ca("chore: initial");
    r
}
pub(crate) fn saved_repo() -> TempDir {
    let r = init_repo();
    r.save("tracked.txt", "saved\n");
    r
}
pub(crate) fn origin_repo() -> (TempDir, TempDir, String) {
    let (r, remote) = (init_repo(), TempDir::new("kite-origin"));
    remote.g("init -q --bare");
    r.add_remote("origin", &remote);
    let branch = r.branch();
    r.push_to("origin", &branch);
    (r, remote, branch)
}
pub(crate) fn init_repo_with_remote_branch(b: &str) -> (TempDir, TempDir) {
    let (r, remote, def) = origin_repo();
    r.g(&format!("checkout -q -b {b}"));
    r.commit("teammate.txt", "their work\n", "feat: teammate work");
    r.push_to("origin", b);
    r.co(&def);
    r.g(&format!("branch -q -D {b}"));
    r.g(&format!("update-ref -d refs/remotes/origin/{b}"));
    (r, remote)
}
pub(crate) fn init_root_kite_repo() -> TempDir {
    let r = TempDir::new("kite-test");
    init_isolated_repo(&r);
    r.save("tracked.txt", "base\n");
    r
}
