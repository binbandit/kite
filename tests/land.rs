#[path = "../src/test_support.rs"]
#[allow(dead_code)]
mod support;

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use support::{
    TempDir, accept_ai_request, git, init_repo, read_ai_request, respond_with_model_output,
    write_file,
};

fn kt(repo: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kt"));
    command.args(args).current_dir(repo);
    command
}

fn save(repo: &Path) {
    write_file(repo, "tracked.txt", "saved\n");
    git(repo, &["add", "tracked.txt"]);
    git(repo, &["commit", "-qm", "[kite] save 12:00:00"]);
}

fn send_plan(stream: TcpStream) {
    respond_with_model_output(
        stream,
        &serde_json::json!({"groups": [{"message": "feat: landed", "files": ["tracked.txt"]}]}),
    );
}

// Mutate the repository while the actual CLI is waiting for its AI response.
fn land(repo: &Path, dirty: bool, during_request: impl FnOnce() + Send + 'static) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let stream = accept_ai_request(&listener);
        during_request();
        send_plan(stream);
    });
    let mut command = kt(repo, &["land", "--yes"]);
    if dirty {
        command.arg("--allow-dirty");
    }
    let output = command
        .env("KITE_OPENAI_URL", format!("http://{address}"))
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "10")
        .output()
        .unwrap();
    server.join().unwrap();
    output
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn undoing_the_root_save_does_not_leave_a_stale_staged_snapshot() {
    let repo = TempDir::new("kite-root-save");
    support::init_isolated_repo(&repo.path);
    write_file(&repo.path, "first.txt", "first snapshot\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());

    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["ls-files", "--stage"]), "");
    write_file(&repo.path, "first.txt", "latest work\n");
    write_file(&repo.path, "second.txt", "new file\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());

    assert_eq!(
        git(&repo.path, &["show", "HEAD:first.txt"]),
        "latest work\n"
    );
    assert_eq!(git(&repo.path, &["show", "HEAD:second.txt"]), "new file\n");
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
}

#[test]
fn cancelled_saves_land_without_ai_and_undo_restores_them() {
    let repo = init_repo();
    let base = git(&repo.path, &["rev-parse", "HEAD"]);
    write_file(&repo.path, "tracked.txt", "temporary work\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    write_file(&repo.path, "tracked.txt", "base\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saves = git(&repo.path, &["rev-parse", "HEAD"]);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);

    // This endpoint never responds: a net-zero plan must not need an AI call.
    let unavailable_ai = TcpListener::bind("127.0.0.1:0").unwrap();
    let output = kt(&repo.path, &["land", "--yes"])
        .env(
            "KITE_OPENAI_URL",
            format!("http://{}", unavailable_ai.local_addr().unwrap()),
        )
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "1")
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), base);
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");

    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saves);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
}

#[test]
fn cancelled_root_saves_land_as_one_empty_commit_and_remain_undoable() {
    let repo = support::init_root_kite_repo();
    std::fs::remove_file(repo.path.join("tracked.txt")).unwrap();
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saves = git(&repo.path, &["rev-parse", "HEAD"]);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);

    let unavailable_ai = TcpListener::bind("127.0.0.1:0").unwrap();
    let output = kt(&repo.path, &["land", "--yes", "--tag", "PROJ-123"])
        .env(
            "KITE_OPENAI_URL",
            format!("http://{}", unavailable_ai.local_addr().unwrap()),
        )
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "1")
        .output()
        .unwrap();
    assert_success(&output);

    assert_eq!(
        git(&repo.path, &["rev-list", "--count", "HEAD"]).trim(),
        "1"
    );
    let message = git(&repo.path, &["log", "-1", "--format=%s"]);
    assert_eq!(message.trim(), "chore: empty initial snapshot [PROJ-123]");
    assert_eq!(git(&repo.path, &["ls-tree", "--name-only", "HEAD"]), "");
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);

    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saves);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
}

/// Uncommitted work `kt land --allow-dirty` has to carry: a staged edit with
/// an unstaged edit on top of it, and an untracked file. Returns its status.
fn make_dirty_work(repo: &Path) -> String {
    write_file(repo, "other.txt", "staged work\n");
    git(repo, &["add", "other.txt"]);
    write_file(repo, "other.txt", "unstaged work\n");
    write_file(repo, "pending.txt", "untracked work\n");
    git(repo, &["status", "--porcelain"])
}

fn assert_dirty_work_intact(repo: &Path, status: &str) {
    assert_eq!(git(repo, &["status", "--porcelain"]), status);
    assert_eq!(git(repo, &["show", ":other.txt"]), "staged work\n");
    assert_eq!(
        std::fs::read_to_string(repo.join("other.txt")).unwrap(),
        "unstaged work\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("pending.txt")).unwrap(),
        "untracked work\n"
    );
}

/// Kills `kt land --allow-dirty --yes` while it waits for the AI, or once it
/// is inside a pre-commit hook after the plan was accepted.
#[cfg(unix)]
fn kill_dirty_land(repo: &Path, in_hook: bool) {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};
    use std::process::Stdio;

    let hook = repo.join(".git/hooks/pre-commit");
    let hook_ready = repo.join(".git/kite-test-hook-ready");
    if in_hook {
        std::fs::write(
            &hook,
            "#!/bin/sh\n: > .git/kite-test-hook-ready\nwhile :; do sleep 1; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut command = kt(repo, &["land", "--allow-dirty", "--yes"]);
    let child = command
        .env(
            "KITE_OPENAI_URL",
            format!("http://{}", listener.local_addr().unwrap()),
        )
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "10")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();

    // Always clean up this child's isolated process group, even if setup fails.
    let reached_interruption = std::panic::catch_unwind(|| {
        let stream = accept_ai_request(&listener);
        if in_hook {
            send_plan(stream);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !hook_ready.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(hook_ready.exists(), "CLI never reached the commit hook");
            None
        } else {
            Some(stream)
        }
    });
    let killed = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .output()
        .unwrap();
    let interrupted = child.wait_with_output().unwrap();
    reached_interruption.unwrap();
    assert_success(&killed);
    assert!(!interrupted.status.success());
    if in_hook {
        std::fs::remove_file(hook).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn dirty_work_stays_in_place_when_planning_is_interrupted() {
    let repo = init_repo();
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let status = make_dirty_work(&repo.path);

    kill_dirty_land(&repo.path, false);

    // Nothing is stashed until the plan is accepted, so there is nothing to
    // recover and nothing blocks the next command.
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_dirty_work_intact(&repo.path, &status);
    assert_eq!(git(&repo.path, &["stash", "list"]), "");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
}

#[cfg(unix)]
#[test]
fn dirty_work_recovers_after_interruption_during_a_hook() {
    let repo = init_repo();
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);
    let status = make_dirty_work(&repo.path);

    kill_dirty_land(&repo.path, true);

    let blocked = kt(&repo.path, &[]).output().unwrap();
    assert!(
        !blocked.status.success(),
        "interrupted work must block a new save"
    );
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("kt undo"));
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_dirty_work_intact(&repo.path, &status);
    assert!(git(&repo.path, &["stash", "list"]).contains("kt land temporary work"));
}

/// Finding nothing to land, or answering no, must not cycle the work through
/// `git stash` and leave a backup entry behind for a land that never happened.
#[test]
fn a_dirty_land_that_rewrites_nothing_never_stashes() {
    let unsaved = init_repo();
    let status = make_dirty_work(&unsaved.path);
    let nothing_to_land = kt(&unsaved.path, &["land", "--allow-dirty"])
        .output()
        .unwrap();
    assert_success(&nothing_to_land);
    assert!(String::from_utf8_lossy(&nothing_to_land.stdout).contains("nothing to land"));
    assert_dirty_work_intact(&unsaved.path, &status);
    assert_eq!(git(&unsaved.path, &["stash", "list"]), "");

    let repo = init_repo();
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let status = make_dirty_work(&repo.path);
    let mut command = kt(&repo.path, &["land", "--allow-dirty"]);
    for key in [
        "KITE_OPENAI_API_KEY",
        "OPENAI_API_KEY",
        "KITE_API_KEY",
        "OPENAI_KEY",
        "AI_GATEWAY_API_KEY",
    ] {
        command.env_remove(key);
    }
    let mut declined = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Without AI: a manual commit message, then "no" at the plan.
    declined
        .stdin
        .take()
        .unwrap()
        .write_all(b"feat: manual\nn\n")
        .unwrap();
    let declined = declined.wait_with_output().unwrap();
    assert_success(&declined);
    assert!(String::from_utf8_lossy(&declined.stdout).contains("Aborted"));
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_dirty_work_intact(&repo.path, &status);
    assert_eq!(git(&repo.path, &["stash", "list"]), "");
}

#[test]
fn edits_made_while_planning_are_not_committed() {
    let repo = init_repo();
    save(&repo.path);
    let head = git(&repo.path, &["rev-parse", "HEAD"]);
    let path = repo.path.clone();
    let output = land(&repo.path, false, move || {
        write_file(&path, "tracked.txt", "unsaved\n")
    });
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("worktree changed"));
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(repo.path.join("tracked.txt")).unwrap(),
        "unsaved\n"
    );
}

#[test]
fn commits_made_while_planning_are_not_rewritten() {
    let repo = init_repo();
    save(&repo.path);
    let path = repo.path.clone();
    let output = land(&repo.path, false, move || {
        write_file(&path, "other.txt", "new commit\n");
        git(&path, &["add", "other.txt"]);
        git(&path, &["commit", "-qm", "feat: new work"]);
    });
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("HEAD changed"));
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]).trim(),
        "feat: new work"
    );
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
}

#[test]
fn dirty_land_restores_staging_and_keeps_a_named_backup() {
    let repo = init_repo();
    save(&repo.path);
    let status = make_dirty_work(&repo.path);
    let output = land(&repo.path, true, || {});
    assert_success(&output);
    assert_dirty_work_intact(&repo.path, &status);
    assert!(git(&repo.path, &["stash", "list"]).contains("kt land temporary work"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Backup retained in `git stash`"));
}

/// `AI_GATEWAY_API_KEY` is a gateway's key. With no base URL configured, or
/// one naming OpenAI, the only place to send it would be OpenAI itself.
#[test]
fn a_gateway_key_alone_is_not_sent_to_the_default_endpoint() {
    for base_url in [None, Some("https://api.openai.com/v1")] {
        let repo = init_repo();
        save(&repo.path);
        let mut command = kt(&repo.path, &["land", "--yes"]);
        for unset in [
            "KITE_OPENAI_API_KEY",
            "OPENAI_API_KEY",
            "KITE_API_KEY",
            "OPENAI_KEY",
            "KITE_OPENAI_URL",
            "KITE_OPENAI_BASE_URL",
            "OPENAI_URL",
            "OPENAI_BASE_URL",
        ] {
            command.env_remove(unset);
        }
        if let Some(base_url) = base_url {
            command.env("OPENAI_BASE_URL", base_url);
        }
        let output = command
            .env("AI_GATEWAY_API_KEY", "gateway-key")
            // Should the rule ever break, the key still must not leave this machine.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .output()
            .unwrap();

        assert!(!output.status.success(), "{base_url:?}");
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(
            shown.contains("AI_GATEWAY_API_KEY is only used together with a base URL"),
            "{base_url:?}: {shown}"
        );
    }
}

/// `commit.cleanup=strip` drops `#` lines. What the plan showed is what is
/// committed, so a line ahead of a `[kite] save` subject cannot turn the
/// landed commit into a save, and a Markdown heading in its body stays.
#[test]
fn a_landed_message_is_committed_as_planned_whatever_commit_cleanup_says() {
    let repo = init_repo();
    git(&repo.path, &["config", "commit.cleanup", "strip"]);
    save(&repo.path);
    let message = "# tracked.txt\n[kite] save 12:00:00\n\n# Why\n\nThe body.";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        respond_with_model_output(
            accept_ai_request(&listener),
            &serde_json::json!({"groups": [{"message": message, "files": ["tracked.txt"]}]}),
        );
    });
    let output = kt(&repo.path, &["land", "--yes"])
        .env("KITE_OPENAI_URL", format!("http://{address}"))
        .env("KITE_OPENAI_API_KEY", "local-test")
        .env("KITE_OPENAI_TIMEOUT_SECS", "10")
        .output()
        .unwrap();
    server.join().unwrap();

    assert_success(&output);
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%B"]).trim_end(),
        message
    );
}

/// `kt land | head` closes stdout early. `println!` panics on the next line,
/// which used to stop the land wherever it happened to be printing: before the
/// rewrite, or after it with the uncommitted work still stashed.
#[test]
fn a_dirty_land_finishes_when_nobody_reads_its_output() {
    let repo = init_repo();
    save(&repo.path);
    let status = make_dirty_work(&repo.path);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || send_plan(accept_ai_request(&listener)));
    // A pipe whose reader is already gone, so every write to it fails.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = kt(&repo.path, &["land", "--yes", "--allow-dirty"])
        .env("KITE_OPENAI_URL", format!("http://{address}"))
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "10")
        .stdout(writer)
        .output()
        .unwrap();
    server.join().unwrap();

    assert_success(&output);
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]),
        "feat: landed\n"
    );
    assert_dirty_work_intact(&repo.path, &status);
}

#[cfg(unix)]
#[test]
fn dirty_land_cleanup_cannot_discard_another_worktrees_pending_work() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_repo();
    let peer_holder = TempDir::new("kite-peer-worktree");
    let peer = peer_holder.path.join("checkout");
    git(
        &repo.path,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "peer",
            peer.to_str().unwrap(),
        ],
    );
    write_file(&peer, "precious.txt", "unrelated work\n");
    save(&repo.path);
    write_file(&repo.path, "pending.txt", "my pending work\n");

    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|path| path.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    let wrappers = TempDir::new("kite-stash-race");
    let wrapper = wrappers.path.join("git");
    // Push a linked-worktree stash on top of Kite's own each time Kite looks
    // its entry up, so stash@{0} is never Kite's. Restoring must still apply
    // Kite's entry, and must preserve the peer's work whether it remains in
    // the peer checkout or has moved into its stash.
    std::fs::write(&wrapper, r#"#!/bin/sh
# Matched anywhere: Kite's own `-c` settings come before the subcommand.
case " $* " in *" stash list "*) ;; *) exec "$KITE_TEST_REAL_GIT" "$@" ;; esac
"$KITE_TEST_REAL_GIT" "$@" || exit $?
"$KITE_TEST_REAL_GIT" -C "$KITE_TEST_PEER" stash push -u -m 'concurrent peer backup' >/dev/null || exit $?
"#).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![wrappers.path.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || send_plan(accept_ai_request(&listener)));
    let output = kt(&repo.path, &["land", "--yes", "--allow-dirty"])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("KITE_TEST_REAL_GIT", real_git)
        .env("KITE_TEST_PEER", &peer)
        .env("KITE_OPENAI_URL", format!("http://{address}"))
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "10")
        .output()
        .unwrap();
    server.join().unwrap();
    assert_success(&output);

    let stashes = git(&repo.path, &["stash", "list", "--format=%gs"]);
    let subjects: Vec<&str> = stashes.lines().collect();
    assert!(
        matches!(subjects[..], [peer, kite] if peer.ends_with(": concurrent peer backup")
            && kite.contains("kt land temporary work")),
        "{stashes}"
    );
    assert_eq!(
        git(&repo.path, &["show", "stash@{0}^3:precious.txt"]),
        "unrelated work\n",
        "another worktree's work disappeared"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path.join("pending.txt")).unwrap(),
        "my pending work\n"
    );
}

#[test]
fn undo_does_not_overwrite_fetched_remote_work() {
    let repo = init_repo();
    let remote = TempDir::new("kite-undo-remote");
    git(&remote.path, &["init", "--bare"]);
    git(
        &repo.path,
        &["remote", "add", "origin", remote.path.to_str().unwrap()],
    );
    let branch = git(&repo.path, &["branch", "--show-current"])
        .trim()
        .to_string();
    git(&repo.path, &["push", "origin", &branch]);
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    assert_success(&land(&repo.path, false, || {}));
    let landed = git(&repo.path, &["rev-parse", "HEAD"]);
    git(&repo.path, &["push", "origin", &branch]);
    write_file(&repo.path, "other.txt", "teammate work\n");
    git(&repo.path, &["add", "other.txt"]);
    git(&repo.path, &["commit", "-qm", "feat: teammate work"]);
    git(&repo.path, &["push", "origin", &branch]);
    let newer = git(&repo.path, &["rev-parse", "HEAD"]);
    git(&repo.path, &["reset", "--hard", landed.trim()]);
    let undo = kt(&repo.path, &["undo"]).output().unwrap();
    assert_success(&undo);
    assert!(String::from_utf8_lossy(&undo.stdout).contains("left untouched"));
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), newer);
}

#[test]
fn undo_reverts_origin_only_when_it_holds_the_land() {
    let repo = init_repo();
    let remote = TempDir::new("kite-undo-remote");
    git(&remote.path, &["init", "--bare"]);
    git(
        &repo.path,
        &["remote", "add", "origin", remote.path.to_str().unwrap()],
    );
    let branch = git(&repo.path, &["branch", "--show-current"])
        .trim()
        .to_string();
    git(&repo.path, &["push", "origin", &branch]);
    let published = git(&remote.path, &["rev-parse", &branch]);
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);

    // A local land never reached origin, so undoing it has nothing to say
    // about the remote and nothing to push.
    assert_success(&land(&repo.path, false, || {}));
    let undo = kt(&repo.path, &["undo"]).output().unwrap();
    assert_success(&undo);
    let stdout = String::from_utf8_lossy(&undo.stdout);
    assert!(
        stdout.lines().count() == 1 && stdout.contains("Restored pre-land saves"),
        "{stdout}"
    );
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), published);

    // A published land is reverted on origin too, and says so.
    assert_success(&land(&repo.path, false, || {}));
    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    let undo = kt(&repo.path, &["undo"]).output().unwrap();
    assert_success(&undo);
    assert!(
        String::from_utf8_lossy(&undo.stdout).contains("Restored the saves on `origin/"),
        "{}",
        String::from_utf8_lossy(&undo.stdout)
    );
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), saved);
}

#[test]
fn undo_reverts_origin_without_a_tracking_ref() {
    let repo = init_repo();
    let remote = TempDir::new("kite-undo-remote");
    git(&remote.path, &["init", "--bare"]);
    let base = git(&repo.path, &["branch", "--show-current"])
        .trim()
        .to_string();
    // Fetching only the base branch means publishing `feature` never creates
    // `origin/feature` locally.
    git(
        &repo.path,
        &[
            "remote",
            "add",
            "-t",
            &base,
            "origin",
            remote.path.to_str().unwrap(),
        ],
    );
    git(&repo.path, &["push", "origin", &base]);
    git(&repo.path, &["switch", "-c", "feature"]);
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);

    // Asking origin finds no `feature`, so an unpublished land stays quiet.
    assert_success(&land(&repo.path, false, || {}));
    let undo = kt(&repo.path, &["undo"]).output().unwrap();
    assert_success(&undo);
    let stdout = String::from_utf8_lossy(&undo.stdout);
    assert!(
        stdout.lines().count() == 1 && stdout.contains("Restored pre-land saves"),
        "{stdout}"
    );

    assert_success(&land(&repo.path, false, || {}));
    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    assert_eq!(
        git(&repo.path, &["for-each-ref", "refs/remotes/origin/feature"]),
        ""
    );
    let undo = kt(&repo.path, &["undo"]).output().unwrap();
    assert_success(&undo);
    assert!(
        String::from_utf8_lossy(&undo.stdout).contains("Restored the saves on `origin/feature`"),
        "{}",
        String::from_utf8_lossy(&undo.stdout)
    );
    assert_eq!(git(&remote.path, &["rev-parse", "feature"]), saved);
}

#[test]
fn interrupted_undo_preserves_edits_made_after_the_interruption() {
    let repo = init_repo();
    save(&repo.path);
    assert_success(&land(&repo.path, false, || {}));
    let head = git(&repo.path, &["rev-parse", "HEAD"]);
    let record = git(&repo.path, &["cat-file", "blob", "refs/kite/land_state"]);
    let mut record: serde_json::Value = serde_json::from_str(&record).unwrap();
    record["phase"] = "undoing".into();
    record["from_head"] = head.trim().into();
    record["owner"] = record["land"]["owner"].clone();
    let mut hash = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(&repo.path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hash.stdin
        .take()
        .unwrap()
        .write_all(record.to_string().as_bytes())
        .unwrap();
    let hash = hash.wait_with_output().unwrap();
    assert_success(&hash);
    let oid = String::from_utf8(hash.stdout).unwrap();
    git(
        &repo.path,
        &["update-ref", "refs/kite/land_state", oid.trim()],
    );
    write_file(&repo.path, "tracked.txt", "work after crash\n");
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(
        std::fs::read_to_string(repo.path.join("tracked.txt")).unwrap(),
        "work after crash\n"
    );
}

#[cfg(unix)]
#[test]
fn successful_formatter_lands_in_one_pass_and_remains_undoable() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    write_file(&repo.path, "tracked.txt", "editor formatting\n");
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'formatted\\n' > tracked.txt\ngit add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);
    let output = land(&repo.path, false, || {});
    assert_success(&output);
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(
        git(&repo.path, &["show", "HEAD:tracked.txt"]),
        "formatted\n"
    );
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("tracked.txt")).unwrap(),
        "formatted\n"
    );
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(
        git(&repo.path, &["show", "HEAD:tracked.txt"]),
        "editor formatting\n"
    );
}

#[cfg(unix)]
#[test]
fn successful_formatter_restores_dirty_work_and_staging() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'formatted\\n' > tracked.txt\ngit add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let status = make_dirty_work(&repo.path);

    assert_success(&land(&repo.path, true, || {}));
    assert_eq!(
        git(&repo.path, &["show", "HEAD:tracked.txt"]),
        "formatted\n"
    );
    assert_dirty_work_intact(&repo.path, &status);
}

#[cfg(unix)]
#[test]
fn formatter_only_change_is_removed_in_one_land() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    let base = git(&repo.path, &["rev-parse", "HEAD"]);
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'base\\n' > tracked.txt\ngit add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_success(&land(&repo.path, false, || {}));
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), base);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
}

/// With the pending edit staged, `git stash apply --index` refuses as a whole
/// once a hook has rewritten the same lines, and would refuse every time it
/// was tried again. The work comes back merged into the file instead of
/// staying stashed behind a `kt undo` that cannot succeed, and its backup is
/// kept.
#[cfg(unix)]
#[test]
fn formatter_conflict_restores_the_work_and_keeps_its_backup() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'formatted\\n' > tracked.txt\ngit add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_file(&repo.path, "tracked.txt", "pending work\n");
    git(&repo.path, &["add", "tracked.txt"]);

    let output = land(&repo.path, true, || {});
    assert_success(&output);
    assert_eq!(
        git(&repo.path, &["show", "HEAD:tracked.txt"]),
        "formatted\n"
    );
    assert!(
        std::fs::read_to_string(repo.path.join("tracked.txt"))
            .unwrap()
            .contains("pending work\n")
    );
    assert_eq!(
        git(&repo.path, &["show", "stash@{0}:tracked.txt"]),
        "pending work\n"
    );
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());

    let next = kt(&repo.path, &[]).output().unwrap();
    assert!(!String::from_utf8_lossy(&next.stderr).contains("kt undo"));
}

#[cfg(unix)]
#[test]
fn successful_hook_cannot_stage_files_outside_the_plan() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nprintf 'formatted\\n' > tracked.txt\nprintf 'unrelated\\n' > other.txt\ngit add tracked.txt other.txt\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = land(&repo.path, false, || {});
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("outside this commit's planned files")
    );
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(
        std::fs::read_to_string(repo.path.join("other.txt")).unwrap(),
        "unrelated\n"
    );
    assert_eq!(git(&repo.path, &["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn post_commit_staging_is_preserved_without_being_reported_as_landed() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let hook = repo.path.join(".git/hooks/post-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'too late\\n' > tracked.txt\ngit add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = land(&repo.path, false, || {});
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("left staged changes"));
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(
        std::fs::read_to_string(repo.path.join("tracked.txt")).unwrap(),
        "too late\n"
    );
    assert_eq!(git(&repo.path, &["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn empty_root_land_checks_post_commit_staging() {
    use std::os::unix::fs::PermissionsExt;
    let repo = support::init_root_kite_repo();
    git(&repo.path, &["rm", "tracked.txt"]);
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let hook = repo.path.join(".git/hooks/post-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'too late\\n' > unrelated.txt\ngit add unrelated.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = kt(&repo.path, &["land", "--yes"]).output().unwrap();
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("left staged changes"));
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(
        std::fs::read_to_string(repo.path.join("unrelated.txt")).unwrap(),
        "too late\n"
    );
    assert_eq!(git(&repo.path, &["diff", "--cached", "--name-only"]), "");
}

#[cfg(unix)]
#[test]
fn rejected_hook_returns_to_original_branch_and_can_retry_without_recreating_worktree() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);
    write_file(&repo.path, ".git/info/exclude", "node_modules/\n");
    write_file(
        &repo.path,
        "node_modules/installed.txt",
        "installed dependencies\n",
    );
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\necho 'lint failed' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = land(&repo.path, false, || {});
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("lint failed"));
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo.path, &["branch", "--list", "kite-landing-*"]), "");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("node_modules/installed.txt")).unwrap(),
        "installed dependencies\n"
    );

    std::fs::remove_file(hook).unwrap();
    assert_success(&land(&repo.path, false, || {}));
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&repo.path, &["branch", "--list", "kite-landing-*"]), "");
    assert!(repo.path.join("node_modules/installed.txt").is_file());
}

/// Answers planning requests the way a model would, several at a time: one
/// commit per window holding all its files, or one message per save.
struct FakeModel {
    address: std::net::SocketAddr,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    server: std::thread::JoinHandle<usize>,
}

impl FakeModel {
    fn start(status: u16) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stopping = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let mut answering = Vec::new();
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        answering.push(std::thread::spawn(move || answer(stream, status)))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("{error}"),
                }
            }
            let answered = answering.len();
            for thread in answering {
                thread.join().unwrap();
            }
            answered
        });
        Self {
            address,
            stop,
            server,
        }
    }

    fn land(&self, repo: &Path, args: &[&str]) -> Output {
        self.configure(kt(repo, args)).output().unwrap()
    }

    /// Points a `kt` command, however it is launched, at this model.
    fn configure(&self, mut command: Command) -> Command {
        command
            .env("KITE_OPENAI_URL", format!("http://{}", self.address))
            .env("KITE_OPENAI_API_KEY", "local-test-key")
            .env("KITE_OPENAI_TIMEOUT_SECS", "10")
            .stdin(std::process::Stdio::null());
        command
    }

    /// How many requests were made.
    fn finish(self) -> usize {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.server.join().unwrap()
    }
}

fn answer(stream: TcpStream, status: u16) {
    let body = read_ai_request(&stream);
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let context: serde_json::Value =
        serde_json::from_str(request["input"].as_str().unwrap()).unwrap();

    let reply = if let Some(saves) = context["saves"].as_array() {
        let messages: Vec<serde_json::Value> = saves
            .iter()
            .map(|save| {
                serde_json::json!({
                    "id": save["id"],
                    "message": format!("feat: change {}", save["changed_files"][0].as_str().unwrap()),
                })
            })
            .collect();
        serde_json::json!({ "messages": messages })
    } else {
        let message = match context["history_slice"]["position"].as_u64() {
            Some(position) => format!("feat: window {position}"),
            None => "feat: landed".to_string(),
        };
        serde_json::json!({"groups": [{"message": message, "files": context["changed_files"]}]})
    };
    let body = match status {
        200 => serde_json::json!({ "output_text": reply.to_string() }).to_string(),
        _ => serde_json::json!({ "error": { "message": "Incorrect API key." } }).to_string(),
    };
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

/// One save per entry, each touching its own file and a shared one, made at
/// the given number of minutes after an arbitrary start.
fn timed_saves(repo: &Path, minutes: &[i64]) -> Vec<String> {
    minutes
        .iter()
        .enumerate()
        .map(|(index, minute)| {
            write_file(repo, &format!("work/step_{index:02}.txt"), "done\n");
            write_file(repo, "shared.txt", &format!("after step {index}\n"));
            save_at(repo, *minute, &index.to_string())
        })
        .collect()
}

/// Saves the files as they are, at the given number of minutes after the
/// same arbitrary start.
fn save_at(repo: &Path, minute: i64, name: &str) -> String {
    git(repo, &["add", "-A"]);
    let date = format!("@{} +0000", 1_790_000_000 + minute * 60);
    let committed = Command::new("git")
        .args(["commit", "-qm", &format!("[kite] save {name}")])
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_DATE", &date)
        .current_dir(repo)
        .output()
        .unwrap();
    assert_success(&committed);
    git(repo, &["rev-parse", "HEAD"]).trim().to_string()
}

fn tree_of(repo: &Path, revision: &str) -> String {
    git(repo, &["rev-parse", &format!("{revision}^{{tree}}")])
}

/// Trees of the commits on top of `base`, oldest first.
fn landed_trees(repo: &Path, base: &str) -> Vec<String> {
    git(
        repo,
        &["log", "--reverse", "--format=%T", &format!("{base}..HEAD")],
    )
    .lines()
    .map(|tree| format!("{tree}\n"))
    .collect()
}

#[test]
fn a_fine_land_follows_the_history_in_windows() {
    let repo = init_repo();
    let base = git(&repo.path, &["rev-parse", "HEAD"]).trim().to_string();
    // Ten saves a minute apart, a two-hour pause, then a busy stretch that
    // outgrows one window.
    let minutes: Vec<i64> = (0..10).chain((0..20).map(|minute| 130 + minute)).collect();
    let saves = timed_saves(&repo.path, &minutes);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);

    let model = FakeModel::start(200);
    let output = model.land(&repo.path, &["land", "--yes", "--granularity", "fine"]);
    let requests = model.finish();
    assert_success(&output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Plan: 30 saves → 3 commits in 3 windows"),
        "{stdout}"
    );
    assert!(stdout.contains("Saves 11-22"), "{stdout}");
    assert_eq!(requests, 3);
    assert_eq!(
        git(
            &repo.path,
            &["log", "--reverse", "--format=%s", &format!("{base}..HEAD")]
        ),
        "feat: window 1\nfeat: window 2\nfeat: window 3\n"
    );
    // Each commit is exactly the save its window ends on.
    assert_eq!(
        landed_trees(&repo.path, &base),
        [&saves[9], &saves[21], &saves[29]].map(|save| tree_of(&repo.path, save))
    );
    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo.path, &["worktree", "list"]).lines().count(), 1);

    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]).trim(), saves[29]);
}

#[test]
fn a_per_save_land_keeps_every_save_and_rewrites_its_message() {
    let repo = init_repo();
    let base = git(&repo.path, &["rev-parse", "HEAD"]).trim().to_string();
    let minutes: Vec<i64> = (0..10).collect();
    let saves = timed_saves(&repo.path, &minutes);
    write_file(&repo.path, "pending.txt", "uncommitted work\n");

    let model = FakeModel::start(200);
    let output = model.land(
        &repo.path,
        &[
            "land",
            "-y",
            "-g",
            "per-save",
            "--allow-dirty",
            "--tag",
            "PROJ-7",
        ],
    );
    let requests = model.finish();
    assert_success(&output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Plan: 10 saves → 10 commits, one per save"),
        "{stdout}"
    );
    // Eight saves fit one request; the other two take a second.
    assert_eq!(requests, 2);
    assert_eq!(
        landed_trees(&repo.path, &base),
        saves
            .iter()
            .map(|save| tree_of(&repo.path, save))
            .collect::<Vec<_>>()
    );
    let subjects = git(
        &repo.path,
        &["log", "--reverse", "--format=%s", &format!("{base}..HEAD")],
    );
    assert_eq!(
        subjects.lines().next(),
        Some("feat: change shared.txt [PROJ-7]"),
        "{subjects}"
    );
    assert!(!subjects.contains("[kite] save"), "{subjects}");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("pending.txt")).unwrap(),
        "uncommitted work\n"
    );
}

#[test]
fn a_fine_land_without_ai_fails_cleanly_and_asks_for_nothing() {
    let repo = init_repo();
    let saves = timed_saves(&repo.path, &[0, 1, 2]);

    for args in [
        &["land", "-g", "fine"][..],
        &["land", "--yes", "-g", "per-save"],
    ] {
        let model = FakeModel::start(401);
        let output = model.land(&repo.path, args);
        model.finish();

        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("AI planning failed for saves"), "{stderr}");
        assert!(stderr.contains("check the API key"), "{stderr}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("commit message"),
            "a windowed land must not fall back to one manual message"
        );
        assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]).trim(), saves[2]);
        assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    }
}

#[cfg(unix)]
#[test]
fn an_interrupted_fine_land_recovers_with_undo() {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};

    let repo = init_repo();
    let saves = timed_saves(&repo.path, &[0, 1, 2, 3]);
    let branch = git(&repo.path, &["symbolic-ref", "HEAD"]);
    let ready = repo.path.join(".git/kite-test-hook-ready");
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\n: > \"$KITE_TEST_READY\"\nwhile :; do sleep 1; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let model = FakeModel::start(200);
    let child = kt(&repo.path, &["land", "--yes", "-g", "fine"])
        .env("KITE_OPENAI_URL", format!("http://{}", model.address))
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_TEST_READY", &ready)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let killed = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .output()
        .unwrap();
    child.wait_with_output().unwrap();
    model.finish();
    assert!(ready.exists(), "the land never reached its commit hook");
    assert_success(&killed);
    std::fs::remove_file(hook).unwrap();

    // The private checkout outlived the process; recovery removes it.
    assert_eq!(git(&repo.path, &["worktree", "list"]).lines().count(), 2);
    let blocked = kt(&repo.path, &[]).output().unwrap();
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("kt undo"));
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());

    assert_eq!(git(&repo.path, &["symbolic-ref", "HEAD"]), branch);
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]).trim(), saves[3]);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
    assert_eq!(git(&repo.path, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&repo.path, &["branch", "--list", "kite-landing-*"]), "");
}

/// The private checkout holds every saved file, including ones a later save
/// deleted. A shared temp directory and a permissive umask must not expose it.
#[cfg(unix)]
#[test]
fn a_fine_land_keeps_its_private_checkout_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_repo();
    std::fs::set_permissions(&repo.path, std::fs::Permissions::from_mode(0o700)).unwrap();
    timed_saves(&repo.path, &[0, 1, 2]);
    // A world-readable temp directory, unlike the per-user one macOS uses.
    let shared_temp = TempDir::new("kite-shared-temp");
    std::fs::set_permissions(&shared_temp.path, std::fs::Permissions::from_mode(0o777)).unwrap();
    let modes = repo.path.join(".git/kite-test-modes");
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nls -ld .. \"$PWD\" > \"$KITE_TEST_MODES\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let model = FakeModel::start(200);
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "umask 000 && exec \"$0\" \"$@\"",
            env!("CARGO_BIN_EXE_kt"),
        ])
        .args(["land", "--yes", "-g", "fine"])
        .current_dir(&repo.path)
        .env("TMPDIR", &shared_temp.path)
        .env("KITE_TEST_MODES", &modes);
    let output = model.configure(command).output().unwrap();
    model.finish();
    assert_success(&output);

    let listed = std::fs::read_to_string(&modes).unwrap();
    let mut lines = listed.lines();
    let folder = lines.next().unwrap();
    assert!(folder.starts_with("drwx------"), "{listed}");
    assert!(lines.next().unwrap().contains("kite-land-"), "{listed}");
    // Nothing is left behind in the shared directory.
    assert_eq!(std::fs::read_dir(&shared_temp.path).unwrap().count(), 0);
}

/// Saves a superproject commit at `minute`, after `change` has run in it.
fn timed_save(repo: &Path, minute: i64, label: &str, change: impl FnOnce()) -> String {
    change();
    git(repo, &["add", "-A"]);
    let date = format!("@{} +0000", 1_790_000_000 + minute * 60);
    let committed = Command::new("git")
        .args(["commit", "-qm", &format!("[kite] save {label}")])
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_DATE", &date)
        .current_dir(repo)
        .output()
        .unwrap();
    assert_success(&committed);
    git(repo, &["rev-parse", "HEAD"]).trim().to_string()
}

/// Submodule pointers are saved as commits, not files. The private checkout
/// has no submodule checked out, so they must land from the saves.
#[test]
fn windowed_lands_carry_submodule_pointers() {
    let library = init_repo();
    let commits: Vec<String> = ["second", "third"]
        .iter()
        .map(|label| {
            git(
                &library.path,
                &[
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    &format!("feat: {label}"),
                ],
            );
            git(&library.path, &["rev-parse", "HEAD"])
                .trim()
                .to_string()
        })
        .collect();
    let library_url = library.path.to_str().unwrap();

    let repo = init_repo();
    git(&repo.path, &["clone", "-q", library_url, "module"]);
    git(&repo.path.join("module"), &["checkout", "-q", "HEAD~2"]);
    git(&repo.path, &["add", "module"]);
    git(&repo.path, &["commit", "-qm", "chore: add module"]);
    let base = git(&repo.path, &["rev-parse", "HEAD"]).trim().to_string();

    let module = repo.path.join("module");
    let extra = repo.path.join("extra");
    let saves = [
        timed_save(&repo.path, 0, "1", || {
            git(&module, &["checkout", "-q", &commits[0]]);
            write_file(&repo.path, "notes.txt", "moved the module\n");
        }),
        // After a pause, so it is a window of its own: a pointer is added...
        timed_save(&repo.path, 120, "2", || {
            git(&module, &["checkout", "-q", &commits[1]]);
            git(&repo.path, &["clone", "-q", library_url, "extra"]);
        }),
        // ...and removed again.
        timed_save(&repo.path, 121, "3", || {
            git(&repo.path, &["rm", "-q", "--cached", "extra"]);
            std::fs::remove_dir_all(&extra).unwrap();
            write_file(&repo.path, "notes.txt", "dropped the extra module\n");
        }),
    ];
    let save_trees: Vec<String> = saves.iter().map(|save| tree_of(&repo.path, save)).collect();

    for (granularity, expected) in [
        ("fine", vec![save_trees[0].clone(), save_trees[2].clone()]),
        ("per-save", save_trees.clone()),
    ] {
        let model = FakeModel::start(200);
        let output = model.land(&repo.path, &["land", "--yes", "-g", granularity]);
        model.finish();
        assert_success(&output);

        assert_eq!(landed_trees(&repo.path, &base), expected, "{granularity}");
        assert_eq!(
            git(&repo.path, &["status", "--porcelain"]),
            "",
            "{granularity}"
        );
        assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
        assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]).trim(), saves[2]);
    }
}

/// Git refuses a repository another user owns, which is common in
/// containers. That has to be reported with Git's own fix, not mistaken for
/// "not a repository" and answered with the help text.
#[test]
fn a_repository_git_refuses_is_reported_instead_of_showing_help() {
    let repo = init_repo();
    write_file(&repo.path, "tracked.txt", "work\n");

    // `safe.directory`, which CI images often set to `*`, lifts the check, and
    // Git reads it only from system and global config.
    let output = kt(&repo.path, &[])
        .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("dubious ownership"), "{stderr}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Usage:"));
}

/// A shallow clone hides the parent of its oldest commit, so saves reaching
/// that edge look like saves reaching the root. Landed as such they become one
/// parentless commit holding the whole tree, which a publish then puts over
/// the branch's real history; undoing the oldest one unmakes the branch.
#[test]
fn saves_at_the_edge_of_a_shallow_clone_are_refused() {
    let origin = init_repo();
    save(&origin.path);
    let shallow = TempDir::new("kite-shallow");
    // A plain path would ignore `--depth`.
    let url = format!("file://{}", origin.path.display());
    git(
        &shallow.path,
        &["clone", "-q", "--depth", "1", &url, "clone"],
    );
    let clone = shallow.path.join("clone");
    let head = git(&clone, &["rev-parse", "HEAD"]);

    // Never answers: refusing must not take an AI call.
    let unavailable_ai = TcpListener::bind("127.0.0.1:0").unwrap();
    for command in [&["land", "--yes"][..], &["undo"]] {
        let output = kt(&clone, command)
            .env(
                "KITE_OPENAI_URL",
                format!("http://{}", unavailable_ai.local_addr().unwrap()),
            )
            .env("KITE_OPENAI_API_KEY", "local-test-key")
            .env("KITE_OPENAI_TIMEOUT_SECS", "1")
            .output()
            .unwrap();

        assert!(!output.status.success(), "kt {command:?} should refuse");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("git fetch --unshallow"), "{stderr}");
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&clone, &["status", "--porcelain"]), "");
    }

    // With nothing to save there is nothing to refuse, even though the saves
    // cannot be counted.
    assert_success(&kt(&clone, &[]).output().unwrap());
}

/// `git add -A` records a repository inside the worktree as a pointer to its
/// commit, and warns that its files are not included on the stderr of a
/// command Kite runs quietly. The save has to say so itself.
#[test]
fn a_nested_repository_saved_as_a_pointer_is_called_out() {
    let library = init_repo();
    git(
        &library.path,
        &["commit", "-q", "--allow-empty", "-m", "feat: second"],
    );
    let library_url = library.path.to_str().unwrap();
    let repo = init_repo();
    let save_output = || {
        let output = kt(&repo.path, &[]).output().unwrap();
        assert_success(&output);
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    git(&repo.path, &["clone", "-q", library_url, "vendor/lib"]);
    let stdout = save_output();
    assert!(
        stdout.contains("`vendor/lib` is a Git repository of its own"),
        "{stdout}"
    );
    assert!(git(&repo.path, &["ls-tree", "HEAD", "vendor/lib"]).starts_with("160000 commit"));

    // Moving a pointer that is already recorded is ordinary work...
    git(&repo.path.join("vendor/lib"), &["checkout", "-q", "HEAD~1"]);
    let stdout = save_output();
    assert!(!stdout.contains("vendor/lib"), "{stdout}");

    // ...and so is a repository the user staged on purpose.
    git(&repo.path, &["clone", "-q", library_url, "chosen"]);
    git(&repo.path, &["add", "chosen"]);
    let stdout = save_output();
    assert!(!stdout.contains("chosen"), "{stdout}");
}

/// The note names the repository escaped, so the name cannot redraw the very
/// line that warns about it.
#[cfg(unix)]
#[test]
fn a_nested_repository_note_shows_its_name_escaped() {
    let library = init_repo();
    let repo = init_repo();
    git(
        &repo.path,
        &["clone", "-q", library.path.to_str().unwrap(), "odd\rname"],
    );

    let output = kt(&repo.path, &[]).output().unwrap();

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("`odd\\rname` is a Git repository of its own"),
        "{stdout}"
    );
}

/// A repository whose `origin` fetches only its default branch, as a
/// single-branch or shallow clone does, with a published feature branch.
fn single_branch_clone_with_published_saves() -> (TempDir, TempDir) {
    let repo = init_repo();
    let remote = TempDir::new("kite-single-branch");
    git(&remote.path, &["init", "--bare"]);
    let base = git(&repo.path, &["branch", "--show-current"]);
    git(
        &repo.path,
        &[
            "remote",
            "add",
            "-t",
            base.trim(),
            "origin",
            remote.path.to_str().unwrap(),
        ],
    );
    git(&repo.path, &["push", "origin", base.trim()]);
    git(&repo.path, &["switch", "-c", "feature"]);
    save(&repo.path);
    git(&repo.path, &["push", "origin", "feature"]);
    (repo, remote)
}

/// Without a tracking ref, the saves on origin are only known from the fetch
/// itself. Missing them made every publish after a land a plain push, which
/// origin rejects, with advice that a single-branch clone cannot follow.
#[test]
fn publish_replaces_landed_saves_without_a_tracking_ref() {
    let (repo, remote) = single_branch_clone_with_published_saves();
    assert_eq!(
        git(&repo.path, &["for-each-ref", "refs/remotes/origin/feature"]),
        ""
    );
    assert_success(&land(&repo.path, false, || {}));

    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());

    assert_eq!(
        git(&remote.path, &["rev-parse", "feature"]),
        git(&repo.path, &["rev-parse", "HEAD"])
    );
}

/// Saves pushed from another machine look just like the ones a land replaces,
/// but this land never saw them, so publishing must ask before dropping them.
#[test]
fn publish_asks_before_discarding_saves_the_land_did_not_replace() {
    let (repo, remote) = single_branch_clone_with_published_saves();
    let other = TempDir::new("kite-other-machine");
    let clone = other.path.join("clone");
    git(
        &other.path,
        &[
            "clone",
            "-q",
            "--template=",
            "--branch",
            "feature",
            remote.path.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    write_file(&clone, "other.txt", "work from another machine\n");
    git(&clone, &["add", "other.txt"]);
    git(
        &clone,
        &[
            "-c",
            "user.name=Other",
            "-c",
            "user.email=other@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "[kite] save 13:00:00",
        ],
    );
    git(&clone, &["push", "-q", "origin", "feature"]);
    let theirs = git(&remote.path, &["rev-parse", "feature"]);
    assert_success(&land(&repo.path, false, || {}));

    let mut publish = kt(&repo.path, &["publish"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    publish.stdin.take().unwrap().write_all(b"n\n").unwrap();
    let output = publish.wait_with_output().unwrap();

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Publishing will discard them"), "{stdout}");
    assert_eq!(git(&remote.path, &["rev-parse", "feature"]), theirs);
}

/// A completed land vouches for the remote saves only while the branch still
/// holds what it landed. Reset below the land, and replacing origin would also
/// drop the human commits under those saves, so publishing must ask again.
#[test]
fn publish_asks_again_once_the_branch_no_longer_holds_the_land() {
    let repo = init_repo();
    let remote = TempDir::new("kite-reset-publish");
    git(&remote.path, &["init", "--bare"]);
    git(
        &repo.path,
        &["remote", "add", "origin", remote.path.to_str().unwrap()],
    );
    let base_branch = git(&repo.path, &["branch", "--show-current"]);
    git(&repo.path, &["push", "-q", "origin", base_branch.trim()]);
    git(&repo.path, &["switch", "-q", "-c", "feature"]);
    let base = git(&repo.path, &["rev-parse", "HEAD"]);
    write_file(&repo.path, "human.txt", "a teammate's work\n");
    git(&repo.path, &["add", "human.txt"]);
    git(&repo.path, &["commit", "-qm", "feat: human work"]);
    save(&repo.path);
    git(&repo.path, &["push", "-q", "-u", "origin", "feature"]);
    let published = git(&remote.path, &["rev-parse", "feature"]);
    assert_success(&land(&repo.path, false, || {}));
    git(&repo.path, &["reset", "-q", "--hard", base.trim()]);

    let mut publish = kt(&repo.path, &["publish"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    publish.stdin.take().unwrap().write_all(b"n\n").unwrap();
    let output = publish.wait_with_output().unwrap();

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("feat: human work"), "{stdout}");
    assert_eq!(git(&remote.path, &["rev-parse", "feature"]), published);
}

/// A repository whose default branch is pushed to a bare `origin`. Returns
/// the repository, the remote, and that branch's name.
fn repo_with_origin() -> (TempDir, TempDir, String) {
    let repo = init_repo();
    let remote = TempDir::new("kite-origin");
    git(&remote.path, &["init", "-q", "--bare"]);
    git(
        &repo.path,
        &["remote", "add", "origin", remote.path.to_str().unwrap()],
    );
    let branch = git(&repo.path, &["branch", "--show-current"])
        .trim()
        .to_string();
    git(&repo.path, &["push", "-q", "origin", &branch]);
    (repo, remote, branch)
}

/// Starting a branch opens every piece of work, so it must not pay for rare
/// cases on each run. In an ordinary clone the one fetch already says whether
/// origin has the branch, and the recorded default is still there to start
/// from, so nothing else needs asking.
#[cfg(unix)]
#[test]
fn go_starts_a_new_branch_with_one_trip_to_origin() {
    use std::os::unix::fs::PermissionsExt;
    let (repo, _remote, _branch) = repo_with_origin();
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|path| path.join("git"))
        .find(|path| path.is_file())
        .unwrap();
    let wrappers = TempDir::new("kite-network-log");
    let log = wrappers.path.join("network");
    let wrapper = wrappers.path.join("git");
    // Records each Git command that talks to a remote. Kite's own `-c`
    // settings come before the subcommand, so every word is looked at.
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
for word in "$@"; do
  case "$word" in fetch|ls-remote|set-head) echo "$word" >> "$KITE_TEST_LOG"; break ;; esac
done
exec "$KITE_TEST_REAL_GIT" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![wrappers.path.clone()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));

    let output = kt(&repo.path, &["go", "new-work"])
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("KITE_TEST_REAL_GIT", real_git)
        .env("KITE_TEST_LOG", &log)
        .output()
        .unwrap();

    assert_success(&output);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "fetch\n");
    assert_eq!(
        git(&repo.path, &["branch", "--show-current"]).trim(),
        "new-work"
    );
}

/// Saves that cancel out land on the commit beneath them, which origin held
/// all along. Finding origin there proves no publish, and undoing the land
/// must not push its saves.
#[test]
fn undoing_a_land_of_cancelled_saves_leaves_origin_alone() {
    let (repo, remote, branch) = repo_with_origin();
    let published = git(&remote.path, &["rev-parse", &branch]);
    write_file(&repo.path, "tracked.txt", "temporary work\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    write_file(&repo.path, "tracked.txt", "base\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saves = git(&repo.path, &["rev-parse", "HEAD"]);
    // Cancelled saves need no AI; a closed port keeps it that way.
    let landed = kt(&repo.path, &["land", "--yes"])
        .env("KITE_OPENAI_URL", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert_success(&landed);
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), published);

    let undo = kt(&repo.path, &["undo"]).output().unwrap();

    assert_success(&undo);
    let stdout = String::from_utf8_lossy(&undo.stdout);
    assert!(
        stdout.lines().count() == 1 && stdout.contains("Restored pre-land saves"),
        "{stdout}"
    );
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saves);
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), published);
}

/// A bare branch name leaves Git to pick the refs: `push.default=upstream`
/// sends it to the branch's upstream, and a tag of the same name makes it
/// ambiguous. Publishing must write the branch it checked and reports.
#[test]
fn publish_pushes_the_branch_it_names_and_no_other_ref() {
    let (repo, remote, base) = repo_with_origin();
    let base_tip = git(&remote.path, &["rev-parse", &base]);
    git(&repo.path, &["fetch", "-q", "origin"]);
    git(&repo.path, &["config", "push.default", "upstream"]);
    git(
        &repo.path,
        &[
            "switch",
            "-q",
            "-c",
            "feature",
            "--track",
            &format!("origin/{base}"),
        ],
    );
    git(&repo.path, &["tag", "feature"]);
    save(&repo.path);
    assert_success(&land(&repo.path, false, || {}));

    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());

    assert_eq!(
        git(&remote.path, &["rev-parse", "refs/heads/feature"]),
        git(&repo.path, &["rev-parse", "HEAD"])
    );
    assert_eq!(git(&remote.path, &["rev-parse", &base]), base_tip);
}

/// A branch deleted on origin leaves a stale tracking ref behind, and only a
/// pruning fetch removes it. The rejection has to name a fetch that works.
#[test]
fn publish_advice_recovers_from_a_deleted_remote_branch() {
    let (repo, remote, _) = repo_with_origin();
    git(&repo.path, &["switch", "-q", "-c", "feature"]);
    save(&repo.path);
    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    git(&remote.path, &["update-ref", "-d", "refs/heads/feature"]);
    assert_success(&land(&repo.path, false, || {}));

    let rejected = kt(&repo.path, &["publish"]).output().unwrap();
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(stderr.contains("`git fetch --prune origin`"), "{stderr}");

    git(&repo.path, &["fetch", "-q", "--prune", "origin"]);
    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    assert_eq!(
        git(&remote.path, &["rev-parse", "feature"]),
        git(&repo.path, &["rev-parse", "HEAD"])
    );
}

/// Stashing untracked work empties a new directory, and the command may have
/// been run from inside it. The land must still finish, and the shell that
/// ran it must be left in a directory that exists and holds the work again.
#[cfg(unix)]
#[test]
fn a_dirty_land_keeps_the_new_directory_it_was_run_from() {
    let repo = init_repo();
    save(&repo.path);
    write_file(&repo.path, "newfeature/notes.txt", "work in progress\n");

    let model = FakeModel::start(200);
    let mut shell = Command::new("/bin/sh");
    shell
        .args([
            "-c",
            "\"$0\" land --yes --allow-dirty && cat notes.txt",
            env!("CARGO_BIN_EXE_kt"),
        ])
        .current_dir(repo.path.join("newfeature"));
    let output = model.configure(shell).output().unwrap();
    model.finish();

    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stdout).ends_with("work in progress\n"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]).trim(),
        "feat: landed"
    );
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());
}

/// Git merges a stash into the files before it reports a conflict. The work
/// is then back, in conflict markers, so no later command may send the user
/// to `kt undo` for a restore that can only fail again.
#[cfg(unix)]
#[test]
fn work_restored_with_conflicts_does_not_block_the_next_command() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nprintf 'formatted\\n' > tracked.txt\ngit add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_file(&repo.path, "tracked.txt", "pending work\n");

    let output = land(&repo.path, true, || {});

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("with conflicts"), "{stdout}");
    assert!(stdout.contains("Git staged every other change"), "{stdout}");
    assert_eq!(
        git(&repo.path, &["show", "HEAD:tracked.txt"]),
        "formatted\n"
    );
    assert_eq!(
        git(&repo.path, &["status", "--porcelain"]),
        "UU tracked.txt\n"
    );
    assert!(
        std::fs::read_to_string(repo.path.join("tracked.txt"))
            .unwrap()
            .contains("pending work\n")
    );
    assert_eq!(
        git(&repo.path, &["show", "stash@{0}:tracked.txt"]),
        "pending work\n"
    );
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());

    let next = kt(&repo.path, &[]).output().unwrap();
    assert!(!next.status.success());
    let stderr = String::from_utf8_lossy(&next.stderr);
    assert!(stderr.contains("unresolved conflicts"), "{stderr}");
    assert!(!stderr.contains("kt undo"), "{stderr}");
}

/// A hook that reformats a file without staging it leaves an edit in the way
/// of pending work on the same file. Git refuses that half of the stash and
/// restores the untracked half all the same. Kite deletes nothing: the file
/// Git put back stays, the rest stays stashed, and once the hook's edit is
/// set aside `kt undo` finishes the restore around the file already there.
#[cfg(unix)]
#[test]
fn a_hook_edit_in_the_way_keeps_what_git_restored_and_undo_finishes() {
    let repo = init_repo();
    save(&repo.path);
    install_pre_commit_hook(&repo.path, "#!/bin/sh\necho formatted >> tracked.txt\n");
    write_file(&repo.path, "tracked.txt", "pending work\n");
    write_file(&repo.path, "notes.txt", "untracked work\n");
    let status = git(&repo.path, &["status", "--porcelain"]);

    let output = land(&repo.path, true, || {});

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("overwritten by merge"), "{stderr}");
    assert!(stderr.contains("tracked.txt"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("notes.txt")).unwrap(),
        "untracked work\n"
    );
    assert!(repo.path.join(".git/kite-pending-work.json").exists());

    git(&repo.path, &["checkout", "tracked.txt"]);
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), status);
    assert_eq!(
        std::fs::read_to_string(repo.path.join("tracked.txt")).unwrap(),
        "pending work\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path.join("notes.txt")).unwrap(),
        "untracked work\n"
    );
}

/// A hook that rewrites a line close to a staged edit makes
/// `git stash apply --index` refuse the staged part, every time. The work
/// still merges into the file, so it comes back unstaged and Kite says the
/// staging did not.
#[cfg(unix)]
#[test]
fn staged_work_near_a_hook_edit_is_restored_unstaged() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    let lines = |eighth: &str, tenth: &str| format!("1\n2\n3\n4\n5\n6\n7\n{eighth}\n9\n{tenth}\n");
    write_file(&repo.path, "tracked.txt", &lines("8", "10"));
    git(&repo.path, &["add", "tracked.txt"]);
    git(&repo.path, &["commit", "-qm", "[kite] save 12:00:00"]);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\nsed 's/^8$/eight/' tracked.txt > tracked.tmp && mv tracked.tmp tracked.txt && git add tracked.txt\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_file(&repo.path, "tracked.txt", &lines("8", "ten"));
    git(&repo.path, &["add", "tracked.txt"]);

    let output = land(&repo.path, true, || {});

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("not what you had staged"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("tracked.txt")).unwrap(),
        lines("eight", "ten")
    );
    assert_eq!(
        git(&repo.path, &["status", "--porcelain"]),
        " M tracked.txt\n"
    );
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());
}

/// A hook that writes an untracked file leaves one in the way of the stash,
/// which holds the user's own copy. Git would restore the tracked changes and
/// then stop, and no second attempt could finish. Refused before anything is
/// applied, moving the file aside lets `kt undo` restore all of it.
#[cfg(unix)]
#[test]
fn an_untracked_file_in_the_way_is_named_before_anything_is_restored() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    save(&repo.path);
    let hook = repo.path.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\necho from-hook > pending.txt\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let status = make_dirty_work(&repo.path);

    let output = land(&repo.path, true, || {});

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("\"pending.txt\""), "{stderr}");
    assert_eq!(
        git(&repo.path, &["status", "--porcelain"]),
        "?? pending.txt\n"
    );

    // The land finished, so the next command must not call it interrupted.
    let blocked = kt(&repo.path, &[]).output().unwrap();
    assert!(!blocked.status.success());
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(stderr.contains("is still stashed"), "{stderr}");
    assert!(stderr.contains("kt undo"), "{stderr}");

    std::fs::remove_file(repo.path.join("pending.txt")).unwrap();
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_dirty_work_intact(&repo.path, &status);
}

/// A relative `core.hooksPath` resolves inside the private checkout, where a
/// hooks directory the saves do not hold (husky's ignores itself) does not
/// exist. Git would commit there without running a single hook.
#[cfg(unix)]
#[test]
fn a_windowed_land_refuses_hooks_its_private_checkout_would_skip() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    let saves = timed_saves(&repo.path, &[0, 1]);
    write_file(&repo.path, ".husky/_/.gitignore", "*\n");
    write_file(
        &repo.path,
        ".husky/_/pre-commit",
        "#!/bin/sh\necho 'lint failed' >&2\nexit 1\n",
    );
    std::fs::set_permissions(
        repo.path.join(".husky/_/pre-commit"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    git(&repo.path, &["config", "core.hooksPath", ".husky/_"]);

    let model = FakeModel::start(200);
    let refused = model.land(&repo.path, &["land", "--yes", "-g", "fine"]);
    assert!(
        !refused.status.success(),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("`.husky/_/pre-commit`"), "{stderr}");
    assert!(stderr.contains("--no-verify"), "{stderr}");
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]).trim(), saves[1]);

    let skipped = model.land(&repo.path, &["land", "--yes", "-g", "fine", "--no-verify"]);
    // Only the land that skips hooks got as far as asking the model.
    assert_eq!(model.finish(), 1);
    assert_success(&skipped);
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]).trim(),
        "feat: window 1"
    );
}

/// A hook that rejects every commit, as each machine generates it: the
/// callers keep it out of the saves.
#[cfg(unix)]
fn write_rejecting_hook(hook: &Path) {
    std::fs::write(hook, "#!/bin/sh\necho 'lint failed' >&2\nexit 1\n").unwrap();
    make_executable(hook);
}

#[cfg(unix)]
fn make_executable(file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Two more saves, then a land with `core.hooksPath` set. It is refused over
/// the `pre-commit` hook there before the model is asked for anything, with
/// the saves left as they were. Returns what Kite said.
#[cfg(unix)]
fn assert_windowed_land_refused_over_hook_in(repo: &Path, hooks_path: &str) -> String {
    let saves = timed_saves(repo, &[0, 1]);
    git(repo, &["config", "core.hooksPath", hooks_path]);
    let model = FakeModel::start(200);
    let refused = model.land(repo, &["land", "--yes", "-g", "fine"]);
    assert_eq!(model.finish(), 0);

    assert!(
        !refused.status.success(),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains(&format!("`{hooks_path}/pre-commit`")),
        "{stderr}"
    );
    assert!(stderr.contains("--no-verify"), "{stderr}");
    assert_eq!(git(repo, &["rev-parse", "HEAD"]).trim(), saves[1]);
    stderr.into_owned()
}

/// A hook that a later save adds is not among the files of the windows
/// before it. Their commits are made from those files alone, and would be
/// made without the hook that every commit in this checkout runs.
#[cfg(unix)]
#[test]
fn a_windowed_land_refuses_a_hook_an_earlier_window_does_not_hold() {
    let repo = init_repo();
    // A window of its own: an hour before the saves that add the hook.
    timed_saves(&repo.path, &[-60]);
    std::fs::create_dir(repo.path.join(".githooks")).unwrap();
    write_rejecting_hook(&repo.path.join(".githooks/pre-commit"));

    let refusal = assert_windowed_land_refused_over_hook_in(&repo.path, ".githooks");
    assert!(refusal.contains("the files of save 1."), "{refusal}");
}

/// The saves can hold the hooks directory and still not the hook: one each
/// machine generates beside a tracked note. The private checkout gets the
/// directory without it, and Git would commit there without running it.
#[cfg(unix)]
#[test]
fn a_windowed_land_refuses_a_hook_its_tracked_directory_does_not_hold() {
    let repo = init_repo();
    write_file(&repo.path, ".githooks/README.md", "Run `make hooks`.\n");
    git(&repo.path, &["add", "--all"]);
    git(&repo.path, &["commit", "-qm", "chore: describe the hooks"]);
    write_file(&repo.path, ".git/info/exclude", ".githooks/pre-commit\n");
    write_rejecting_hook(&repo.path.join(".githooks/pre-commit"));

    assert_windowed_land_refused_over_hook_in(&repo.path, ".githooks");
}

/// The same generated hook, with the hooks path a tracked symlink to the
/// tracked directory it is generated into.
#[cfg(unix)]
#[test]
fn a_windowed_land_refuses_a_generated_hook_behind_a_tracked_symlink() {
    let repo = init_repo();
    write_file(&repo.path, "tools/hooks/README.md", "Run `make hooks`.\n");
    std::os::unix::fs::symlink("tools/hooks", repo.path.join(".githooks")).unwrap();
    git(&repo.path, &["add", "--all"]);
    git(&repo.path, &["commit", "-qm", "chore: describe the hooks"]);
    write_file(&repo.path, ".git/info/exclude", "tools/hooks/pre-commit\n");
    write_rejecting_hook(&repo.path.join("tools/hooks/pre-commit"));

    assert_windowed_land_refused_over_hook_in(&repo.path, ".githooks");
}

/// A relative hooks path can lead out of the repository, to hooks shared by
/// the checkouts beside it. From the private checkout it leads nowhere.
#[cfg(unix)]
#[test]
fn a_windowed_land_refuses_hooks_kept_beside_the_repository() {
    let repo = init_repo();
    let shared = TempDir::new("kite-shared-hooks");
    write_rejecting_hook(&shared.path.join("pre-commit"));
    let hooks_path = format!("../{}", shared.path.file_name().unwrap().to_str().unwrap());

    assert_windowed_land_refused_over_hook_in(&repo.path, &hooks_path);
}

/// Git runs a hook only if it is executable. One that is not, here a hook
/// the user switched off, is not a hook the private checkout would skip.
#[cfg(unix)]
#[test]
fn a_windowed_land_is_not_refused_over_a_hook_git_would_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    write_file(&repo.path, ".git/info/exclude", ".githooks/\n");
    std::fs::create_dir(repo.path.join(".githooks")).unwrap();
    let hook = repo.path.join(".githooks/pre-commit");
    write_rejecting_hook(&hook);
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
    timed_saves(&repo.path, &[0, 1]);
    git(&repo.path, &["config", "core.hooksPath", ".githooks"]);

    let model = FakeModel::start(200);
    let landed = model.land(&repo.path, &["land", "--yes", "-g", "fine"]);
    model.finish();

    assert_success(&landed);
}

/// Lands two saves window by window in a repository whose saved
/// `tools/hooks/pre-commit` logs each run, reached through the tracked
/// symlink `.githooks`, and expects the hook to have run.
#[cfg(unix)]
fn assert_windowed_land_runs_saved_hook_in(hooks_path: &str) {
    let repo = init_repo();
    write_file(&repo.path, "tools/hooks/pre-commit", LOGGING_HOOK);
    make_executable(&repo.path.join("tools/hooks/pre-commit"));
    std::os::unix::fs::symlink("tools/hooks", repo.path.join(".githooks")).unwrap();
    git(&repo.path, &["add", "--all"]);
    git(&repo.path, &["commit", "-qm", "chore: add hooks"]);
    timed_saves(&repo.path, &[0, 1]);
    git(&repo.path, &["config", "core.hooksPath", hooks_path]);

    let (landed, hook_ran) = windowed_land_logging_hooks(&repo.path);
    assert_success(&landed);
    assert!(hook_ran, "the hook never ran");
}

/// A hook that leaves a line in `$HOOK_LOG` each time it runs.
const LOGGING_HOOK: &str = "#!/bin/sh\necho ran >> \"$HOOK_LOG\"\n";

/// Lands window by window with `HOOK_LOG` set. Returns the land and whether
/// a hook ran.
#[cfg(unix)]
fn windowed_land_logging_hooks(repo: &Path) -> (Output, bool) {
    let log = TempDir::new("kite-hook-log");
    let model = FakeModel::start(200);
    let landed = model
        .configure(kt(repo, &["land", "--yes", "-g", "fine"]))
        .env("HOOK_LOG", log.path.join("log"))
        .output()
        .unwrap();
    model.finish();
    (landed, log.path.join("log").exists())
}

/// Git finds a hook saved without its executable bit and does not run it. An
/// earlier window can hold the hook that way, made executable only by a later
/// save. Its name is among that window's files, so this shows only in the
/// private checkout, where the land is refused with the saves restored.
#[cfg(unix)]
#[test]
fn a_windowed_land_refuses_a_hook_an_earlier_window_holds_without_its_executable_bit() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    write_file(&repo.path, ".githooks/pre-commit", LOGGING_HOOK);
    // A window of its own: an hour before the save that makes it executable.
    timed_saves(&repo.path, &[-60]);
    std::fs::set_permissions(
        repo.path.join(".githooks/pre-commit"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let saves = timed_saves(&repo.path, &[0, 1]);
    git(&repo.path, &["config", "core.hooksPath", ".githooks"]);

    let (refused, hook_ran) = windowed_land_logging_hooks(&repo.path);
    assert!(
        !refused.status.success(),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("`.githooks/pre-commit`"), "{stderr}");
    assert!(stderr.contains("not executable"), "{stderr}");
    assert!(stderr.contains("--no-verify"), "{stderr}");
    assert!(!hook_ran, "a later window was committed");
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]).trim(), saves[1]);
}

/// Saves that cancel out land no commit, so no hook is wanted for them. The
/// window after them can add the hook its own commits run.
#[cfg(unix)]
#[test]
fn a_windowed_land_wants_no_hook_for_a_window_that_lands_nothing() {
    let repo = init_repo();
    write_file(&repo.path, "scratch.txt", "an idea\n");
    save_at(&repo.path, -120, "try an idea");
    std::fs::remove_file(repo.path.join("scratch.txt")).unwrap();
    save_at(&repo.path, -119, "drop it");
    write_file(&repo.path, ".githooks/pre-commit", LOGGING_HOOK);
    make_executable(&repo.path.join(".githooks/pre-commit"));
    timed_saves(&repo.path, &[0, 1]);
    git(&repo.path, &["config", "core.hooksPath", ".githooks"]);

    let (landed, hook_ran) = windowed_land_logging_hooks(&repo.path);
    assert_success(&landed);
    assert!(hook_ran, "the hook never ran");
}

/// A hooks path can be a tracked symlink to the directory that holds the
/// hooks. The private checkout gets both, so the hooks run there and the land
/// must not be refused as if they were missing.
#[cfg(unix)]
#[test]
fn a_windowed_land_runs_hooks_reached_through_a_tracked_symlink() {
    assert_windowed_land_runs_saved_hook_in(".githooks");
}

/// `..` in a hooks path does not have to lead out of the repository. Where
/// it leads to saved files, the hooks are in the private checkout too.
#[cfg(unix)]
#[test]
fn a_windowed_land_runs_hooks_whose_path_steps_back_inside_the_repository() {
    assert_windowed_land_runs_saved_hook_in("./tools/../tools/hooks");
}

/// A relative `core.hooksPath` that names no directory in this repository,
/// as when it is a global convention the repository does not follow, means
/// there are no hooks at all. Nothing would be skipped, so nothing is refused.
#[test]
fn a_windowed_land_is_not_refused_over_hooks_that_do_not_exist() {
    let repo = init_repo();
    timed_saves(&repo.path, &[0, 1]);
    git(&repo.path, &["config", "core.hooksPath", ".githooks"]);

    let model = FakeModel::start(200);
    let landed = model.land(&repo.path, &["land", "--yes", "-g", "fine"]);
    model.finish();

    assert_success(&landed);
}

#[cfg(unix)]
fn install_pre_commit_hook(repo: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = repo.join(".git/hooks/pre-commit");
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `git stash push` puts back the tracked copy of a file the user stopped
/// tracking but kept, and the directory the user replaced with a file. Git
/// will not write the user's own copies over those, so they are named before
/// anything is restored. Moved away, the work comes back exactly, although
/// Git then reports the kept file as "already exists".
#[test]
fn work_that_stops_tracking_files_is_restored_once_the_tracked_copies_move() {
    let repo = init_repo();
    write_file(&repo.path, "config.txt", "committed\n");
    write_file(&repo.path, "dir/inner.txt", "committed\n");
    git(&repo.path, &["add", "-A"]);
    git(&repo.path, &["commit", "-qm", "chore: add config"]);
    save(&repo.path);
    git(&repo.path, &["rm", "-q", "--cached", "config.txt"]);
    write_file(&repo.path, "config.txt", "kept and edited\n");
    std::fs::remove_dir_all(repo.path.join("dir")).unwrap();
    write_file(&repo.path, "dir", "now a file\n");
    let status = git(&repo.path, &["status", "--porcelain"]);

    let output = land(&repo.path, true, || {});

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\"config.txt\" and 1 other path"),
        "{stderr}"
    );
    assert!(repo.path.join(".git/kite-pending-work.json").exists());

    std::fs::remove_file(repo.path.join("config.txt")).unwrap();
    std::fs::remove_dir_all(repo.path.join("dir")).unwrap();
    let undone = kt(&repo.path, &["undo"]).output().unwrap();
    assert_success(&undone);
    let stdout = String::from_utf8_lossy(&undone.stdout);
    assert!(
        stdout.contains("Restored your uncommitted work and staging"),
        "{stdout}"
    );
    // Git stopped at the kept file, already back with its tracked half, and
    // Kite says so rather than pass over Git's refusal in silence.
    assert!(
        stdout.contains("left `config.txt` as it found it"),
        "{stdout}"
    );
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), status);
    assert_eq!(
        std::fs::read_to_string(repo.path.join("config.txt")).unwrap(),
        "kept and edited\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path.join("dir")).unwrap(),
        "now a file\n"
    );
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());
}

/// Git never stashes, creates or removes a submodule's checkout, so a staged
/// bump leaves it moved, and a submodule being added leaves its directory.
/// Neither may stop the rest of the work coming back.
#[test]
fn a_staged_submodule_bump_does_not_block_the_restore() {
    let library = init_repo();
    git(
        &library.path,
        &["commit", "-q", "--allow-empty", "-m", "feat: second"],
    );
    let tip = git(&library.path, &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    let repo = init_repo();
    git(
        &repo.path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            library.path.to_str().unwrap(),
            "lib",
        ],
    );
    git(&repo.path.join("lib"), &["checkout", "-q", "HEAD~1"]);
    git(&repo.path, &["add", "lib"]);
    git(&repo.path, &["commit", "-qm", "chore: add lib"]);
    save(&repo.path);
    git(&repo.path.join("lib"), &["checkout", "-q", &tip]);
    git(&repo.path, &["add", "lib"]);
    git(
        &repo.path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            library.path.to_str().unwrap(),
            "added",
        ],
    );
    write_file(&repo.path, "pending.txt", "untracked work\n");
    let status = git(&repo.path, &["status", "--porcelain"]);

    let output = land(&repo.path, true, || {});

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("remain in stash"), "{stderr}");
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), status);
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());
}

/// A hook can leave a file where the stash creates one: where an untracked
/// directory of the user's goes, or at a new file the user had staged. The
/// first is named before anything is restored. The second Git refuses
/// itself, after putting the untracked files back; those stay, and each
/// `kt undo` can be repeated until the restore is whole.
#[cfg(unix)]
#[test]
fn a_file_where_the_stash_creates_one_is_named_and_undo_finishes() {
    let repo = init_repo();
    save(&repo.path);
    install_pre_commit_hook(
        &repo.path,
        "#!/bin/sh\necho from-hook > new.txt\necho from-hook > notes\n",
    );
    write_file(&repo.path, "new.txt", "staged new file\n");
    git(&repo.path, &["add", "new.txt"]);
    write_file(&repo.path, "notes/today.txt", "untracked work\n");
    write_file(&repo.path, "other.txt", "unstaged work\n");
    let status = git(&repo.path, &["status", "--porcelain"]);

    let output = land(&repo.path, true, || {});

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("\"notes\""), "{stderr}");
    assert!(stderr.contains("apply the stash yourself"), "{stderr}");
    assert_eq!(
        git(&repo.path, &["status", "--porcelain"]),
        "?? new.txt\n?? notes\n"
    );

    std::fs::remove_file(repo.path.join("notes")).unwrap();
    let refused = kt(&repo.path, &["undo"]).output().unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("new.txt"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("notes/today.txt")).unwrap(),
        "untracked work\n"
    );
    assert!(repo.path.join(".git/kite-pending-work.json").exists());

    std::fs::remove_file(repo.path.join("new.txt")).unwrap();
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), status);
    assert_eq!(git(&repo.path, &["show", ":new.txt"]), "staged new file\n");
}

/// `git stash apply --index` cannot merge around anything staged, even on a
/// path the stash never touches: it unstages it, restores the untracked
/// files alone and stops. What was staged before `kt undo` is named instead.
#[cfg(unix)]
#[test]
fn a_change_staged_before_undo_is_named_instead_of_half_restoring() {
    let repo = init_repo();
    save(&repo.path);
    install_pre_commit_hook(&repo.path, "#!/bin/sh\necho from-hook > pending.txt\n");
    let status = make_dirty_work(&repo.path);
    assert!(!land(&repo.path, true, || {}).status.success());
    std::fs::remove_file(repo.path.join("pending.txt")).unwrap();
    write_file(&repo.path, "tracked.txt", "staged meanwhile\n");
    git(&repo.path, &["add", "tracked.txt"]);

    let undo = kt(&repo.path, &["undo"]).output().unwrap();

    assert!(!undo.status.success());
    let stderr = String::from_utf8_lossy(&undo.stderr);
    assert!(stderr.contains("\"tracked.txt\""), "{stderr}");
    // Committing it would move `HEAD` off the commit the restore belongs to.
    assert!(stderr.contains("Unstage it"), "{stderr}");
    assert!(!stderr.contains("Commit"), "{stderr}");
    assert_eq!(
        git(&repo.path, &["status", "--porcelain"]),
        "M  tracked.txt\n"
    );
    // The command the refusal names, then the edit it left is dropped so
    // that only the restored work remains to compare.
    assert!(stderr.contains("`git reset`"), "{stderr}");
    git(&repo.path, &["reset", "-q"]);
    git(&repo.path, &["checkout", "-q", "tracked.txt"]);
    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());
    assert_dirty_work_intact(&repo.path, &status);
}

/// `kt land --push` takes published saves that cancel out off origin. Undoing
/// that land brings them back here only; origin is the user's to update, with
/// a publish that needs no force.
#[test]
fn undoing_a_pushed_cancelled_land_leaves_origin_for_publish() {
    let (repo, remote, branch) = repo_with_origin();
    let base = git(&remote.path, &["rev-parse", &branch]);
    write_file(&repo.path, "tracked.txt", "temporary work\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    write_file(&repo.path, "tracked.txt", "base\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saves = git(&repo.path, &["rev-parse", "HEAD"]);
    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    let landed = kt(&repo.path, &["land", "--yes", "--push"])
        .env("KITE_OPENAI_URL", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert_success(&landed);
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), base);

    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());

    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saves);
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), base);
    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), saves);
}

/// A land whose saves cancelled out ends on a commit that existed before it,
/// so origin sitting there says nothing about what this land published. Here
/// someone else rewound origin off a published save. Undoing a land that
/// never left this checkout must not push its saves; publishing them again
/// is the user's call, and a plain fast-forward.
#[test]
fn undoing_a_cancelled_land_never_pushes_its_saves() {
    let (repo, remote, branch) = repo_with_origin();
    let base = git(&remote.path, &["rev-parse", &branch]);
    write_file(&repo.path, "tracked.txt", "temporary work\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    git(&repo.path, &["push", "-q", "origin", &branch]);
    git(
        &remote.path,
        &["update-ref", &format!("refs/heads/{branch}"), base.trim()],
    );
    git(&repo.path, &["fetch", "-q", "origin"]);
    write_file(&repo.path, "tracked.txt", "base\n");
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    let saves = git(&repo.path, &["rev-parse", "HEAD"]);
    let landed = kt(&repo.path, &["land", "--yes"])
        .env("KITE_OPENAI_URL", "http://127.0.0.1:9")
        .output()
        .unwrap();
    assert_success(&landed);

    assert_success(&kt(&repo.path, &["undo"]).output().unwrap());

    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saves);
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), base);

    assert_success(&kt(&repo.path, &["publish"]).output().unwrap());
    assert_eq!(git(&remote.path, &["rev-parse", &branch]), saves);
}

/// Git reports a failure and changes nothing when the untracked files it is
/// asked to restore are already there. For a stash that holds nothing else
/// that is the whole restore: a hook put them back, or an earlier restore was
/// cut short after Git wrote them. Called a refusal, it left every command
/// asking for a `kt undo` that could never finish.
#[cfg(unix)]
#[test]
fn untracked_work_already_in_place_counts_as_restored() {
    let repo = init_repo();
    save(&repo.path);
    install_pre_commit_hook(
        &repo.path,
        "#!/bin/sh\nprintf 'untracked work\\n' > pending.txt\n",
    );
    write_file(&repo.path, "pending.txt", "untracked work\n");

    let output = land(&repo.path, true, || {});

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("already in place"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("pending.txt")).unwrap(),
        "untracked work\n"
    );
    // Nothing is left for `kt undo`, so the next command is not sent to it.
    assert_success(&kt(&repo.path, &[]).output().unwrap());
}

/// A sparse checkout marks the files it leaves out as not checked out, and
/// staging a saved entry replaces that mark, so the file would look deleted.
/// The land is refused before it asks for a plan.
#[test]
fn landing_refuses_a_saved_file_this_sparse_checkout_leaves_out() {
    let repo = init_repo();
    write_file(&repo.path, "kept/in.txt", "base\n");
    write_file(&repo.path, "left-out/out.txt", "base\n");
    git(&repo.path, &["add", "-A"]);
    git(&repo.path, &["commit", "-qm", "chore: add directories"]);
    write_file(&repo.path, "kept/in.txt", "saved\n");
    write_file(&repo.path, "left-out/out.txt", "saved\n");
    git(&repo.path, &["commit", "-qam", "[kite] save 12:00:00"]);
    let saved = git(&repo.path, &["rev-parse", "HEAD"]);
    git(&repo.path, &["sparse-checkout", "set", "--cone", "kept"]);

    // Never answers: a refusal that waited for a plan would time out instead.
    let unavailable_ai = TcpListener::bind("127.0.0.1:0").unwrap();
    let output = kt(&repo.path, &["land", "--yes"])
        .env(
            "KITE_OPENAI_URL",
            format!("http://{}", unavailable_ai.local_addr().unwrap()),
        )
        .env("KITE_OPENAI_API_KEY", "local-test-key")
        .env("KITE_OPENAI_TIMEOUT_SECS", "1")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("\"left-out/out.txt\""), "{stderr}");
    assert!(stderr.contains("--granularity fine"), "{stderr}");
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), "");
}

/// A saved file outside a sparse checkout's directories that is on disk all
/// the same, with a further edit, beside other uncommitted work. Returns the
/// save and the status.
fn save_and_edit_outside_a_sparse_checkout(repo: &Path) -> (String, String) {
    write_file(repo, "kept/in.txt", "base\n");
    write_file(repo, "left-out/out.txt", "base\n");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "chore: add directories"]);
    git(repo, &["sparse-checkout", "set", "--cone", "kept"]);
    write_file(repo, "left-out/out.txt", "saved\n");
    git(repo, &["add", "--sparse", "left-out/out.txt"]);
    git(repo, &["commit", "-qm", "[kite] save 12:00:00"]);
    let saved = git(repo, &["rev-parse", "HEAD"]);

    write_file(repo, "left-out/out.txt", "saved\nedited since\n");
    write_file(repo, "kept/in.txt", "edited\n");
    write_file(repo, "left-out/loose.txt", "untracked\n");
    (saved, git(repo, &["status", "--porcelain"]))
}

fn assert_work_outside_a_sparse_checkout_intact(repo: &Path, status: &str) {
    assert_eq!(git(repo, &["status", "--porcelain"]), status);
    for (path, content) in [
        ("left-out/out.txt", "saved\nedited since\n"),
        ("kept/in.txt", "edited\n"),
        ("left-out/loose.txt", "untracked\n"),
    ] {
        assert_eq!(
            std::fs::read_to_string(repo.join(path)).unwrap(),
            content,
            "{path}"
        );
    }
}

/// Stashing uncommitted work takes a file outside a sparse checkout's
/// directories out of the working tree, so a saved one that was on disk when
/// the plan was checked is left out by the time it is staged. Staged all the
/// same, it would look deleted and the edit to it would stay in the stash.
#[test]
fn landing_refuses_a_saved_file_the_stash_takes_out_of_a_sparse_checkout() {
    let repo = init_repo();
    let (saved, status) = save_and_edit_outside_a_sparse_checkout(&repo.path);

    let model = FakeModel::start(200);
    let refused = model.land(&repo.path, &["land", "--yes", "--allow-dirty"]);

    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("\"left-out/out.txt\""), "{stderr}");
    assert_eq!(git(&repo.path, &["rev-parse", "HEAD"]), saved);
    assert_work_outside_a_sparse_checkout_intact(&repo.path, &status);

    // The way out the refusal names.
    git(&repo.path, &["sparse-checkout", "add", "left-out"]);
    let landed = model.land(&repo.path, &["land", "--yes", "--allow-dirty"]);
    model.finish();
    assert_success(&landed);
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]),
        "feat: landed\n"
    );
    assert_work_outside_a_sparse_checkout_intact(&repo.path, &status);
}

/// The other way out the refusal names: a fine land commits in a private
/// checkout and stages nothing here.
#[test]
fn a_fine_land_carries_work_outside_a_sparse_checkout() {
    let repo = init_repo();
    let (_, status) = save_and_edit_outside_a_sparse_checkout(&repo.path);

    let model = FakeModel::start(200);
    let landed = model.land(
        &repo.path,
        &["land", "--yes", "--allow-dirty", "-g", "fine"],
    );
    model.finish();

    assert_success(&landed);
    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]),
        "feat: window 1\n"
    );
    assert_work_outside_a_sparse_checkout_intact(&repo.path, &status);
}

/// Git restores a file outside a sparse checkout's directories to the index
/// alone and reports nothing, so an edit made after staging stays in the
/// stash. Kite may say the work is restored only when it is on disk.
#[test]
fn a_restore_that_leaves_work_out_of_a_sparse_checkout_says_so() {
    let repo = init_repo();
    write_file(&repo.path, "kept/in.txt", "base\n");
    write_file(&repo.path, "left-out/out.txt", "base\n");
    git(&repo.path, &["add", "-A"]);
    git(&repo.path, &["commit", "-qm", "chore: add directories"]);
    git(&repo.path, &["sparse-checkout", "set", "--cone", "kept"]);
    write_file(&repo.path, "kept/in.txt", "saved\n");
    git(&repo.path, &["commit", "-qam", "[kite] save 12:00:00"]);
    write_file(&repo.path, "left-out/out.txt", "staged\n");
    git(&repo.path, &["add", "--sparse", "left-out/out.txt"]);
    write_file(&repo.path, "left-out/out.txt", "staged\nnot staged\n");

    let model = FakeModel::start(200);
    let output = model.land(&repo.path, &["land", "--yes", "--allow-dirty"]);
    model.finish();

    assert_eq!(
        git(&repo.path, &["log", "-1", "--format=%s"]),
        "feat: landed\n"
    );
    assert_eq!(git(&repo.path, &["show", ":left-out/out.txt"]), "staged\n");
    let on_disk = std::fs::read_to_string(repo.path.join("left-out/out.txt")).ok();
    if on_disk.as_deref() == Some("staged\nnot staged\n") {
        // A Git that does bring the edit back leaves nothing to report.
        assert_success(&output);
        return;
    }
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("\"left-out/out.txt\""), "{stderr}");
    assert!(stderr.contains("not staged"), "{stderr}");
    let stash = git(&repo.path, &["stash", "list", "--format=%H"]);
    assert_eq!(
        git(
            &repo.path,
            &["show", &format!("{}:left-out/out.txt", stash.trim())]
        ),
        "staged\nnot staged\n"
    );
    // The stash is the user's to take from; nothing is left for `kt undo`.
    assert_success(&kt(&repo.path, &[]).output().unwrap());
}

/// Without `--index`, Git tracks every file it restores again. A secret the
/// user stopped tracking (`git rm --cached`, then ignored) must stay out of
/// the index, or the next save commits it.
#[cfg(unix)]
#[test]
fn a_file_untracked_by_hand_stays_out_of_the_next_save_when_staging_is_lost() {
    let repo = init_repo();
    let lines = |eighth: &str, tenth: &str| format!("1\n2\n3\n4\n5\n6\n7\n{eighth}\n9\n{tenth}\n");
    write_file(&repo.path, "tracked.txt", &lines("8", "10"));
    write_file(&repo.path, "config.txt", "committed\n");
    git(&repo.path, &["add", "-A"]);
    git(&repo.path, &["commit", "-qm", "[kite] save 12:00:00"]);
    install_pre_commit_hook(
        &repo.path,
        "#!/bin/sh\nsed 's/^8$/eight/' tracked.txt > tracked.tmp && mv tracked.tmp tracked.txt && git add tracked.txt\n",
    );
    write_file(&repo.path, "tracked.txt", &lines("8", "ten"));
    git(&repo.path, &["add", "tracked.txt"]);
    git(&repo.path, &["rm", "-q", "--cached", "config.txt"]);
    write_file(&repo.path, "config.txt", "SECRET=local\n");
    write_file(&repo.path, ".gitignore", "config.txt\n");

    let output = land(&repo.path, true, || {});

    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("not what you had staged"), "{stdout}");
    assert_eq!(git(&repo.path, &["ls-files", "config.txt"]), "");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("config.txt")).unwrap(),
        "SECRET=local\n"
    );
    std::fs::remove_file(repo.path.join(".git/hooks/pre-commit")).unwrap();
    assert_success(&kt(&repo.path, &[]).output().unwrap());
    assert_eq!(git(&repo.path, &["ls-tree", "HEAD", "config.txt"]), "");
}

/// `git hash-object` follows a symlink, and a name holding a newline cannot
/// go one per line. Neither may make a complete restore look partial.
#[cfg(unix)]
#[test]
fn untracked_symlinks_and_odd_names_count_as_restored() {
    let repo = init_repo();
    write_file(&repo.path, "config.txt", "committed\n");
    git(&repo.path, &["add", "config.txt"]);
    git(&repo.path, &["commit", "-qm", "chore: add config"]);
    save(&repo.path);
    git(&repo.path, &["rm", "-q", "--cached", "config.txt"]);
    write_file(&repo.path, "config.txt", "kept and edited\n");
    std::os::unix::fs::symlink("tracked.txt", repo.path.join("link")).unwrap();
    write_file(&repo.path, "odd\nname.txt", "untracked work\n");
    let status = git(&repo.path, &["status", "--porcelain"]);
    assert!(!land(&repo.path, true, || {}).status.success());
    let aside = TempDir::new("kite-aside");
    std::fs::rename(repo.path.join("config.txt"), aside.path.join("config.txt")).unwrap();

    let undo = kt(&repo.path, &["undo"]).output().unwrap();

    assert_success(&undo);
    let stdout = String::from_utf8_lossy(&undo.stdout);
    assert!(
        stdout.contains("Restored your uncommitted work and staging"),
        "{stdout}"
    );
    assert_eq!(git(&repo.path, &["status", "--porcelain"]), status);
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());
}

/// Git restores the stash's untracked files even after a conflicting merge,
/// and can fail at that alone. Conflicts must not pass for all of the work
/// being back, and a file the user had stopped tracking must stay out of the
/// index on this path too, or the next save would commit it.
#[cfg(unix)]
#[test]
fn a_conflicted_restore_that_misses_an_untracked_file_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    write_file(&repo.path, "config.txt", "committed\n");
    git(&repo.path, &["add", "config.txt"]);
    git(&repo.path, &["commit", "-qm", "chore: add config"]);
    save(&repo.path);
    // Rewrites the saved line, and leaves the directory the untracked file
    // belongs in present but unwritable.
    install_pre_commit_hook(
        &repo.path,
        "#!/bin/sh\nprintf 'formatted\\n' > tracked.txt\ngit add tracked.txt\nmkdir -p notes && chmod 555 notes\n",
    );
    write_file(&repo.path, "tracked.txt", "pending work\n");
    write_file(&repo.path, "notes/local.txt", "untracked work\n");
    git(&repo.path, &["rm", "-q", "--cached", "config.txt"]);
    write_file(&repo.path, "config.txt", "local only\n");
    write_file(&repo.path, ".gitignore", "config.txt\n");

    let output = land(&repo.path, true, || {});
    std::fs::set_permissions(
        repo.path.join("notes"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("only part"), "{stderr}");
    let status = git(&repo.path, &["status", "--porcelain"]);
    assert!(status.contains("UU tracked.txt"), "{status}");
    assert!(!repo.path.join("notes/local.txt").exists());
    assert_eq!(
        git(&repo.path, &["show", "stash@{0}^3:notes/local.txt"]),
        "untracked work\n"
    );
    assert!(!repo.path.join(".git/kite-pending-work.json").exists());
    assert_eq!(git(&repo.path, &["ls-files", "config.txt"]), "");
}

/// Git carries on past a file it cannot write and restores the rest, so a
/// changed worktree does not show that all of the work is back.
#[cfg(unix)]
#[test]
fn a_restore_that_could_not_write_a_tracked_file_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let repo = init_repo();
    write_file(&repo.path, "other.txt", "committed\n");
    write_file(&repo.path, "locked/held.txt", "committed\n");
    git(&repo.path, &["add", "-A"]);
    git(&repo.path, &["commit", "-qm", "chore: add files"]);
    save(&repo.path);
    install_pre_commit_hook(&repo.path, "#!/bin/sh\nchmod 555 locked\n");
    write_file(&repo.path, "other.txt", "pending work\n");
    write_file(&repo.path, "locked/held.txt", "pending work\n");

    let output = land(&repo.path, true, || {});
    std::fs::set_permissions(
        repo.path.join("locked"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("only part"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("locked/held.txt")).unwrap(),
        "committed\n"
    );
    assert_eq!(
        git(&repo.path, &["show", "stash@{0}:locked/held.txt"]),
        "pending work\n"
    );
}

/// Git exits zero from a restore that could not delete a file, and says so
/// only in a warning. A pending deletion that did not happen must not pass
/// for restored work, alone or behind a conflict in another file.
#[cfg(unix)]
#[test]
fn a_restore_that_could_not_delete_a_file_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    for conflicting in [false, true] {
        let repo = init_repo();
        write_file(&repo.path, "other.txt", "committed\n");
        write_file(&repo.path, "locked/old.txt", "committed\n");
        git(&repo.path, &["add", "-A"]);
        git(&repo.path, &["commit", "-qm", "chore: add files"]);
        save(&repo.path);
        let rewrite = if conflicting {
            "printf 'formatted\\n' > tracked.txt\ngit add tracked.txt\n"
        } else {
            ""
        };
        install_pre_commit_hook(
            &repo.path,
            &format!("#!/bin/sh\n{rewrite}chmod 555 locked\n"),
        );
        std::fs::remove_file(repo.path.join("locked/old.txt")).unwrap();
        write_file(&repo.path, "other.txt", "pending work\n");
        if conflicting {
            write_file(&repo.path, "tracked.txt", "pending work\n");
        }

        let output = land(&repo.path, true, || {});
        std::fs::set_permissions(
            repo.path.join("locked"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        assert!(!output.status.success(), "conflicting: {conflicting}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("only part"), "{stderr}");
        assert!(stderr.contains("unable to unlink"), "{stderr}");
        assert!(repo.path.join("locked/old.txt").exists());
    }
}
