use std::{fs, ops::Range, path::Path};

use super::*;
use crate::{
    git::{
        DETACHED_TARGET, changes_between, check_ref, current_worktree_key, head_position,
        head_symbolic_ref, short_sha,
    },
    test_support::*,
};

fn scope_in(r: impl AsRef<Path>, allow_dirty: bool) -> Result<Option<LandScope>> {
    r.as_ref()
        .in_cwd(|| collect_land_scope(allow_dirty, &crate::git::run("status --porcelain", &[])?))
}
fn scope(r: impl AsRef<Path>) -> LandScope {
    scope_in(r, false).unwrap().unwrap()
}
fn land_in(r: impl AsRef<Path>, base: &KiteBase, gs: &[CommitGroup]) -> Result<()> {
    r.as_ref().in_cwd(|| execute_land(base, gs, Hooks::Run))
}
fn land_g(r: impl AsRef<Path>, gs: &[(&str, &[&str])]) -> Result<()> {
    let gs: Vec<_> = gs.iter().map(|(m, fs)| grp(m, fs)).collect();
    land_in(r.as_ref(), &scope(r.as_ref()).0, &gs)
}
fn land1(r: impl AsRef<Path>, msg: &str, fs: &[&str]) -> Result<()> {
    land_g(r, &[(msg, fs)])
}
fn land_tree(r: &TempDir, exp_paths: &[&str], gs: &[(&str, &[&str])]) {
    let (pre, s) = (r.tree(), scope(r));
    assert_eq!(s.2.paths(), exp_paths);
    let gs: Vec<_> = gs.iter().map(|(m, fs)| grp(m, fs)).collect();
    land_in(r, &s.0, &gs).unwrap();
    assert!(r.tree() == pre && r.clean());
}
fn land_tracked(r: impl AsRef<Path>, msg: &str) {
    land1(r, msg, &["tracked.txt"]).unwrap();
}
fn undo_in(r: impl AsRef<Path>) -> Result<()> {
    r.as_ref().in_cwd(undo)
}
fn ref_in(r: impl AsRef<Path>, name: &str) -> Option<String> {
    r.as_ref().in_cwd(|| check_ref(name))
}
fn grp(msg: &str, files: &[&str]) -> CommitGroup {
    CommitGroup {
        message: msg.into(),
        files: sv(files),
    }
}
fn heal_interrupted_land() -> bool {
    current_worktree_key().is_ok_and(|o| pre_land_state().recovery_owner() == Some(o.as_str()))
}
fn leave_interrupted(r: impl AsRef<Path>, base: &KiteBase) -> LandingLand {
    r.as_ref().in_cwd(|| {
        let tgt = head_position().unwrap().land_key();
        let owner = current_worktree_key().unwrap();
        let pre = crate::git::trim("rev-parse HEAD", &[]).unwrap();
        let tx_ref = unique_kite_ref(TRANSACTION_REF_PREFIX);
        let old_pre = check_ref(PRE_LAND_REF);
        let (_, tx) = install_in_progress_marker(
            pre_land_state(),
            old_pre.as_deref(),
            &pre,
            &tgt,
            &owner,
            &tx_ref,
        )
        .unwrap();
        prepare_landing_head(base, &pre, &tx_ref).unwrap();
        crate::git::ok("add tracked.txt", &[]).unwrap();
        crate::git::ok("commit -qm", &["feat: half a landing"]).unwrap();
        tx
    })
}
fn save_two_files(r: &TempDir) {
    r.write("code.txt", "alpha\n");
    r.write("docs.txt", "notes\n");
    r.ca("chore: add code");
    r.write("code.txt", "ALPHA\n");
    r.write("docs.txt", "NOTES\n");
    r.ca("[kite] save 12:00:00");
}
fn completed_land(r: &Path) -> CompletedLand {
    let PreLandState::Atomic(_, AtomicLandPhase::Completed { land }) = r.in_cwd(pre_land_state)
    else {
        panic!()
    };
    land
}
fn save_label(r: &TempDir, label: &str) -> String {
    r.ca(&format!("[kite] save {label}"));
    r.head()
}
fn make_saves(r: &TempDir, count: usize) -> Vec<String> {
    (0..count)
        .map(|i| {
            let f = format!("src/module_{}.rs", i % 7);
            r.write(&f, &format!("// revision {i}\n"));
            if i % 5 == 0 {
                r.write(&format!("docs/note_{i}.md"), "a note\n");
            }
            if i % 5 == 3 && i >= 5 {
                let _ = fs::remove_file(r.join(format!("docs/note_{}.md", i - 8)));
            }
            match i {
                2 => r.write("entry", "a file\n"),
                9 => {
                    r.rm("entry");
                    r.write("entry/inner.txt", "now a directory\n");
                }
                17 => {
                    fs::remove_dir_all(r.join("entry")).unwrap();
                    r.write("entry", "a file again\n");
                }
                21 => {
                    r.g("mv src/module_0.rs src/renamed.rs");
                }
                _ => {}
            }
            save_label(r, &format!("12:{i:02}:00"))
        })
        .collect()
}
fn plan_and_land(
    r: &TempDir,
    saves: &[String],
    ranges: &[Range<usize>],
) -> (LandScope, Vec<WindowPlan>, Result<()>) {
    let s = scope(r);
    let windows = r.in_cwd(|| {
        let mut from = s.0.tree_ish().unwrap();
        let mut out = Vec::new();
        for range in ranges {
            let save = saves[range.end - 1].clone();
            let (paths, _) = changes_between(&from, &save).unwrap();
            from = save.clone();
            let (docs, code): (Vec<_>, Vec<_>) =
                paths.into_iter().partition(|p| p.starts_with("docs/"));
            let mut cs = Vec::new();
            for (k, files) in [("docs", docs), ("feat", code)] {
                if !files.is_empty() {
                    let message = format!("{k}: saves {}", windows::describe_range(range));
                    cs.push(CommitGroup { message, files });
                }
            }
            out.push((range.clone(), save, cs));
        }
        out
    });
    let res = r.in_cwd(|| execute_windowed_land(&s.0, &windows, &[], Hooks::Run));
    (s, windows, res)
}
fn assert_windows_end_on_saves(r: &TempDir, base: Option<&str>, windows: &[WindowPlan]) {
    let range = base.map_or("HEAD".into(), |b| format!("{b}..HEAD"));
    let out = r.g(&format!("log --reverse --format=%s%x20%T {range}"));
    let landed: Vec<_> = out.lines().map(|l| l.rsplit_once(' ').unwrap()).collect();
    let msgs: Vec<_> = windows
        .iter()
        .flat_map(|w| &w.2)
        .map(|c| c.message.as_str())
        .collect();
    let got: Vec<_> = landed.iter().map(|(s, _)| *s).collect();
    assert_eq!(got, msgs);
    let mut pos = 0;
    for w in windows {
        pos += w.2.len();
        assert_eq!(landed[pos - 1].1, r.tree_of(&w.1), "{}", landed[pos - 1].0);
    }
}
fn assert_clean_checkouts(r: &TempDir) {
    let wts = r.g("worktree list --porcelain");
    assert!(
        wts.matches("worktree ").count() == 1 && r.g("branch --list kite-landing-*").is_empty()
    );
}

#[test]
fn tagging_plan_rendering_and_index_records() {
    let tag = |m, e| assert_eq!(append_tag_to_message(m, "PROJ-123"), e);
    tag("feat: add thing", "feat: add thing [PROJ-123]");
    tag("feat: add thing [PROJ-123]", "feat: add thing [PROJ-123]");
    tag(
        "feat: add thing\n\nBody line",
        "feat: add thing [PROJ-123]\n\nBody line",
    );
    colored::control::set_override(false);
    let g1 = grp("feat(api): add webhooks", &["src/api.rs", "src/hooks.rs"]);
    let g2 = grp("docs: refresh readme", &["README.md"]);
    let plan = render_land_plan(&[g1, g2], 3);
    let exp = [
        "Plan: 3 saves → 2 commits",
        "  1. feat(api): add webhooks\n",
        "     ├─ src/api.rs\n",
        "     └─ src/hooks.rs\n",
        "  2. docs: refresh readme\n",
        "     └─ README.md\n",
    ];
    has_all(&plan, &exp);
    let sweep = |n| {
        let files = (0..n).map(|i| format!("src/f{i}.rs")).collect();
        let message = "chore: sweep".into();
        render_land_plan(&[CommitGroup { message, files }], 1)
    };
    let p = sweep(MAX_PLAN_FILES_SHOWN);
    has(&p, &format!("└─ src/f{}.rs\n", MAX_PLAN_FILES_SHOWN - 1));
    assert!(!p.contains("… and"));
    let p = sweep(30);
    let exp = [
        "     ├─ src/f0.rs\n",
        "     ├─ src/f11.rs\n",
        "     └─ … and 18 more\n",
    ];
    has_all(&p, &exp);
    assert!(!p.contains("src/f12.rs"));
    let msg = "feat(api): add webhooks\n\nExplains the change\nover several lines.";
    let p = render_land_plan(&[grp(msg, &["src/api.rs"])], 1);
    let exp = "  1. feat(api): add webhooks\n     Explains the change\n     over several lines.\n";
    has_all(&p, &[exp, "     └─ src/api.rs\n"]);
    assert!(!p.contains("\nExplains the change"));
    let body: Vec<_> = (0..9).map(|i| format!("- change {i}")).collect();
    let msg = format!("fix: many things\n\n{}", body.join("\n"));
    let p = render_land_plan(&[grp(&msg, &["src/api.rs"])], 1);
    has_all(&p, &["     - change 5\n", "     … and 3 more\n"]);
    assert!(!p.contains("- change 6"));
    let (z, o, n) = ("0".repeat(40), "1".repeat(40), "2".repeat(40));
    let raw = format!(
        ":100644 100644 {o} {n} M\0src/a.rs\0:100644 000000 {o} {z} D\0gone\nline.txt\0:000000 120000 {z} {n} A\0link\0:160000 160000 {o} {n} M\0module\0"
    );
    let rec = index_records(&raw).unwrap();
    assert!(rec.len() == 4 && rec["src/a.rs"] == format!("100644 {n}\tsrc/a.rs\0"));
    assert_eq!(
        rec["gone\nline.txt"],
        format!("000000 {z}\tgone\nline.txt\0")
    );
    assert!(
        rec["link"] == format!("120000 {n}\tlink\0")
            && rec["module"] == format!("160000 {n}\tmodule\0")
    );
    assert!(index_records("").unwrap().is_empty());
    index_records(":100644 100644 x\0").expect_err("malformed record");
}

#[test]
fn scope_collection_and_bare_pre_land_pointers() {
    let _l = acquire_cwd_lock();
    let r = init_repo();
    r.uref(PRE_LAND_REF, &r.head());
    let (state, blocks) = r.in_cwd(|| (pre_land_state(), recovery_blocks_commands()));
    assert!(matches!(state, PreLandState::Atomic(_, AtomicLandPhase::Empty)) && !blocks.unwrap());
    save_two_files(&r);
    let pre = r.head();
    land1(&r, "feat: land over stale", &["code.txt", "docs.txt"]).unwrap();
    assert_eq!(ref_in(&r, PRE_LAND_REF).as_deref(), Some(pre.as_str()));
    undo_in(&r).unwrap();
    assert_eq!(r.head(), pre);
    let r = init_repo();
    r.write("tracked.txt", "dirty\n");
    ehas(scope_in(&r, false), "Working directory must be clean");
    let r = saved_repo();
    r.write("other.txt", "local worktree change\n");
    let s = scope_in(&r, true).unwrap().unwrap();
    assert!(matches!(s.0, KiteBase::Commit(_)) && s.1 == 1);
    assert!(s.2.paths().iter().any(|p| p == "tracked.txt"));
    let r = init_repo();
    r.save("scratch.txt", "temporary\n");
    r.rm("scratch.txt");
    r.ca("[kite] save 12:00:01");
    let s = scope(&r);
    assert!(s.1 == 2 && s.2.paths().is_empty());
}

#[test]
fn staging_groups_deletions_renames_modes_and_special_paths() {
    let _l = acquire_cwd_lock();
    let r = init_repo();
    save_two_files(&r);
    let gs = [
        ("docs: update notes", &["docs.txt"][..]),
        ("feat: upcase code", &["code.txt"]),
    ];
    land_tree(&r, &["code.txt", "docs.txt"], &gs);
    assert_eq!(
        r.g("log --pretty=%s -n 2"),
        "feat: upcase code\ndocs: update notes\n"
    );
    assert!(r.show("HEAD^:docs.txt") == "NOTES\n" && r.show("HEAD^:code.txt") == "alpha\n");
    let r = init_repo();
    r.rm("other.txt");
    r.ca("[kite] save 12:00:00");
    land_tree(&r, &["other.txt"], &[("chore: drop other", &["other.txt"])]);
    assert!(
        !r.g("ls-tree --name-only HEAD")
            .lines()
            .any(|l| l == "other.txt")
    );
    let r = init_repo();
    save_two_files(&r);
    let h = "for file in $(git diff --cached --name-only); do\n  printf 'formatted %s\\n' \"$file\" > \"$file\"\n  git add -- \"$file\"\ndone";
    r.sh("pre-commit", h);
    let gs = [
        ("docs: update notes", &["docs.txt"][..]),
        ("feat: update code", &["code.txt"]),
    ];
    land_g(&r, &gs).unwrap();
    assert!(
        r.show("HEAD^:docs.txt") == "formatted docs.txt\n" && r.show("HEAD^:code.txt") == "alpha\n"
    );
    assert!(r.show("HEAD:code.txt") == "formatted code.txt\n" && r.clean());
    let r = init_repo();
    r.commit("entry", "old file\n", "feat: entry");
    r.rm("entry");
    r.write("entry/file.txt", "new nested file\n");
    r.ca("[kite] save 12:00:00");
    let saved = r.head();
    let gs = [
        ("feat: nested entry", &["entry/file.txt"][..]),
        ("refactor: drop", &["entry"]),
    ];
    ehas(land_g(&r, &gs), "Staging included \"entry\" outside");
    assert!(r.head() == saved && r.clean());
    let r = init_repo();
    r.rm("tracked.txt");
    r.write("tracked.txt/nested.txt", "now a directory\n");
    r.ca("[kite] save 12:00:00");
    let gs = [
        ("refactor: drop", &["tracked.txt"][..]),
        ("feat: add", &["tracked.txt/nested.txt"]),
    ];
    land_tree(&r, &["tracked.txt", "tracked.txt/nested.txt"], &gs);
    assert_eq!(r.g("ls-tree -r --name-only HEAD^"), "other.txt\n");
    let r = init_repo();
    r.commit(".gitignore", "secret.txt\n", "chore: ignore secrets");
    r.write("secret.txt", "saved anyway\n");
    r.g("add -f secret.txt");
    r.cm("[kite] save 12:00:00");
    land1(&r, "feat: add secret", &["secret.txt"]).unwrap();
    assert_eq!(r.show("HEAD:secret.txt"), "saved anyway\n");
    let r = init_repo();
    r.write(".env", "SECRET=1\n");
    r.write("run.sh", "echo hi\n");
    r.ca("chore: add env by mistake");
    r.g("rm -q --cached .env");
    r.stage(".gitignore", ".env\n");
    r.cfg("core.fileMode", "false");
    r.g("update-index --chmod=+x run.sh");
    r.cm("[kite] save 12:00:00");
    let fs = [".env", ".gitignore", "run.sh"];
    land_tree(&r, &fs, &[("chore: stop tracking .env", &fs)]);
    assert!(r.g("ls-tree HEAD .env").is_empty() && r.read(".env") == "SECRET=1\n");
    assert!(r.g("ls-tree HEAD run.sh").starts_with("100755 "));
    let r = init_repo();
    r.commit("old.txt", "one\ntwo\nthree\nfour\nfive\n", "chore: add old");
    r.g("mv old.txt new.txt");
    r.cm("[kite] save 12:00:00");
    let fs = ["new.txt", "old.txt"];
    land_tree(&r, &fs, &[("refactor: rename old to new", &fs)]);
    let listed = r.g("ls-tree --name-only HEAD");
    assert!(listed.lines().any(|l| l == "new.txt") && !listed.lines().any(|l| l == "old.txt"));
    #[cfg(unix)]
    {
        let r = init_repo();
        r.commit("run.sh", "echo hi\n", "chore: add script");
        chmod(&r.join("run.sh"), 0o755);
        r.ca("[kite] save 12:00:00");
        land_tree(&r, &["run.sh"], &[("chore: chmod run.sh", &["run.sh"])]);
        assert!(r.g("ls-tree HEAD run.sh").starts_with("100755 "));
    }
    let r = init_repo();
    r.commit("café/résumé.md", "base\n", "chore: add notes");
    r.save("café/résumé.md", "updated\n");
    let p = ["café/résumé.md"];
    land_tree(&r, &p, &[("docs: update notes", &p)]);
    #[cfg(unix)]
    {
        let r = init_repo();
        let body = "the file a*b.txt would match\n";
        r.commit("axxb.txt", body, "chore: add decoy");
        r.write("a*b.txt", "glob-shaped name\n");
        r.write(":colon.txt", "pathspec-magic-shaped name\n");
        r.write("quote\".txt", "quoted in the diff header\n");
        r.write("axxb.txt", "changed too, and assigned elsewhere\n");
        r.ca("[kite] save 12:00:00");
        let odd = ["a*b.txt", ":colon.txt", "quote\".txt"];
        let gs = [("feat: awkward", &odd[..]), ("chore: decoy", &["axxb.txt"])];
        let all = [":colon.txt", "a*b.txt", "axxb.txt", "quote\".txt"];
        land_tree(&r, &all, &gs);
        let prev = r.g("show --name-only --pretty=format: HEAD^");
        assert!(!prev.lines().any(|l| l == "axxb.txt"));
        assert_eq!(
            r.show("HEAD:axxb.txt"),
            "changed too, and assigned elsewhere\n"
        );
    }
    let r = init_repo();
    r.commit(".gitattributes", "* text=auto\n", "chore: normalize");
    r.save("code.txt", "alpha\r\nbeta\r\n");
    land_tree(&r, &["code.txt"], &[("feat: add code", &["code.txt"])]);
}

#[test]
fn land_undo_root_nested_hooks_and_pending_work() {
    let _l = acquire_cwd_lock();
    let r = saved_repo();
    let (branch, pre) = (r.branch(), r.head());
    assert!(matches!(scope(&r).0, KiteBase::Commit(_)));
    land_tracked(&r, "feat: land tracked change");
    assert!(r.log1() == "feat: land tracked change" && r.rev(PRE_LAND_REF) == pre);
    assert!(r.branch() == branch && r.g("branch --list kite-recovery-*").trim().is_empty());
    undo_in(&r).unwrap();
    assert!(r.head() == pre && r.clean() && ref_in(&r, PRE_LAND_REF).is_none());
    let r = init_repo();
    r.write("tracked.txt", "my work\n");
    r.write("brand-new.txt", "new file\n");
    let (before, head) = (r.status(), r.head());
    r.ca("[kite] save 12:00:00");
    assert!(r.clean());
    undo_in(&r).unwrap();
    assert!(r.head() == head && r.status() == before && r.read("tracked.txt") == "my work\n");
    assert_eq!(r.read("brand-new.txt"), "new file\n");
    let r = saved_repo();
    r.write("tracked.txt", "newer than the save\n");
    undo_in(&r).unwrap();
    assert!(r.read("tracked.txt") == "newer than the save\n" && r.log1() == "chore: initial");
    let r = init_repo();
    r.save("tracked.txt", "first\n");
    land_tracked(&r, "feat: landed");
    let landed = r.head();
    r.commit("tracked.txt", "second\n", "[kite] save 13:00:00");
    undo_in(&r).unwrap();
    assert_eq!(r.head(), landed);
    r.g("checkout -- tracked.txt");
    undo_in(&r).unwrap();
    assert_eq!(r.log1(), "[kite] save 12:00:00");
    let r = init_root_kite_repo();
    undo_in(&r).unwrap();
    assert!(ref_in(&r, "HEAD").is_none() && r.read("tracked.txt") == "base\n");
    let r2 = init_root_kite_repo();
    r2.g("checkout -q --detach");
    let head = r2.head();
    has_all(&efmt(undo_in(&r2)), &["HEAD is detached", "git switch -c"]);
    assert_eq!(r2.head(), head);
    let r = init_repo();
    let def = r.branch();
    r.g("checkout -q -b feature-a");
    r.save("tracked.txt", "saved change\n");
    land_tracked(&r, "feat: land tracked change");
    r.co(&def);
    r.commit("elsewhere.txt", "unrelated work\n", "feat: unrelated work");
    let protected = r.head();
    ehas(undo_in(&r), "The last land was on `feature-a`");
    assert!(r.head() == protected && r.join("elsewhere.txt").exists());
    assert!(ref_in(&r, PRE_LAND_REF).is_some());
    let r = init_root_kite_repo();
    let (branch, pre) = (r.branch(), r.head());
    assert!(matches!(scope(&r).0, KiteBase::Root));
    land_tracked(&r, "feat: bootstrap project");
    assert!(r.log1() == "feat: bootstrap project" && r.rev(PRE_LAND_REF) == pre);
    assert_eq!(r.branch(), branch);
    let r = init_repo();
    let nested = r.join("nested");
    fs::create_dir_all(&nested).unwrap();
    r.save("nested/feature.txt", "saved change\n");
    land1(&nested, "feat: land nested change", &["nested/feature.txt"]).unwrap();
    assert_eq!(r.log1(), "feat: land nested change");
    let r = saved_repo();
    let branch = r.branch();
    let s = efmt(land1(&r, "feat: land", &["missing.txt"]));
    let back = format!("You are back on `{branch}` with every save intact");
    has_all(&s, &[&back, "run `kt land` again"]);
    assert!(!s.contains("kite-recovery-") && r.branch() == branch);
    assert!(r.g("branch --list kite-recovery-*").trim().is_empty() && r.clean());
    let r = saved_repo();
    let (s, cs) = (scope(&r), [grp("feat: landed", &["tracked.txt"])]);
    r.sh("pre-commit", "echo 'pre-commit: nope'\nexit 1");
    ehas(land_in(&r, &s.0, &cs), "Git hook blocked the commit");
    r.in_cwd(|| execute_land(&s.0, &cs, Hooks::Skip)).unwrap();
    assert_eq!(r.log1(), "feat: landed");
    let r = init_repo();
    save_two_files(&r);
    let h = "git branch --format='%(refname:short)' >> .git/seen";
    r.sh("pre-commit", h);
    let gs = [
        ("feat: code", &["code.txt"][..]),
        ("docs: notes", &["docs.txt"]),
    ];
    land_g(&r, &gs).unwrap();
    assert!(r.read(".git/seen").contains("kite-landing-"));
    assert!(r.g("branch --list kite-landing-*").trim().is_empty());
    let r = init_repo();
    let branch = r.branch();
    r.sh("post-checkout", "exit 1");
    r.write("tracked.txt", "landed change\n");
    r.cam("[kite] save 12:00:00");
    let (s, g) = (
        scope(&r),
        [grp("feat: land despite hook", &["tracked.txt"])],
    );
    r.in_cwd(|| execute_land(&s.0, &g, Hooks::Skip)).unwrap();
    assert!(r.log1() == "feat: land despite hook" && r.branch() == branch);
    r.write("tracked.txt", "rejected change\n");
    r.cam("[kite] save 12:01:00");
    let saved = r.head();
    r.sh("pre-commit", "exit 1");
    let res = land1(&r, "feat: rejected", &["tracked.txt"]);
    ehas(res, "The rewrite was undone");
    assert!(r.head() == saved && r.branch() == branch);
    let r = saved_repo();
    r.stage("other.txt", "pending\n");
    r.in_cwd(stash::save).unwrap();
    let h = "printf 'formatted\\n' > tracked.txt\ngit add tracked.txt";
    r.sh("pre-commit", h);
    land_tracked(&r, "feat: update");
    let landed = r.head();
    r.rm(".git/hooks/pre-commit");
    let (_h, linked) = r.worktree("HEAD^");
    linked.commit("tracked.txt", "another worktree\n", "[kite] save 12:00:01");
    land_tracked(&linked, "feat: other work");
    undo_in(&r).unwrap();
    assert!(r.head() == landed && r.show(":other.txt") == "pending\n");
    assert!(r.read("tracked.txt") == "formatted\n" && !r.in_cwd(stash::is_pending).unwrap());
}

#[test]
fn detached_head_worktrees_and_active_git_operations() {
    let _l = acquire_cwd_lock();
    let r = saved_repo();
    let head = r.head();
    r.g("checkout -q --detach");
    r.in_cwd(|| land_preflight(false)).unwrap();
    let s = efmt(r.in_cwd(|| land_preflight(true)));
    has_all(&s, &["HEAD is detached", "git switch -c"]);
    assert!(r.head() == head && r.g("branch --list kite-*").trim().is_empty());
    let r = saved_repo();
    let branch = r.branch();
    r.g("checkout -q --detach");
    let (pre, pre_tree) = (r.head(), r.tree());
    land_tracked(&r, "feat: land tracked change");
    assert!(r.in_cwd(head_symbolic_ref).is_none() && r.log1() == "feat: land tracked change");
    assert!(r.tree() == pre_tree && r.rev(&branch) == pre);
    assert_eq!(completed_land(&r).target, DETACHED_TARGET);
    assert!(r.rev(PRE_LAND_REF) == pre && r.g("branch --list kite-*").trim().is_empty());
    let r = saved_repo();
    let (branch, pre, pre_tree) = (r.branch(), r.head(), r.tree());
    let (_h, linked) = r.worktree("HEAD");
    land_tracked(&linked, "feat: land linked worktree change");
    assert!(linked.in_cwd(head_symbolic_ref).is_none());
    assert_eq!(linked.log1(), "feat: land linked worktree change");
    assert!(linked.tree() == pre_tree && r.rev(&branch) == pre);
    let wt_key = linked.in_cwd(current_worktree_key).unwrap();
    assert_eq!(completed_land(&linked).owner.unwrap(), wt_key);
    let r = init_root_kite_repo();
    let branch = r.branch();
    r.g("checkout -q --detach");
    let pre = r.head();
    assert!(matches!(scope(&r).0, KiteBase::Root));
    land_tracked(&r, "feat: bootstrap project");
    assert!(r.in_cwd(head_symbolic_ref).is_none() && r.log1() == "feat: bootstrap project");
    assert!(r.rev(&branch) == pre && r.g("branch --list kite-*").trim().is_empty());
    let r = init_root_kite_repo();
    r.g("checkout -q --detach");
    let pre = r.head();
    assert!(matches!(scope(&r).0, KiteBase::Root));
    let res = land1(&r, "feat: bootstrap", &["missing.txt"]);
    ehas(res, "the detached HEAD at");
    assert!(r.in_cwd(head_symbolic_ref).is_none() && r.head() == pre);
    assert!(r.g("branch --list kite-*").trim().is_empty() && r.clean());
    let (r, _remote) = init_repo_with_remote_branch("teammate-work");
    r.save("tracked.txt", "saved change\n");
    r.g("checkout -q --detach");
    let pre = r.head();
    land_tracked(&r, "feat: land tracked change");
    undo_in(&r).unwrap();
    assert!(r.head() == pre && r.in_cwd(head_symbolic_ref).is_none());
    assert!(ref_in(&r, PRE_LAND_REF).is_none());
    let r = saved_repo();
    let branch = r.branch();
    land_tracked(&r, "feat: land tracked change");
    r.g("checkout -q --detach");
    let protected = r.head();
    let e = efmt(undo_in(&r));
    let on = format!("The last land was on `{branch}`");
    has_all(&e, &[&on, "the detached HEAD at"]);
    assert!(r.head() == protected && ref_in(&r, PRE_LAND_REF).is_some());
    let r = init_repo();
    let base = r.head();
    r.save("tracked.txt", "saved change\n");
    r.g("checkout -q --detach");
    land_tracked(&r, "feat: land tracked change");
    let landed = r.head();
    r.g("checkout -q -b picked-up");
    let protected = r.head();
    let e = efmt(undo_in(&r));
    let sw = format!("git switch --detach {}", short_sha(&landed));
    has_all(&e, &["The last land was on a detached HEAD", &sw]);
    assert!(r.head() == protected && ref_in(&r, PRE_LAND_REF).is_some());
    r.g(&format!("checkout -q --detach {base}"));
    let e = efmt(undo_in(&r));
    let sw = format!("git switch --detach {landed}");
    has_all(&e, &["no longer on the history", &sw]);
    assert!(r.head() == base && ref_in(&r, PRE_LAND_REF).is_some());
    let r = init_repo();
    r.g("checkout -q -b side");
    r.commit("tracked.txt", "side\n", "feat: side");
    r.co("-");
    r.commit("tracked.txt", "main\n", "feat: main");
    let _ = std::process::Command::new("git")
        .args(["merge", "side"])
        .current_dir(&r.path)
        .output();
    ehas(r.in_cwd(|| land_preflight(false)), "merge in progress");
    let r = init_repo();
    let (_h, wt) = r.worktree("HEAD");
    let dir = std::path::PathBuf::from(wt.in_cwd(current_worktree_key).unwrap());
    for (marker, is_dir, exp) in [
        ("rebase-merge", true, "rebase"),
        ("rebase-apply", true, "rebase or am"),
        ("CHERRY_PICK_HEAD", false, "cherry-pick"),
        ("REVERT_HEAD", false, "revert"),
        ("BISECT_START", false, "bisect"),
        ("sequencer", true, "sequenced cherry-pick or revert"),
    ] {
        let p = dir.join(marker);
        if is_dir {
            fs::create_dir(&p).unwrap();
        } else {
            fs::write(&p, "m\n").unwrap();
        }
        ehas(wt.in_cwd(|| land_preflight(false)), exp);
        if is_dir {
            fs::remove_dir(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }
    let r = saved_repo();
    let (orig, s) = (r.head(), scope(&r));
    let wt = r.in_cwd(current_worktree_key).unwrap();
    fs::write(Path::new(&wt).join("BISECT_START"), "marker\n").unwrap();
    let g = [grp("feat: landed", &["tracked.txt"])];
    ehas(land_in(&r, &s.0, &g), "bisect in progress");
    assert!(r.head() == orig && ref_in(&r, PRE_LAND_REF).is_none());
    r.g("checkout -q --detach");
    ehas(undo_in(&r), "before running `kt undo`");
    assert_eq!(r.head(), orig);
}

#[test]
fn interrupted_lands_worktree_ownership_and_finalization_races() {
    let _l = acquire_cwd_lock();
    for detached in [true, false] {
        let r = saved_repo();
        let branch = r.branch();
        if detached {
            r.g("checkout -q --detach");
        }
        let saves = r.head();
        leave_interrupted(&r, &KiteBase::Commit(r.rev("HEAD~1")));
        let partial = r.head();
        assert!(r.in_cwd(heal_interrupted_land) && r.head() == partial);
        undo_in(&r).unwrap();
        if detached {
            assert!(r.in_cwd(head_symbolic_ref).is_none());
        } else {
            assert_eq!(r.branch(), branch);
        }
        assert!(r.head() == saves && r.clean() && ref_in(&r, PRE_LAND_REF).is_none());
    }
    let r = saved_repo();
    let saves = r.head();
    let (_ha, wt_a) = r.worktree("HEAD");
    let (_hb, wt_b) = r.worktree("HEAD~1");
    let owner_a = wt_a.in_cwd(current_worktree_key).unwrap();
    wt_a.uref(PRE_LAND_REF, &saves);
    wt_a.cfg(PRE_LAND_BRANCH_KEY, DETACHED_TARGET);
    wt_a.cfg(PRE_LAND_WORKTREE_KEY, &owner_a);
    let mut c = std::process::Command::new("git");
    let _ = c
        .args(["config", "--local", "--unset", PRE_LAND_HEAD_KEY])
        .current_dir(&wt_a)
        .output();
    let (hb, sb, fb) = (wt_b.head(), wt_b.status(), wt_b.read("tracked.txt"));
    wt_b.in_cwd(heal_interrupted_land);
    ehas(undo_in(&wt_b), "another worktree");
    ehas(wt_b.in_cwd(|| land_preflight(false)), "still in progress");
    assert!(wt_b.head() == hb && wt_b.status() == sb);
    assert!(wt_b.read("tracked.txt") == fb && wt_b.rev(PRE_LAND_REF) == saves);
    let r = saved_repo();
    let (saves, branch) = (r.head(), r.branch());
    let owner_a = r.in_cwd(current_worktree_key).unwrap();
    let (_h, wt_b) = r.worktree("HEAD~1");
    r.cfg(PRE_LAND_BRANCH_KEY, &branch);
    r.cfg(PRE_LAND_WORKTREE_KEY, &owner_a);
    r.uref(PRE_LAND_REF, &saves);
    for c in [
        "checkout -q --detach",
        "reset -q --soft HEAD~1",
        "reset -q",
        "add tracked.txt",
    ] {
        r.g(c);
    }
    r.cm("feat: half a landing");
    wt_b.co(&branch);
    let (hb, sb) = (wt_b.head(), wt_b.status());
    assert!(!wt_b.in_cwd(heal_interrupted_land));
    ehas(undo_in(&wt_b), "another worktree");
    assert!(wt_b.head() == hb && wt_b.status() == sb);
    assert!(wt_b.rev(PRE_LAND_REF) == saves && wt_b.in_cwd(legacy_marker).1.is_none());
    let r = saved_repo();
    let (saves, branch) = (r.head(), r.branch());
    let (_h, det) = r.worktree("HEAD~1");
    r.cfg(PRE_LAND_BRANCH_KEY, &branch);
    r.uref(PRE_LAND_REF, &saves);
    let (hd, sd) = (det.head(), det.status());
    assert!(!det.in_cwd(heal_interrupted_land));
    ehas(undo_in(&det), "rollback marker is incomplete");
    let pre = det.in_cwd(|| land_preflight(false));
    ehas(pre, "rollback marker is incomplete");
    assert!(det.head() == hd && det.status() == sd && det.rev(PRE_LAND_REF) == saves);
    let r = saved_repo();
    let (branch, pre, base) = (r.branch(), r.head(), KiteBase::Commit(r.rev("HEAD~1")));
    let (_h, linked) = r.worktree("HEAD~1");
    let tx = leave_interrupted(&r, &base);
    linked.co(&branch);
    let fin = || finalize_landed_head(&Head::Branch(branch.clone()), &pre, &tx.transaction_ref);
    ehas(r.in_cwd(fin), "another worktree");
    assert_eq!(r.rev(&branch), pre);
    undo_in(&r).unwrap();
    assert!(r.in_cwd(head_symbolic_ref).is_none() && r.head() == pre);
    assert!(ref_in(&r, &tx.transaction_ref).is_none());
    let r = saved_repo();
    let (branch, pre, tree) = (r.branch(), r.head(), r.tree());
    let tx = leave_interrupted(&r, &KiteBase::Commit(r.rev("HEAD~1")));
    let adv = r.git(&["commit-tree", &tree, "-p", &pre, "-m", "feat: concurrent"]);
    let adv = adv.trim();
    r.git(&["update-ref", &format!("refs/heads/{branch}"), adv, &pre]);
    let fin = || finalize_landed_head(&Head::Branch(branch.clone()), &pre, &tx.transaction_ref);
    ehas(r.in_cwd(fin), "moved while Kite was landing");
    assert_eq!(r.rev(&branch), adv);
    ehas(undo_in(&r), "newer value was left untouched");
    assert_eq!(r.rev(&branch), adv);
    let r = init_root_kite_repo();
    r.g("checkout -q --detach");
    let pre = r.head();
    let tx = r.in_cwd(|| {
        let owner = current_worktree_key().unwrap();
        let tx_ref = unique_kite_ref(TRANSACTION_REF_PREFIX);
        let old_pre = check_ref(PRE_LAND_REF);
        let (_, tx) = install_in_progress_marker(
            pre_land_state(),
            old_pre.as_deref(),
            &pre,
            DETACHED_TARGET,
            &owner,
            &tx_ref,
        )
        .unwrap();
        prepare_landing_head(&KiteBase::Root, &pre, &tx_ref).unwrap();
        tx
    });
    assert!(ref_in(&r, "HEAD").is_none());
    undo_in(&r).unwrap();
    assert!(r.in_cwd(head_symbolic_ref).is_none() && r.head() == pre);
    assert!(ref_in(&r, &tx.transaction_ref).is_none());
    let r = saved_repo();
    land_tracked(&r, "feat: landed");
    let landed = r.head();
    r.in_cwd(heal_interrupted_land);
    assert!(r.head() == landed && r.log1() == "feat: landed");
    r.in_cwd(|| {
        let PreLandState::Atomic(oid, AtomicLandPhase::Completed { land }) = pre_land_state()
        else {
            panic!()
        };
        let head = crate::git::trim("rev-parse HEAD", &[]).unwrap();
        restore_completed_land(&begin_completed_undo(oid, land, &head).unwrap()).unwrap();
    });
    assert_eq!(r.log1(), "[kite] save 12:00:00");
    undo_in(&r).unwrap();
    assert_eq!(r.log1(), "[kite] save 12:00:00");
    assert!(matches!(
        r.in_cwd(pre_land_state),
        PreLandState::Atomic(_, AtomicLandPhase::Empty)
    ));
    let holder = TempDir::new("kite-moved-repo");
    let orig = holder.join("before");
    fs::create_dir(&orig).unwrap();
    init_isolated_repo(&orig);
    orig.commit("tracked.txt", "base\n", "chore: initial");
    orig.save("tracked.txt", "saved change\n");
    let (saves, branch) = (orig.head(), orig.sym());
    leave_interrupted(&orig, &KiteBase::Commit(orig.rev("HEAD~1")));
    let moved = holder.join("after");
    fs::rename(&orig, &moved).unwrap();
    assert!(moved.in_cwd(recovery_blocks_commands).unwrap());
    undo_in(&moved).unwrap();
    assert!(moved.sym() == branch && moved.head() == saves && moved.clean());
    assert!(ref_in(&moved, PRE_LAND_REF).is_none());
}

#[test]
fn marker_failures_rollbacks_and_version_errors() {
    let _l = acquire_cwd_lock();
    let r = saved_repo();
    let first = r.head();
    land_tracked(&r, "feat: first");
    let (prev_state, prev_pre) = (ref_in(&r, LAND_STATE_REF), ref_in(&r, PRE_LAND_REF));
    r.commit("tracked.txt", "second save\n", "[kite] save 13:00:00");
    let saves = r.head();
    let col = unique_kite_ref(TRANSACTION_REF_PREFIX);
    r.uref(&col, &saves);
    let res = r.in_cwd(|| {
        let (k, w) = (head_position()?.land_key(), current_worktree_key()?);
        let old_pre = check_ref(PRE_LAND_REF);
        install_in_progress_marker(pre_land_state(), old_pre.as_deref(), &saves, &k, &w, &col)
    });
    assert_eq!(r.rev(&col), saves);
    r.git(&["update-ref", "-d", &col, &saves]);
    ehas(res, "Could not install rollback state");
    assert!(ref_in(&r, LAND_STATE_REF) == prev_state && ref_in(&r, PRE_LAND_REF) == prev_pre);
    assert_eq!(r.head(), saves);
    let race = saved_repo();
    let rhead = race.head();
    let res = race.in_cwd(|| {
        let (st, old_pre) = (ensure_no_land_in_progress()?, check_ref(PRE_LAND_REF));
        race.uref(PRE_LAND_REF, &rhead);
        race.cfg(PRE_LAND_BRANCH_KEY, "other");
        let (k, w) = (head_position()?.land_key(), current_worktree_key()?);
        let tx = unique_kite_ref(TRANSACTION_REF_PREFIX);
        install_in_progress_marker(st, old_pre.as_deref(), &rhead, &k, &w, &tx)
    });
    ehas(res, "Could not install rollback state");
    assert!(ref_in(&race, PRE_LAND_REF).as_deref() == Some(rhead.as_str()));
    assert_eq!(race.in_cwd(legacy_marker).0.as_deref(), Some("other"));
    FAIL_LANDED_HEAD_WRITE.store(true, std::sync::atomic::Ordering::SeqCst);
    let res = land1(&r, "feat: second", &["tracked.txt"]);
    ehas(res, "The rewrite was undone");
    assert!(r.head() == saves && r.log1() == "[kite] save 13:00:00");
    assert_eq!(ref_in(&r, PRE_LAND_REF), prev_pre);
    land1(&r, "feat: second", &["missing.txt"]).unwrap_err();
    assert!(r.head() == saves && r.rev(PRE_LAND_REF) == first);
    let r = saved_repo();
    let h = "printf 'reformatted by a hook\\n' > tracked.txt\nexit 1";
    r.sh("pre-commit", h);
    land1(&r, "feat: land", &["tracked.txt"]).unwrap_err();
    assert_eq!(r.read("tracked.txt"), "reformatted by a hook\n");
    let r = init_repo();
    let blob = r.hash(br#"{"version":99,"phase":"empty"}"#);
    r.uref(LAND_STATE_REF, &blob);
    has_all(
        &efmt(r.in_cwd(recovery_blocks_commands)),
        &["version 99", "kt undo"],
    );
}

#[test]
fn windowed_land_histories_root_and_abandoned_cleanup() {
    let _l = acquire_cwd_lock();
    let r = init_repo();
    let (base, saves) = (r.head(), make_saves(&r, 40));
    let (tip, branch) = (saves[39].clone(), r.sym());
    let (s, windows, res) = plan_and_land(&r, &saves, &[0..1, 1..9, 9..10, 10..22, 22..23, 23..40]);
    res.unwrap();
    assert!(s.1 == 40 && r.tree() == r.tree_of(&tip) && r.sym() == branch && r.clean());
    assert_clean_checkouts(&r);
    assert_windows_end_on_saves(&r, Some(&base), &windows);
    assert!(windows.iter().any(|w| w.2.len() == 2));
    undo_in(&r).unwrap();
    assert_eq!(r.head(), tip);
    let r = init_root_kite_repo();
    let mut saves = vec![r.head()];
    saves.extend(make_saves(&r, 6));
    let (s, windows, res) = plan_and_land(&r, &saves, &[0..2, 2..7]);
    res.unwrap();
    assert!(s.0 == KiteBase::Root && r.g("rev-list --max-parents=0 HEAD").lines().count() == 1);
    assert_windows_end_on_saves(&r, None, &windows);
    assert!(r.tree() == r.tree_of(&saves[6]) && r.clean());
    assert_clean_checkouts(&r);
    let r = init_repo();
    let saves = make_saves(&r, 3);
    let (tip, s) = (saves[2].clone(), scope(&r));
    let folder = r.in_cwd(|| {
        let tx_ref = unique_kite_ref(TRANSACTION_REF_PREFIX);
        let tgt = head_position().unwrap().land_key();
        let wt = current_worktree_key().unwrap();
        let old_pre = check_ref(PRE_LAND_REF);
        install_in_progress_marker(
            pre_land_state(),
            old_pre.as_deref(),
            &tip,
            &tgt,
            &wt,
            &tx_ref,
        )
        .unwrap();
        let folder =
            std::env::temp_dir().join(tx_ref.replace(TRANSACTION_REF_PREFIX, "kite-land-"));
        let co = folder.join("checkout");
        crate::git::ok("worktree add --detach", &[co.to_str().unwrap(), &tip]).unwrap();
        crate::git::ok("symbolic-ref HEAD", &[&tx_ref]).unwrap();
        if let KiteBase::Commit(base) = &s.0 {
            crate::git::ok("update-ref", &[&tx_ref, base]).unwrap();
        }
        folder
    });
    assert!(r.in_cwd(recovery_blocks_commands).unwrap());
    undo_in(&r).unwrap();
    assert!(r.head() == tip && r.clean() && !folder.exists());
    assert_clean_checkouts(&r);
}

#[cfg(unix)]
#[test]
fn windowed_land_hooks_isolation_and_rollback() {
    use std::os::unix::fs::MetadataExt;
    let _l = acquire_cwd_lock();
    let r = init_repo();
    let saves = make_saves(&r, 12);
    r.sh("pre-commit", "staged=$(git diff --cached --name-only --diff-filter=ACMR)\n[ -n \"$staged\" ] || exit 0\nif [ -n \"$(git diff --name-only -- $staged)\" ]; then echo 'staged files have unstaged changes' >&2; exit 1; fi");
    plan_and_land(&r, &saves, &[0..4, 4..8, 8..12]).2.unwrap();
    assert_eq!(r.tree(), r.tree_of(&saves[11]));
    let id = |p: &Path| {
        let m = fs::metadata(p).unwrap();
        (m.ino(), m.modified().unwrap())
    };
    let r = init_repo();
    r.write("settings.env", "saved by mistake\n");
    let mut saves = vec![save_label(&r, "12:00:00")];
    r.rm("settings.env");
    r.write(".gitignore", "settings.env\n");
    saves.extend(make_saves(&r, 8));
    r.write("settings.env", "the user's real settings\n");
    let (p1, p2) = (r.join("tracked.txt"), r.join("src/module_3.rs"));
    let before = [id(&p1), id(&p2)];
    plan_and_land(&r, &saves, &[0..1, 1..5, 5..9]).2.unwrap();
    assert_eq!(r.read("settings.env"), "the user's real settings\n");
    assert!([id(&p1), id(&p2)] == before && r.clean());
    let r = init_repo();
    let base = r.head();
    r.write("style.txt", "unformatted\n");
    let mut saves = vec![save_label(&r, "12:00:00")];
    saves.extend(make_saves(&r, 6));
    r.sh("pre-commit", "if git diff --cached --name-only | grep -qx style.txt; then printf 'formatted\\n' > style.txt; git add style.txt; fi");
    plan_and_land(&r, &saves, &[0..1, 1..4, 4..7]).2.unwrap();
    let rev = r.g(&format!("rev-list --reverse {base}..HEAD"));
    let first = rev.lines().next().unwrap();
    assert_eq!(r.show(&format!("{first}:style.txt")), "formatted\n");
    assert!(r.show("HEAD:style.txt") == "formatted\n" && r.read("style.txt") == "formatted\n");
    assert!(r.g(&format!("diff --name-only {} HEAD", saves[6])).trim() == "style.txt" && r.clean());
    let r = init_repo();
    let (base, saves) = (r.head(), make_saves(&r, 12));
    r.sh("pre-commit", "if git diff --cached --name-only | grep -qx src/module_1.rs; then printf 'scribbled\\n' >> src/module_1.rs; fi");
    let (_, windows, res) = plan_and_land(&r, &saves, &[0..4, 4..8, 8..12]);
    res.unwrap();
    assert_windows_end_on_saves(&r, Some(&base), &windows);
    assert_eq!(r.status(), "");
    let r = init_repo();
    let saves = make_saves(&r, 12);
    let (tip, branch) = (saves[11].clone(), r.sym());
    r.sh("pre-commit", "if grep -q 'revision 5' src/module_5.rs 2>/dev/null; then echo 'lint failed on revision 5' >&2; exit 1; fi");
    let e = efmt(plan_and_land(&r, &saves, &[0..4, 4..8, 8..12]).2);
    let exp = [
        "lint failed on revision 5",
        "Could not land saves 5-8",
        "--no-verify",
        "every save intact",
    ];
    has_all(&e, &exp);
    assert!(r.head() == tip && r.sym() == branch && r.clean());
    assert_clean_checkouts(&r);
    assert!(r.in_cwd(recovery_blocks_commands).is_ok_and(|b| !b));
    let r = init_repo();
    let saves = make_saves(&r, 4);
    let h = "printf 'reformatted by a hook\\n' > src/module_1.rs\nexit 1";
    r.sh("pre-commit", h);
    let res = plan_and_land(&r, &saves, &[0..2, 2..4]).2;
    ehas(res, "Could not land saves 1-2");
    assert!(r.read("src/module_1.rs") == "// revision 1\n" && r.clean());
    assert_clean_checkouts(&r);
}
