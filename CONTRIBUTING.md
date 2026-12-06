# Contributing to Kite

Kite is a small Rust command-line tool that runs Git. Prefer direct functions, ordinary owned values, and names that explain the workflow. Add an abstraction when it removes a real source of confusion or repeated mistakes.

## Run it locally

Install stable Rust and Git, then use:

```sh
cargo build --locked
cargo run -- --help
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 .github/scripts/test_prepare_release.py
node --test .github/tests/tidy-pullfrog-reviews.test.cjs
```

The last two lines test the release and review-cleanup automation and need Python 3 and Node.js.

Use a disposable Git repository when trying commands that save, land, or undo. The compiled program is `target/debug/kt`. The test suite creates temporary repositories, local remotes, and fake AI/GitHub responses; it needs no account credentials or live AI calls.

## Daily releases

The daily and manually dispatched release checks publish a new release only when Rust-related files differ from the source of the previous release. These include `src/`, `tests/`, `benches/`, `examples/`, `crates/`, Rust files (`*.rs`), Cargo manifests and lockfiles, `.cargo/`, and the root Rust toolchain configuration. Changes under `.github/` never qualify. Documentation-only changes and fully reverted Rust changes skip release builds and publishing.

A release never writes to the default branch, which only takes changes through pull requests. The release commit holds the new version in `Cargo.toml` and `Cargo.lock` and the new `CHANGELOG.md` section. It sits on top of the tested commit and is reachable only through its calendar tag (`YYYY.MM.DD`). The version and `CHANGELOG.md` on the default branch are therefore not updated by releases: `CHANGELOG.md` there stops at 2026.09.25, the last release committed to it. When looking for the previous release, later runs consider only tags on these release commits and skip a calendar tag made by hand. The complete changelog is in the newest release tag (`git show <tag>:CHANGELOG.md`), and each GitHub release carries its own notes.

If publishing fails after the release tag was pushed, finish it with "Re-run failed jobs" on that run, while its build artifacts are kept (seven days) and no newer calendar tag exists, or with a new run on the same UTC day. Both publish the tag's pinned source. Later runs treat the tag as the previous release and do not return to it, and a run that finds a newer calendar tag stops instead of publishing older source after it. A run whose release is already published stops too, so finishing a release both ways leaves the published one untouched, and so does a run that cannot find out because the lookup failed.

## Find the code

| File or directory | Responsibility |
| --- | --- |
| `src/main.rs` | Command arguments, dispatch, quicksave, and branch switching |
| `src/git.rs` | Git subprocesses, refs, saved history, and exact file paths |
| `src/land.rs` | Plan, preview, and execute a local land |
| `src/land/commits.rs` | Build commit groups and check hook edits stay within their files |
| `src/land/windows.rs` | Cut saves into windows and plan them concurrently for `--granularity` |
| `src/land/replay.rs` | Build windowed lands in a private checkout, one window at a time |
| `src/land/state.rs` | Persist the transaction and read older recovery markers |
| `src/land/recovery.rs` | Undo saves and lands; recover interrupted operations |
| `src/land/stash.rs` | Preserve and restore uncommitted work during dirty lands |
| `src/land/publish.rs` | Publish with explicit protection for remote work |
| `src/ai.rs` | AI configuration, requests, retries, and response extraction |
| `src/synth.rs` | Commit planning prompt and validated file groups |
| `src/synth/messages.rs` | One message per save for `--granularity per-save` |
| `src/diff.rs` | Changed files and bounded diff context |
| `src/pr.rs` | PR lookup, drafting, preview, and creation or refresh |
| `src/pr/guidance.rs` | Find PR templates and dedicated writing skills |
| `src/babysit.rs` | Launch the `kt ship --babysit` agent and close it when the PR is merged or closed |
| `src/babysit/session.rs` | Run that agent as its own terminal job, and stop everything it started |
| `src/ui.rs` | Terminal prompts, progress, and shared messages |
| `tests/` | Tests that run the actual CLI against disposable repositories |
| `.github/scripts/` | Release metadata preparation and its tests |
| `.github/tests/` | Tests for the Pullfrog review cleanup workflow |

Focused tests usually live beside the code. Landing's larger test collection is in `src/land/tests.rs`, with lands that follow history in `src/land/history_tests.rs`. Shared unit-test repository helpers live in `src/test_support.rs`.

## Make a change

For a bug, first reproduce the user's sequence with the CLI and inspect the resulting files, staging, branch, and history. Keep a regression test for the behavior that failed. Check normal use and the failure path your change affects.

The important promises are concrete:

- A failed hook returns users to their original branch or detached commit with every save intact. A land in the user's checkout keeps the hook's edits so users can save and retry; a land built in a private checkout discards them with it.
- Landing preserves the saved file tree except for changes committed by successful hooks to the current group's files. A land that follows history also ends every window on its last save's tree, and builds it in a private checkout rather than the user's files. Check staging before and after hooks so another group's files cannot slip in. AI suggests messages and file groups; Git state and file coverage stay under program control.
- Record recovery information before changing history or stashing work. A crash must leave enough information for `kt undo`.
- Ref changes use the expected old commit. New work from another process or person must survive.

Keep these promises visible in the code. Recovery state uses separate types for separate phases so required values do not become a collection of optional fields. Use simple owned strings where borrowing would complicate an API. Avoid adding a generic framework for one caller.

When changing prompts, inspect actual plans and prose using [Reviewing AI output](docs/ai-output-evaluation.md). Passing parser tests does not establish writing quality. Keep instructions separate from repository evidence, and never treat source text or a skill's operational directions as permission to execute commands.

Update the README and `skills/use-kite` when command behavior changes. The shipped skill teaches agents how to operate Kite; PR writing skills supply prose guidance to `kt pr`. They serve different purposes.
