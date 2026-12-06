"""Exercise release preparation and the publish job's commit step against local
Git repositories and a fake gh."""

from datetime import datetime, timezone
from itertools import takewhile
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("prepare_release.py").resolve()
WORKFLOW = SCRIPT.parents[1] / "workflows/daily-release.yml"
REFUSE_STEP = "Refuse to publish an out-of-date or finished release"


def workflow_step(name):
    """Return the shell script of the named workflow step, as the runner executes it."""
    lines = WORKFLOW.read_text().splitlines()
    start = next(i for i, line in enumerate(lines) if line.strip() == f"- name: {name}")
    run = next(i for i in range(start, len(lines)) if lines[i].strip() == "run: |")
    indent = " " * (len(lines[run]) - len(lines[run].lstrip()) + 2)
    script = takewhile(lambda line: not line.strip() or line.startswith(indent), lines[run + 1:])
    return "\n".join(line[len(indent):] for line in script)


class PrepareReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="kite-release-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "-b", "main")
        self.git("config", "user.name", "Release Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "core.hooksPath", str(self.root / "no-hooks"))
        (self.repo / "Cargo.toml").write_text(
            '[package]\nname = "release-test"\nversion = "0.1.0"\nedition = "2024"\n'
        )
        (self.repo / "src").mkdir()
        (self.repo / "src/main.rs").write_text('fn main() { println!("{}", env!("CARGO_PKG_VERSION")); }')
        (self.repo / ".gitignore").write_text("/target\n")
        self.run_command("cargo", "generate-lockfile")
        self.git("add", ".gitignore", "Cargo.toml", "Cargo.lock", "src")
        self.git("commit", "-m", "feat: first change")
        self.git("commit", "--allow-empty", "-m", "fix: second change")
        binary = self.root / "bin"
        binary.mkdir()
        fake_gh = binary / "gh"
        fake_gh.write_text(
            '#!/bin/sh\nif [ "$GH_RESPONSE" = "404" ]; then echo "gh: Not Found (HTTP 404)" >&2; exit 1; fi\n'
            'if [ "$GH_RESPONSE" = "error" ]; then echo "network unavailable" >&2; exit 1; fi\n'
            'printf "%s\\n" "$GH_RESPONSE"\n'
        )
        fake_gh.chmod(0o755)
        self.env = dict(
            os.environ, PATH=f"{binary}:{os.environ['PATH']}", GH_RESPONSE="404",
            GITHUB_REPOSITORY="example/repo", GITHUB_SERVER_URL="https://example.invalid",
            GITHUB_OUTPUT=str(self.root / "outputs"),
        )
        today = datetime.now(timezone.utc)
        self.tag = today.strftime("%Y.%m.%d")
        self.version = f"{today.year}.{today.month}.{today.day}"

    def run_command(self, *args):
        return subprocess.check_output(args, cwd=self.repo, text=True, stderr=subprocess.DEVNULL).strip()

    def git(self, *args):
        return self.run_command("git", *args)

    def prepare(self, response="404"):
        self.env["GH_RESPONSE"] = response
        result = subprocess.run(["python3", str(SCRIPT)], cwd=self.repo, env=self.env, text=True, capture_output=True)
        return result

    def outputs(self):
        return dict(line.split("=", 1) for line in (self.root / "outputs").read_text().splitlines())

    def release(self, tag):
        """Release HEAD under this tag the way the workflow does: the release commit
        holds the prepared files and is reachable only through its tag."""
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.git("checkout", "--detach")
        self.git("add", "Cargo.toml", "Cargo.lock", "CHANGELOG.md")
        self.git("commit", "-m", f"chore(release): {tag} [skip-ci]")
        self.git("tag", tag)
        self.git("checkout", "main")
        (self.repo / "release_notes.md").unlink()
        return self.git("rev-parse", tag)

    def protected_remote(self):
        """A bare copy of the repository that, like the real one, refuses direct
        pushes to its branches."""
        remote = self.root / "remote.git"
        self.git("clone", "--quiet", "--bare", ".", str(remote))
        hooks = remote / "hooks"
        hooks.mkdir(exist_ok=True)
        (hooks / "update").write_text(
            '#!/bin/sh\ncase "$1" in refs/heads/*) echo "protected branch: $1" >&2; exit 1 ;; esac\n'
        )
        (hooks / "update").chmod(0o755)
        subprocess.run(["git", "config", "core.hooksPath", str(hooks)], cwd=remote, check=True)
        return remote

    def publish(self, remote, source_sha, minute, changelog_note=""):
        """Run the publish job's commit step in a checkout like the job's: fresh,
        shallow, without tags, and holding the prepared release files. Each attempt
        commits at its own time, as a real retry does, so it gets its own commit id."""
        checkout = Path(tempfile.mkdtemp(dir=self.root))
        for command in [
            ["git", "init", "--quiet"],
            ["git", "config", "commit.gpgsign", "false"],
            ["git", "config", "core.hooksPath", str(self.root / "no-hooks")],
            ["git", "remote", "add", "origin", remote.as_uri()],
            ["git", "fetch", "--quiet", "--no-tags", "--depth=1", "origin", source_sha],
            ["git", "checkout", "--quiet", "--detach", "FETCH_HEAD"],
        ]:
            subprocess.run(command, cwd=checkout, check=True)
        for name in ["Cargo.toml", "Cargo.lock", "CHANGELOG.md"]:
            shutil.copy(self.repo / name, checkout)
        with (checkout / "CHANGELOG.md").open("a") as file:
            file.write(changelog_note)
        date = f"2000-01-01T00:{minute:02}:00Z"
        return subprocess.run(
            ["bash", "-c", workflow_step("Commit and tag the tested source")],
            cwd=checkout, text=True, capture_output=True,
            env=dict(self.env, RELEASE_TAG=self.tag, GIT_AUTHOR_DATE=date, GIT_COMMITTER_DATE=date),
        )

    def refuse(self, tag, release="404"):
        """Run the publish job's first check as the run for this tag, with gh
        answering for its release."""
        return subprocess.run(
            ["bash", "-c", workflow_step(REFUSE_STEP)], cwd=self.repo, text=True, capture_output=True,
            env=dict(self.env, RELEASE_TAG=tag, GH_RESPONSE=release),
        )

    def test_prepared_source_builds_the_release_version_and_links_every_commit(self):
        before = self.git("rev-parse", "HEAD")
        shas = self.git("log", "--format=%H").splitlines()
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["source_sha"], before)
        self.assertEqual(self.git("rev-parse", "HEAD"), before)
        self.assertEqual(self.run_command("cargo", "run", "--quiet", "--locked"), self.version)
        notes = (self.repo / "release_notes.md").read_text()
        for sha in shas:
            self.assertIn(f"/commit/{sha})", notes)
        self.assertEqual(self.git("tag", "--list"), "")

    def test_published_release_and_api_failure_leave_source_untouched(self):
        for response, expected in [(json.dumps({"draft": False}), 0), ("error", 1)]:
            with self.subTest(response=response):
                result = self.prepare(response)
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertEqual(self.git("status", "--porcelain"), "")
                self.assertFalse((self.repo / "release_notes.md").exists())

    def test_retry_uses_tagged_source_without_duplicating_changelog(self):
        tagged_sha = self.release(self.tag)
        changelog = self.git("show", f"{self.tag}:CHANGELOG.md")
        self.git("commit", "--allow-empty", "-m", "feat: tomorrow's change")
        result = self.prepare(json.dumps({"draft": True}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["source_sha"], tagged_sha)
        self.assertEqual(self.outputs()["tag_exists"], "true")
        self.assertEqual((self.repo / "CHANGELOG.md").read_text().strip(), changelog)
        self.assertNotIn("tomorrow", (self.repo / "release_notes.md").read_text())

    def test_publish_step_pushes_only_the_tag(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        source_sha = self.outputs()["source_sha"]
        remote = self.protected_remote()

        published = self.publish(remote, source_sha, minute=0)
        self.assertEqual(published.returncode, 0, published.stderr)
        self.assertEqual(self.git("ls-remote", str(remote), "refs/heads/main").split()[0], source_sha)
        self.git("fetch", "--quiet", str(remote), f"refs/tags/{self.tag}:refs/tags/{self.tag}")
        self.assertEqual(self.git("rev-parse", f"{self.tag}^"), source_sha)

    def test_publish_step_rerun_reuses_only_the_tag_it_built(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        source_sha = self.outputs()["source_sha"]
        remote = self.protected_remote()

        first = self.publish(remote, source_sha, minute=0)
        self.assertEqual(first.returncode, 0, first.stderr)
        released = self.git("ls-remote", str(remote))
        # "Re-run failed jobs" repeats the step with the first attempt's outputs.
        rerun = self.publish(remote, source_sha, minute=10)
        self.assertEqual(rerun.returncode, 0, rerun.stderr)
        # A run that built other contents must not go on to upload them to this tag.
        stale = self.publish(remote, source_sha, minute=20, changelog_note="- built from other source\n")
        self.assertNotEqual(stale.returncode, 0)
        self.assertEqual(self.git("ls-remote", str(remote)), released)

    def test_publish_refuses_to_run_behind_a_newer_release(self):
        remote = self.protected_remote()
        self.git("push", "--quiet", str(remote), "HEAD:refs/tags/2000.01.02")
        # Only ends like a calendar tag, so it is no release.
        self.git("push", "--quiet", str(remote), "HEAD:refs/tags/nightly/2000.01.09")
        self.git("remote", "add", "origin", remote.as_uri())
        # An older run re-run later, the newest release's own retry, and the next day's run.
        for tag, refused in [("2000.01.01", True), ("2000.01.02", False), ("2000.01.03", False)]:
            with self.subTest(tag=tag):
                result = self.refuse(tag)
                self.assertEqual(result.returncode != 0, refused, result.stdout + result.stderr)

    def test_publish_refuses_a_release_that_is_already_published(self):
        self.git("remote", "add", "origin", self.protected_remote().as_uri())
        # A run re-run after its release was finished another way must leave it
        # alone. A draft, or no release yet, is still this run's to finish. A
        # lookup that fails says neither, so the run stops rather than guess.
        for release, refused in [("404", False), ("true", False), ("false", True), ("error", True)]:
            with self.subTest(release=release):
                result = self.refuse(self.tag, release)
                self.assertEqual(result.returncode != 0, refused, result.stdout + result.stderr)

    def test_previous_release_excludes_old_changes(self):
        self.release("2000.01.01")
        (self.repo / "src/main.rs").write_text('fn main() { println!("fresh change"); }')
        self.git("add", "src/main.rs")
        self.git("commit", "-m", "fix: fresh change")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = (self.repo / "release_notes.md").read_text()
        self.assertIn("fresh change", notes)
        self.assertNotIn("first change", notes)

    def test_changelog_continues_from_the_previous_release_tag(self):
        (self.repo / "CHANGELOG.md").write_text("# Changelog\n\n## 1999.12.31\n\n- an old release\n")
        self.git("add", "CHANGELOG.md")
        self.git("commit", "-m", "chore(release): 1999.12.31 [skip-ci]")
        self.release("2000.01.01")
        (self.repo / "src/main.rs").write_text('fn main() { println!("fresh change"); }')
        self.git("add", "src/main.rs")
        self.git("commit", "-m", "fix: fresh change")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        # The default branch's copy stops at the last release committed to it,
        # as the real one does: the earlier release's section can only have
        # come from its tag.
        changelog = (self.repo / "CHANGELOG.md").read_text()
        self.assertEqual(changelog.count("fresh change"), 1)
        self.assertEqual(changelog.count("first change"), 1)
        self.assertEqual(changelog.count("an old release"), 1)
        self.assertLess(changelog.index("fresh change"), changelog.index("first change"))

    def test_a_calendar_tag_made_by_hand_is_not_a_release(self):
        self.release("2000.01.01")
        (self.repo / "src/main.rs").write_text('fn main() { println!("hotfix"); }')
        self.git("add", "src/main.rs")
        self.git("commit", "-m", "fix: hotfix")
        self.git("tag", "2000.01.02")
        self.git("commit", "--allow-empty", "-m", "docs: later words")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        # The hand tag released nothing: the hotfix is still new, and the
        # changelog still builds on the last real release.
        self.assertIn("hotfix", (self.repo / "release_notes.md").read_text())
        self.assertEqual((self.repo / "CHANGELOG.md").read_text().count("first change"), 1)

    def test_no_new_changes_skips_release(self):
        self.release("2000.01.01")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"should_release": "false"})
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_unrelated_changes_skip_release_without_modifying_files(self):
        self.release("2000.01.01")
        for filename in [".github/workflows/ci.yml", ".github/fixture.rs", ".github/Cargo.toml",
                         "README.md", "docs/guide.md", "skills/example/SKILL.md", "justfile"]:
            with self.subTest(filename=filename):
                path = self.repo / filename
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("unrelated change\n")
                self.git("add", filename)
                self.git("commit", "-m", "chore: update repository files")
                result = self.prepare()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {"should_release": "false"})
                self.assertEqual(self.git("status", "--porcelain"), "")

    def test_rust_build_inputs_and_test_assets_trigger_release(self):
        self.release("2000.01.01")
        released_source = self.git("rev-parse", "HEAD")
        for filename, content in [
            ("Cargo.toml", '\n# build metadata\n'),
            ("Cargo.lock", '\n# dependency metadata\n'),
            ("build.rs", 'fn main() {}\n'),
            (".cargo/config.toml", '# cargo configuration\n'),
            ("rust-toolchain.toml", '[toolchain]\nchannel = "stable"\n'),
            ("tests/fixtures/input.txt", 'test input\n'),
        ]:
            with self.subTest(filename=filename):
                path = self.repo / filename
                path.parent.mkdir(parents=True, exist_ok=True)
                with path.open("a") as file:
                    file.write(content)
                self.git("add", filename)
                self.git("commit", "-m", "build: update Rust inputs")
                result = self.prepare()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs()["should_release"], "true")
                self.git("reset", "--hard", released_source)
                self.git("clean", "-fd")

    def test_reverted_rust_change_skips_release(self):
        self.release("2000.01.01")
        (self.repo / "src/main.rs").write_text('fn main() {}')
        self.git("add", "src/main.rs")
        self.git("commit", "-m", "fix: temporary change")
        self.git("revert", "--no-edit", "HEAD")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"should_release": "false"})
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_deleted_rust_file_triggers_release(self):
        (self.repo / "src/unused.rs").write_text('// old module\n')
        self.git("add", "src/unused.rs")
        self.git("commit", "-m", "feat: old module")
        self.release("2000.01.01")
        self.git("rm", "src/unused.rs")
        self.git("commit", "-m", "refactor: delete unused module")
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["should_release"], "true")


if __name__ == "__main__":
    unittest.main()
