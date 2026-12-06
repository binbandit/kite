#![cfg(unix)]

#[path = "../src/test_support.rs"]
#[allow(dead_code)]
mod support;

use serde_json::{Value, json};
use std::{
    fs,
    process::{Command, Output},
};
use support::*;

struct PrRepo {
    repo: TempDir,
    remote: TempDir,
    cli: TempDir,
    base: String,
}

impl PrRepo {
    fn new() -> Self {
        let (repo, remote, base) = origin_repo();
        let cli = TempDir::new("kite-pr-gh");
        repo.g("checkout -b feature");
        repo.commit("feature.txt", "feature\n", "feat: add feature");
        let gh = r#"#!/bin/sh
printf '%s\n' "$*" >> "$GH_CALLS"
case "$1 $2" in
  'repo view') case "$3" in "$EXPECTED_REPO") printf '%s\n' "$FETCH_REPO" ;; "$UPSTREAM_URL") printf '%s\n' "$UPSTREAM_REPO" ;; *) printf '%s\n' "$PUSH_REPO" ;; esac; exit 0 ;;
  'pr list')
    [ "$GH_FAILURE" = 'true' ] && echo 'API unavailable' >&2 && exit 1
    case "$*" in *'--state open'*)
      [ "$GH_CHANGE" = 'switch' ] && git checkout -b private-work >/dev/null 2>&1
      [ "$GH_CHANGE" = 'commit' ] && git commit --allow-empty -m 'concurrent commit' >/dev/null 2>&1
      printf '%s\n' "$GH_PRS" ;;
    esac; exit 0 ;;
  'pr view') printf '%s\n' "$GH_PR_VIEW"; exit 0 ;;
  'pr edit') exit 0 ;;
  'pr create') [ "$GH_CREATE_FAILURE" = 'true' ] && exit 1; echo 'https://example.invalid/pull/1'; exit 0 ;;
esac
echo 'unexpected gh command' >&2; exit 1
"#;
        let ssh = r#"#!/bin/sh
for last in "$@"; do :; done
if [ "$1" = '-G' ]; then
  case "$last" in github-work) last=github.com ;; github-443) last=ssh.github.com ;; github.com) last=bastion.internal ;; ghe.corp.com) last=10.0.0.5 ;; esac
  printf 'hostname %s\n' "$last"; exit 0
fi
service=${last%% *}
exec git "${service#git-}" "$EXPECTED_REPO"
"#;
        write_exec(&cli, "gh", gh);
        write_exec(&cli, "ssh", ssh);
        Self {
            repo,
            remote,
            cli,
            base,
        }
    }
    fn cmd(&self, workflow: &str, prs: &str, fail: bool) -> Command {
        let env_p = std::env::var_os("PATH").unwrap();
        let paths = std::iter::once(self.cli.path.clone()).chain(std::env::split_paths(&env_p));
        let mut c = Command::new(env!("CARGO_BIN_EXE_kt"));
        c.arg(workflow).current_dir(&self.repo.path);
        c.env("PATH", std::env::join_paths(paths).unwrap())
            .env("HOME", &self.cli.path);
        c.env("GH_CALLS", self.cli.join("calls"))
            .env("EXPECTED_REPO", &self.remote.path);
        let rep = repository("owner/repo", None);
        for (k, v) in [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GH_PRS", prs),
            ("FETCH_REPO", &rep),
            ("PUSH_REPO", &rep),
            ("KITE_OPENAI_URL", "http://127.0.0.1:1"),
            ("KITE_OPENAI_TIMEOUT_SECS", "1"),
        ] {
            c.env(k, v);
        }
        c.env("GH_FAILURE", fail.to_string())
            .env_remove("KITE_AGENT");
        clear_ai_env(&mut c, false);
        c
    }
    fn pr_default(&self, prs: &str, fail: bool) -> Command {
        let mut c = self.cmd("pr", prs, fail);
        c.arg("--yes");
        c
    }
    fn pr_cmd(&self, base: &str, prs: &str, fail: bool) -> Command {
        let mut c = self.pr_default(prs, fail);
        c.args(["--base", base]);
        c
    }
    fn pr0(&self) -> Command {
        self.pr_cmd(&self.base, "[]", false)
    }
    fn pr(&self, base: &str, prs: &str, fail: bool) -> Output {
        self.pr_cmd(base, prs, fail).output().unwrap()
    }
    fn ship_cmd(&self, prs: &str) -> Command {
        let mut c = self.cmd("ship", prs, false);
        c.args(["--base", &self.base]);
        c
    }
    fn fork_env(&self, c: &mut Command, upstream: &TempDir) {
        c.env("FETCH_REPO", repository("me/repo", Some("acme/repo")));
        c.env("UPSTREAM_URL", &upstream.path)
            .env("UPSTREAM_REPO", repository("acme/repo", None));
    }
    fn fork_cmd(&self, upstream: &TempDir, prs: &str) -> Command {
        let mut c = self.pr_cmd(&self.base, prs, false);
        self.fork_env(&mut c, upstream);
        c
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.cli.join("calls")).unwrap()
    }
    fn assert_unpublished(&self) {
        assert!(self.remote.g("branch --list feature").is_empty());
        let c = self.calls();
        assert!(!c.contains("pr create") && !c.contains("pr edit"), "{c}");
    }
    fn fail_unpub(&self, o: &Output, needle: &str) {
        assert!(!o.status.success());
        if !needle.is_empty() {
            has(&err_str(o), needle);
        }
        self.assert_unpublished();
    }
    fn edit(&self) {
        self.repo.write("tracked.txt", "latest edits\n");
        self.repo.write("new.txt", "new file\n");
    }
    fn add_upstream(&self) -> TempDir {
        let up = TempDir::new("kite-pr-upstream");
        up.g("init --bare");
        self.repo.add_remote("upstream", &up);
        self.repo.co(&self.base);
        self.repo.ce("feat: upstream change");
        self.repo.push_to("upstream", &self.base);
        self.repo.g("reset --hard HEAD~");
        self.repo.g("fetch upstream");
        self.repo
            .g(&format!("rebase upstream/{} feature", self.base));
        up
    }
}

fn repository(nwo: &str, parent: Option<&str>) -> String {
    let parent = parent.map(|p| {
        let (o, n) = p.split_once('/').unwrap();
        json!({ "name": n, "owner": { "login": o } })
    });
    json!({ "url": format!("https://example.invalid/{nwo}"), "nameWithOwner": nwo, "parent": parent }).to_string()
}
fn open_pr(num: u32, title: &str, base: &str, head: &str) -> Value {
    let (o, n) = head.split_once('/').unwrap();
    json!({
        "url": format!("https://example.invalid/pull/{num}"),
        "title": title, "body": format!("{title} notes"), "baseRefName": base,
        "headRepository": { "name": n }, "headRepositoryOwner": { "login": o },
    })
}
fn unedited(pr: &Value) -> String {
    json!({ "title": pr["title"], "body": pr["body"] }).to_string()
}
fn run_c(mut cmd: Command) -> Output {
    cmd.output().unwrap()
}
fn with_ai(mut cmd: Command, replies: Vec<Value>) -> Output {
    serve_ai(
        move |l| {
            for r in replies {
                respond_with_model_output(accept_ai_request(&l), &r);
            }
        },
        |url| {
            cmd.env("KITE_OPENAI_URL", url)
                .env("KITE_OPENAI_API_KEY", "local-test-key");
            cmd.output().unwrap()
        },
    )
}
fn ship_plan() -> Value {
    json!({"groups": [{"message": "feat: ship latest edits", "files": ["tracked.txt", "new.txt"]}]})
}
fn ship_draft() -> Value {
    json!({"title": "feat: ship latest edits", "body": "Adds the latest edits."})
}

#[test]
fn pr_validation_rejects_bad_state_before_publishing() {
    for (base, prs, fail, needle) in [
        ("missing", "[]", false, "Could not fetch base branch"),
        ("", "[]", true, "API unavailable"),
        ("", "not json", false, ""),
        ("", "[{}]", false, ""),
    ] {
        let r = PrRepo::new();
        let b = if base.is_empty() { &r.base } else { base };
        r.fail_unpub(&r.pr(b, prs, fail), needle);
    }
    let r = PrRepo::new();
    let prs = json!([open_pr(1, "Existing", "release", "owner/repo")]).to_string();
    let o = r.pr(&r.base, &prs, false);
    r.fail_unpub(&o, "existing pull request targets `release`");
    let r = PrRepo::new();
    r.repo.ce("[kite] save 12:00:00");
    r.repo.ce("docs: explanation");
    r.fail_unpub(&r.pr(&r.base, "[]", false), "unlanded save");
    for change in ["switch", "commit"] {
        let r = PrRepo::new();
        let o = r.pr0().env("GH_CHANGE", change).output().unwrap();
        r.fail_unpub(&o, "branch or HEAD changed");
        assert!(r.remote.g("branch --list private-work").is_empty());
    }
    let r = PrRepo::new();
    let u = "remote set-url --push origin git@example.invalid:elsewhere/repo.git";
    r.repo.g(u);
    let mut c = r.pr0();
    c.env("PUSH_REPO", repository("elsewhere/repo", None));
    r.fail_unpub(&run_c(c), "same GitHub repository");
    let r = PrRepo::new();
    let prs = json!([open_pr(1, "Old title", &r.base, "owner/repo")]);
    let mut edited = prs[0].clone();
    edited["body"] = "Old title notes\n\nDo not merge before the migration runs.".into();
    let mut cmd = r.pr_cmd(&r.base, &prs.to_string(), false);
    cmd.env("GH_PR_VIEW", unedited(&edited));
    let o = with_ai(cmd, vec![ship_draft()]);
    assert!(!o.status.success() && !r.calls().contains("pr edit"));
    has(&err_str(&o), "edited on GitHub");
    let r = PrRepo::new();
    let p = r.repo.path.clone();
    let o = serve_ai(
        move |l| {
            let s = accept_ai_request(&l);
            p.ce("feat: added while drafting");
            let v =
                json!({"title": "feat: initial feature", "body": "Describes the original commit."});
            respond_with_model_output(s, &v);
        },
        |url| {
            let mut c = r.pr0();
            c.env("KITE_OPENAI_URL", url)
                .env("KITE_OPENAI_API_KEY", "local-test-key");
            c.env("KITE_OPENAI_TIMEOUT_SECS", "10").output().unwrap()
        },
    );
    assert!(!o.status.success());
    has(&err_str(&o), "branch or HEAD changed");
    let c = r.calls();
    assert!(!c.contains("pr create") && !c.contains("pr edit"));
    assert_ne!(r.repo.head(), r.remote.rev("feature"));
}

#[test]
fn pr_creation_refresh_defaults_and_ssh_aliases() {
    let r = PrRepo::new();
    assert_ok(&r.pr(&r.base, "[]", false));
    assert_eq!(r.repo.head(), r.remote.rev("feature"));
    has(&r.calls(), "pr create --head feature");
    let r = PrRepo::new();
    r.repo.push_to("origin", "feature");
    r.remote.g("update-ref -d refs/heads/feature");
    assert_ok(&r.pr(&r.base, "[]", false));
    assert!(!r.remote.g("branch --list feature").is_empty());
    let r = PrRepo::new();
    let prs = json!([open_pr(99, "Their work", &r.base, "them/repo")]).to_string();
    assert_ok(&r.pr(&r.base, &prs, false));
    let c = r.calls();
    has(&c, "pr create --head feature");
    let want = format!("--repo {}", r.remote.display());
    assert!(
        !c.contains("pr edit") && c.matches(&want).count() == 3,
        "{c}"
    );
    let r = PrRepo::new();
    let prs = json!([
        open_pr(99, "Their work", &r.base, "them/repo"),
        open_pr(1, "Our work", &r.base, "owner/repo")
    ]);
    let o = r.pr(&r.base, &prs.to_string(), false);
    assert_ok(&o);
    has(&out(&o), "Already open: https://example.invalid/pull/1");
    let c = r.calls();
    assert!(!c.contains("pr create") && !c.contains("pr edit"), "{c}");
    let r = PrRepo::new();
    let dot = format!("{}/.", r.remote.display());
    r.repo.git(&["remote", "set-url", "--push", "origin", &dot]);
    assert_ok(&r.pr(&r.base, "[]", false));
    assert!(!r.remote.g("branch --list feature").is_empty());
    let r = PrRepo::new();
    r.repo
        .push_to(r.remote.to_str().unwrap(), "HEAD~:refs/heads/trunk");
    r.repo.g("fetch -q origin");
    let sym = format!(
        "symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/{}",
        r.base
    );
    r.repo.g(&sym);
    let mut v: Value = serde_json::from_str(&repository("owner/repo", None)).unwrap();
    v["defaultBranchRef"] = json!({ "name": "trunk" });
    let mut c = r.pr_default("[]", false);
    c.env("FETCH_REPO", v.to_string());
    assert_ok(&run_c(c));
    has(&r.calls(), "--base trunk");
    let r = PrRepo::new();
    let (gh, ghe) = (
        "ssh://github.com/owner/repo.git",
        "git@ghe.corp.com:owner/repo.git",
    );
    for (url, named) in [
        ("git@github-work:owner/repo.git", gh),
        ("github-work:owner/repo.git", gh),
        ("git+ssh://git@github-work/owner/repo.git", gh),
        ("ssh://git@github-443:443/owner/repo.git", gh),
        ("deploy@github.com:owner/repo.git", gh),
        (ghe, ghe),
    ] {
        r.repo.git(&["remote", "set-url", "origin", url]);
        let _ = fs::remove_file(r.cli.join("calls"));
        assert_ok(&r.pr0().env("GIT_SSH_COMMAND", "ssh").output().unwrap());
        let c = r.calls();
        let views: Vec<_> = c.lines().filter(|l| l.starts_with("repo view ")).collect();
        let want = format!("repo view {named} ");
        assert!(
            !views.is_empty() && views.iter().all(|l| l.starts_with(&want)),
            "{url}: {c}"
        );
        has(&c, &format!("--repo {named}"));
    }
    assert_eq!(r.repo.head(), r.remote.rev("feature"));
}

#[test]
fn fork_pr_targeting_defaults_and_overrides() {
    let r = PrRepo::new();
    let up = r.add_upstream();
    let o = run_c(r.fork_cmd(&up, "[]"));
    assert_ok(&o);
    has(&out(&o), &format!("feature → acme/repo:{}", r.base));
    assert!(r.repo.head() == r.remote.rev("feature") && up.g("branch --list feature").is_empty());
    let c = r.calls();
    has_all(&c, &["pr create --head me:feature", "- feat: add feature"]);
    let (rf, uf) = (
        format!("--repo {}", r.remote.display()),
        format!("--repo {}", up.display()),
    );
    assert!(
        !c.contains(&rf) && !c.contains("upstream change") && c.matches(&uf).count() == 3,
        "{c}"
    );
    let r = PrRepo::new();
    let up = TempDir::new("kite-pr-upstream");
    up.g("init --bare");
    r.repo
        .push_to(up.to_str().unwrap(), "HEAD~:refs/heads/release");
    up.g("symbolic-ref HEAD refs/heads/release");
    r.repo.add_remote("upstream", &up);
    let mut cmd = r.pr_default("[]", false);
    r.fork_env(&mut cmd, &up);
    assert_ok(&run_c(cmd));
    has_all(
        &r.calls(),
        &["pr create --head me:feature", "--base release"],
    );
    let r = PrRepo::new();
    let up = r.add_upstream();
    let prs = json!([
        open_pr(1, "Maintainer work", &r.base, "acme/repo"),
        open_pr(2, "Their work", &r.base, "them/repo"),
        open_pr(3, "Our work", &r.base, "ME/repo"),
    ]);
    let o = run_c(r.fork_cmd(&up, &prs.to_string()));
    assert_ok(&o);
    has(&out(&o), "Already open: https://example.invalid/pull/3");
    let c = r.calls();
    assert!(!c.contains("pr create") && !c.contains("pr edit"), "{c}");
    let r = PrRepo::new();
    let fork = repository("me/repo", Some("acme/repo"));
    let o = r.pr0().env("FETCH_REPO", &fork).output().unwrap();
    assert!(!o.status.success());
    let add_up = "git remote add upstream https://example.invalid/acme/repo";
    has_all(
        &err_str(&o),
        &["fork of `acme/repo`", add_up, "gh repo set-default origin"],
    );
    r.assert_unpublished();
    r.repo.cfg("remote.origin.gh-resolved", "base");
    assert_ok(&r.pr0().env("FETCH_REPO", &fork).output().unwrap());
    has(&r.calls(), "pr create --head feature");
    let r = PrRepo::new();
    let up = r.add_upstream();
    r.repo.cfg("remote.origin.gh-resolved", "base");
    assert_ok(&run_c(r.fork_cmd(&up, "[]")));
    let c = r.calls();
    has(&c, "pr create --head feature");
    assert!(!c.contains(&format!("--repo {}", up.display())), "{c}");
}

#[test]
fn ship_end_to_end_retries_and_failure_guards() {
    let r = PrRepo::new();
    r.edit();
    r.repo.sh("pre-push", "echo pushed >> .git/push-count");
    r.repo.sh("pre-commit", "echo hooked >> .git/commit-count");
    let mut cmd = r.cmd("ship", "[]", false);
    cmd.args(["--draft", "--tag", "PROJ-123"]);
    assert_ok(&with_ai(cmd, vec![ship_plan(), ship_draft()]));
    let save = r.repo.rev("refs/kite/pre_land");
    assert!(r.repo.clean() && r.repo.log1() == "feat: ship latest edits [PROJ-123]");
    assert!(r.repo.sub(&save).starts_with("[kite] save"));
    assert!(r.repo.tree() == r.repo.tree_of(&save) && r.repo.head() == r.remote.rev("feature"));
    assert!(
        r.repo.read(".git/push-count") == "pushed\n"
            && r.repo.read(".git/commit-count") == "hooked\n"
    );
    let exp = [
        "pr create --head feature",
        "--draft",
        "Adds the latest edits.",
    ];
    has_all(&r.calls(), &exp);
    let r = PrRepo::new();
    let before = r.repo.head();
    let prs = json!([open_pr(1, "Old title", &r.base, "owner/repo")]);
    let mut cmd = r.cmd("ship", &prs.to_string(), false);
    cmd.env("GH_PR_VIEW", unedited(&prs[0]));
    assert_ok(&with_ai(cmd, vec![ship_draft()]));
    assert!(r.repo.head() == before && r.remote.rev("feature") == before);
    let c = r.calls();
    assert!(c.contains("pr edit https://example.invalid/pull/1") && !c.contains("pr create"));
    for (g, reply) in [
        (
            "coarse",
            json!({"groups": [{"message": "feat: all", "files": ["src/invented.rs"]}]}),
        ),
        (
            "per-save",
            json!({"messages": [{"id": 7, "message": "feat: another save"}]}),
        ),
        (
            "coarse",
            json!({"groups": [{"message": "[kite] save 12:00:00", "files": ["tracked.txt", "new.txt"]}]}),
        ),
        ("per-save", json!({"messages": [{"id": 1, "message": ""}]})),
    ] {
        let r = PrRepo::new();
        r.edit();
        let mut cmd = r.ship_cmd("[]");
        cmd.args(["--granularity", g]);
        assert!(!with_ai(cmd, vec![reply; 3]).status.success(), "{g}");
        assert!(r.repo.log1().starts_with("[kite] save"), "{g}");
        r.assert_unpublished();
    }
    for base in ["missing", "feature"] {
        let r = PrRepo::new();
        r.edit();
        let (before, status) = (r.repo.head(), r.repo.status());
        let mut c = r.cmd("ship", "[]", false);
        c.args(["--base", base]);
        let o = run_c(c);
        assert!(!o.status.success() && r.repo.head() == before && r.repo.status() == status);
        r.assert_unpublished();
    }
    let r = PrRepo::new();
    r.edit();
    r.fail_unpub(&run_c(r.ship_cmd("[]")), "Rerun `kt land` without --yes");
    assert!(r.repo.log1().starts_with("[kite] save") && r.repo.clean());
    let r = PrRepo::new();
    r.edit();
    r.repo.g("add tracked.txt");
    r.fail_unpub(&run_c(r.ship_cmd("[]")), "Working directory must be clean");
    assert!(
        r.repo.g("show --format= --name-only HEAD").trim() == "tracked.txt"
            && r.repo.status().trim() == "?? new.txt"
    );
    for name in ["pre-commit", "pre-push"] {
        let r = PrRepo::new();
        r.edit();
        r.repo.sh(name, "echo 'hook blocked shipping' >&2; exit 1");
        let o = with_ai(r.ship_cmd("[]"), vec![ship_plan()]);
        r.fail_unpub(&o, "hook blocked shipping");
        assert!(
            r.repo.log1().starts_with("[kite] save") == (name == "pre-commit")
                && r.repo.read("new.txt") == "new file\n"
        );
    }
    let r = PrRepo::new();
    r.edit();
    let mut cmd = r.ship_cmd("[]");
    cmd.env("GH_CREATE_FAILURE", "true");
    let o = with_ai(cmd, vec![ship_plan(), ship_draft()]);
    assert!(!o.status.success());
    let head = r.repo.head();
    assert_eq!(r.remote.rev("feature"), head);
    assert_ok(&run_c(r.ship_cmd("[]")));
    assert!(r.repo.head() == head && r.calls().matches("pr create").count() == 2);
    for cmd_s in ["checkout --detach", "remote remove origin"] {
        let r = PrRepo::new();
        r.repo.g(cmd_s);
        r.edit();
        let (before, status) = (r.repo.head(), r.repo.status());
        assert!(!run_c(r.ship_cmd("[]")).status.success());
        assert!(
            r.repo.head() == before && r.repo.status() == status && !r.cli.join("calls").exists()
        );
    }
    let r = PrRepo::new();
    let up = r.add_upstream();
    r.edit();
    r.repo.sh("pre-commit", "exit 1");
    r.repo.sh("pre-push", "echo pushed >> .git/push-count");
    let mut cmd = r.ship_cmd("[]");
    cmd.arg("--no-verify");
    r.fork_env(&mut cmd, &up);
    assert_ok(&with_ai(cmd, vec![ship_plan(), ship_draft()]));
    assert!(r.repo.head() == r.remote.rev("feature") && up.g("branch --list feature").is_empty());
    assert_eq!(r.repo.read(".git/push-count"), "pushed\n");
    has(&r.calls(), "pr create --head me:feature");
}

#[test]
fn ship_babysit_agent_lifecycle_and_pty_interrupt() {
    let r = PrRepo::new();
    r.edit();
    let (before, status) = (r.repo.head(), r.repo.status());
    let o = r.ship_cmd("[]").arg("--babysit").output().unwrap();
    assert!(!o.status.success() && r.repo.head() == before && r.repo.status() == status);
    assert!(!r.cli.join("calls").exists());
    has(&err_str(&o), "--claude, --codex");
    let r = PrRepo::new();
    let sh = "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$AGENT_ARGS\"\n";
    write_exec(&r.cli, "codex", sh);
    let args = r.cli.join("agent-args");
    let mut c = r.ship_cmd("[]");
    c.arg("--babysit")
        .env("KITE_AGENT", "codex")
        .env("AGENT_ARGS", &args);
    let o = run_c(c);
    assert_ok(&o);
    let saved_args = fs::read_to_string(&args).unwrap();
    has_all(
        &saved_args,
        &["`babysit-pr` skill", "https://example.invalid/pull/1"],
    );
    let s = out(&o);
    has(&s, "codex exited; stopped babysitting");
    assert!(!s.contains("left running"), "{s}");
    let r = PrRepo::new();
    write_exec(&r.cli, "codex", "#!/bin/sh\nsleep 30 &\n");
    let mut c = r.ship_cmd("[]");
    c.arg("--babysit").env("KITE_AGENT", "codex");
    let o = run_c(c);
    assert_ok(&o);
    let msg = "codex exited; stopped babysitting https://example.invalid/pull/1 and closed what it left running";
    has(&out(&o), msg);
    let r = PrRepo::new();
    write_exec(&r.cli, "claude", "#!/bin/sh\nexit 42\n");
    let mut c = r.ship_cmd("[]");
    let o = c.args(["--babysit", "--claude"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    let exp = ["claude failed", "42", "https://example.invalid/pull/1"];
    has_all(&err_str(&o), &exp);
    use std::{
        io::Read,
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::process::CommandExt,
        },
        process::Stdio,
        ptr::null_mut as n,
        time::{Duration, Instant},
    };
    let (r, state) = (PrRepo::new(), TempDir::new("kite-babysit-agent"));
    let script = "#!/bin/sh\ntrap '' TERM\nprintf '\\033[?1049h\\033[?2004h'\nsh -c 'echo $$ > \"$AGENT_STATE/child\"; while :; do sleep 1; done' &\necho \"$(ps -o pgid= -p $$) $(ps -o tpgid= -p $$)\" > \"$AGENT_STATE/job.tmp\"\nmv \"$AGENT_STATE/job.tmp\" \"$AGENT_STATE/job\"\nwhile :; do sleep 1; done\n";
    write_exec(&r.cli, "claude", script);
    let (mut master, mut slave) = (0, 0);
    assert_eq!(
        unsafe { libc::openpty(&mut master, &mut slave, n(), n(), n()) },
        0
    );
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut cmd = r.ship_cmd("[]");
    cmd.args(["--babysit", "--claude"])
        .env("AGENT_STATE", &state.path);
    cmd.stdin(Stdio::from(slave.try_clone().unwrap()));
    cmd.stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut kt = cmd.spawn().unwrap();
    drop(cmd);
    let mut screen = fs::File::from(master);
    let reader = std::thread::spawn(move || {
        let (mut out, mut buf) = (Vec::new(), [0; 4096]);
        while let Ok(n @ 1..) = screen.read(&mut buf) {
            out.extend_from_slice(&buf[..n]);
        }
        out
    });
    let (job, dl) = (state.join("job"), Instant::now() + Duration::from_secs(60));
    while !job.exists() {
        assert!(
            kt.try_wait().unwrap().is_none() && Instant::now() < dl,
            "the agent never started"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let t0 = Instant::now();
    unsafe { libc::kill(kt.id() as libc::pid_t, libc::SIGTERM) };
    let status = loop {
        if let Some(s) = kt.try_wait().unwrap() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(20), "kt did not stop");
        std::thread::sleep(Duration::from_millis(50));
    };
    let output = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
    assert!(
        t0.elapsed() >= Duration::from_secs(5) && status.code() == Some(1),
        "{output}"
    );
    has(&output, "Interrupted. Closed claude.");
    let entered = output.find("\x1b[?1049h").unwrap();
    assert!(output.find("\x1b[?1049l").unwrap() > entered, "{output:?}");
    assert!(output[entered..].contains("\x1b[?2004l"), "{output:?}");
    let job_s = fs::read_to_string(&job).unwrap();
    let ids: Vec<u32> = job_s
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    assert!(ids[0] != kt.id() && ids[0] == ids[1]);
    let child = fs::read_to_string(state.join("child")).unwrap();
    let mut ps = Command::new("ps");
    let st = out(&ps
        .args(["-o", "stat=", "-p", child.trim()])
        .output()
        .unwrap());
    assert!(st.trim().is_empty() || st.trim().starts_with('Z'), "{st}");
}
