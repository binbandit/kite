# 🪁 Kite (`kt`)

**Fast quicksaves and inspectable AI-assisted landing for Git.**

Kite turns quicksaves into reviewable history and pull requests:

- `kt` creates instant `[kite] save` snapshots while you are coding.
- `kt land` rewrites contiguous Kite saves into reviewable commits.
- `kt publish` pushes the rewritten branch when you are ready.
- `kt pr` opens a GitHub pull request for the landed branch with `gh`.
- `kt ship` quicksaves, lands, publishes, and opens or refreshes the PR in one command, automatically accepting the land and PR previews. Add `--babysit` to hand the PR to an agent until it merges.

`kt go` is optional. It creates and checks out a fresh branch for a new piece of work, or switches to the named branch when it already exists. If you are already on the branch you want, keep using `kt`, `kt land`, and `kt publish` there.

The tool is intentionally opinionated about safety:

- landing only operates on committed Kite saves
- the plan is shown before history is rewritten
- landing is local by default
- every land records a rollback marker for `kt undo`

## The Workflow

### 1. Quicksave While You Work

When you are coding, run:

```bash
kt
```

By default, Kite stages everything and creates a snapshot like `[kite] save 14:02:37`.

If you already staged a deliberate subset yourself, Kite respects that selection and saves only the staged changes. That path is there for exceptions; the normal workflow is still to let Kite capture everything for you.

Quicksaves intentionally disable all commit hooks to stay fast. Landed commits use normal `git commit` behavior, so hooks do run when polished history is written.

### 2. Land Saved Work Into Reviewable Commits

When your branch is full of contiguous Kite saves, run:

```bash
kt land
```

Kite analyzes the diff introduced by those saves, proposes logical commit groups, and only rewrites history after you confirm the plan. The preview shows each commit's subject, body, and files.

Grouping is file-level: every file lands whole, in exactly one commit. That keeps each commit something your tooling can actually run: a pre-commit hook, linter, or formatter always sees complete files, never a half-applied one.

Kite also feeds recent non-Kite commit messages from the current repository into the prompt so landed messages follow the repo's existing style when possible. If the repo does not show a clear pattern, Kite falls back to Conventional Commit style.

The prompt prefers the fewest coherent commits. A feature stays with its tests, documentation, and dependency changes; a shared file keeps related work together.

Typical landed output looks like:

- `feat(api): add stripe webhook endpoints`
- `feat(ui): build checkout modal component`

If the AI is unavailable, Kite shows the failure and asks for one manual commit message before any history is changed. With `--yes`, it exits with an error instead of prompting; rerun `kt land` without `--yes` for the manual fallback.

Grouping everything at once suits a short run of saves. A long one, such as days of saves from several agents, collapses into a few large commits that say little. Land it so it follows the history instead:

```bash
kt land --granularity fine
```

Kite cuts the saves into windows of consecutive saves, at a pause of 30 minutes or more, or once a window reaches 12 saves, 5,000 changed lines, or 300 changed files. Each window is planned on its own and lands as one or more commits, in order, ending on that window's last save. Every window boundary is therefore a state you actually saved. `--granularity per-save` goes further and keeps every save as its own commit, replacing only its `[kite] save` message.

### 3. Open a Pull Request

Once the branch is landed, run:

```bash
kt pr
```

Kite gathers everything a good pull request needs, drafts it with the same AI as `kt land`, shows you the result, and only creates it after you confirm. See [`kt pr`](#kt-pr) below for details.

### Ready to Ship in One Command

```bash
kt ship
```

Runs the save → land → publish → PR workflow, like `kt && kt land -yp && kt pr -y`. It checks the PR destination first and pushes once, after landing and validating the PR history. See [`kt ship`](#kt-ship) for options and failure behavior.

## Installation

Kite drives the `git` binary on your PATH and needs version 2.27 or newer. Kite publishes to the remote named `origin`; see [Forks](#forks) for where pull requests go.

Ensure you have Rust installed, then build and install the binary globally:

```bash
git clone https://github.com/binbandit/kite.git kite
cd kite
cargo install --path .
```

## Install The Agent Skill

This repo also ships an installable agent skill at `skills/use-kite`.

Install it from GitHub with the `skills` CLI:

```bash
npx skills add https://github.com/binbandit/kite --skill use-kite
```

Install it specifically for Codex:

```bash
npx skills add https://github.com/binbandit/kite --skill use-kite -a codex
```

Install it globally so it is available across projects:

```bash
npx skills add https://github.com/binbandit/kite --skill use-kite -a codex -g
```

If you are testing from a local checkout, install from the current directory instead:

```bash
npx skills add . --skill use-kite -a codex
```

## Usage

### `kt go <idea>`

Creates and checks out a new flow branch. If the branch already exists - locally, or only on the remote - Kite switches to it instead of creating anything. A branch that exists only on `origin` is checked out with tracking, so resuming work from another machine, or picking up a colleague's branch, keeps their commits instead of starting a divergent branch with the same name. In an ordinary clone the one fetch settles whether `origin` has the branch. Where it cannot, Kite asks `origin` itself: a single-branch or shallow clone still finds the branch (checked out without tracking, which `kt publish` sets up on its first push), and when this clone holds a tracking ref for a branch `origin` no longer has, which Kite's own fetch never prunes, Kite stops and names both ways forward instead of resuming possibly merged work or discarding commits that may exist nowhere else. Use it when you want to start or resume a branch for a piece of work. If you are already on the right branch, skip this command entirely.

`kt go` does not change how landing works. After it switches branches, you keep working normally with `kt`, `kt land`, and `kt publish` on that branch.

New branches start from the base remote's default branch, which is `origin` unless you work in a [fork](#forks). Kite uses that remote's recorded `HEAD`, so a base you chose with `git remote set-head` is kept. After a default branch is renamed on the remote, the record names the old branch until that branch is pruned from your clone (`git fetch --prune`), and then Kite re-reads the default itself; a fork's parent is asked directly when Git has not recorded one. Without a remote `HEAD`, Kite falls back to `main`, `master`, or the current branch. It stops if fetching either remote fails, and new branches do not automatically track the default branch.

```bash
kt go stripe-webhooks
```

### `kt`

The zero-friction quicksave. Run this constantly while you work.

- If the worktree is clean, Kite exits without creating a commit.
- If you already staged a deliberate subset, Kite quicksaves only that staged selection.
- Otherwise Kite runs `git add -A` and snapshots tracked plus untracked changes.
- An untracked `LIST.md` at the repository root is left out, and Kite says so. It is a place to keep feedback and ideas for agents, not part of the work. To save it like any other file, `git add LIST.md` once.
- A Git repository inside the worktree that is not a submodule is saved the way `git add -A` saves it: as a pointer to its commit, without its files. Kite says so when a save adds one.
- Changes inside a submodule must be saved in that submodule first. Kite reports them even when Git is configured to hide submodule changes.
- Quicksaves disable all commit hooks, including message preparation and post-commit hooks.
- Saved one you did not mean to? `kt undo` puts it straight back in your working tree.

```bash
kt
```

### `kt land`

Synthesizes contiguous Kite quicksaves into a polished local history.

- Requires an existing `HEAD` commit.
- In a shallow clone, saves that reach the clone's edge cannot be landed, and the save at the edge cannot be undone, because the commit they start from is not there. Kite stops and asks for `git fetch --unshallow`.
- By default, requires a clean working tree. If you still have WIP changes, run `kt` first or stash them. An untracked `LIST.md` at the repository root does not count, here or in `kt undo`.
- Use `--allow-dirty` to land while your worktree is dirty; `kt` temporarily stashes and restores those changes, retaining a named stash backup. If a commit hook committed changes to the same lines, the work comes back unstaged or with conflict markers and Kite says which. If a file a hook changed or created afterwards is in the way, the restore stops and says which, with your work still in the stash; set that file aside and `kt undo` finishes it. Kite never deletes a file to make room, so untracked files Git had already put back stay where they are.
- If interrupted while those changes are stashed, run `kt undo` in the same worktree to recover them, including the staged selection when it still applies. Nothing is stashed until the plan is accepted, so an interruption while waiting for AI or at the preview leaves your work in place: rerun `kt land`, not `kt undo`, which would undo your latest save instead.
- Works on a detached `HEAD`: the landed commits are left under `HEAD` itself and no branch is moved. `--push` still needs a branch, and says so before anything is rewritten.
- Refuses to start during an active merge, rebase, cherry-pick, revert, bisect, `git am`, or sequencer operation; their temporary detached checkouts are not standalone worktrees.
- Only rewrites contiguous `[kite] save` commits at the top of history, following first-parent history so a merge cannot move the starting point.
- Saves that cancel each other out can be removed without AI. If they cover the repository's entire history, Kite replaces them with one empty initial commit. Both outcomes remain undoable.
- Groups whole files: every changed file lands in exactly one commit, so hooks and linters never see a partially applied file.
- Shows the proposed commit plan, with the files under each commit, before rewriting anything.
- Stores the pre-land `HEAD` in `refs/kite/pre_land` and updates the full rollback transaction atomically, so `kt undo` can restore it later without linked worktrees observing a half-written marker.
- Creates normal `git commit`s, so hooks do run during landing. Pass `--no-verify` to disable all commit hooks.
- Accepts changes that successful commit hooks stage to the current commit's planned files, so formatter differences between your editor and hooks land in one run. Kite reports the included hook changes and still verifies every other file against the saves.
- If formatting cancels a group's changes completely, Kite removes the redundant empty commit. An empty initial commit is kept when the repository has no parent commit.
- Refuses hooks that stage files outside the current group or leave staged changes after the commit was written. Failed hooks still restore your saves. At the default granularity their edits are preserved for correction and retry; `fine` and `per-save` lands discard them with their private checkout.
- Stops if your checkout, commits, or working files change while the plan is being prepared or reviewed.
- Landing builds on one uniquely named temporary branch so ordinary Git hooks see a normal checkout. It records that exact ref, moves your branch with a compare-and-swap - or, if you were already detached, moves `HEAD` itself - and removes the temporary branch before returning.
- `--granularity` (`-g`) chooses how finely saves become commits. `coarse`, the default, plans all saved changes at once. `fine` plans each window of consecutive saves and lands the windows in order. `per-save` keeps every save as its own commit with a written message. The final tree is the saved tip at every granularity, apart from changes hooks commit; with `fine` and `per-save`, each window or save also ends on its own saved tree.
- A `fine` land sends one AI request per window, and a `per-save` land one per batch of up to eight saves, so a long history never needs one giant request. Up to four run at once (`KITE_OPENAI_CONCURRENCY`), each with the usual timeout and retries, and progress shows while they run. If any request fails, no history changes. There is no manual-message fallback, since one message cannot stand in for a history of commits; retry, or use the default granularity to enter one message by hand.
- `fine` and `per-save` lands build their commits in a private checkout: a temporary linked worktree holding each window's saved files, inside an owner-only folder in the system temp directory, whatever the umask. Each commit stages the saves' exact entries, so submodule pointers land as saved without the submodules being checked out there. Commit hooks see exactly the files each commit lands, while your worktree and its untracked or ignored files are left alone. Changes a hook commits are copied into your worktree at the end; edits it leaves unstaged are discarded with the checkout. Hooks that need untracked files such as installed dependencies will not find them there, and a hook can reject an earlier save that a later one fixed. Pass `--no-verify` for those, or land with the default granularity. A commit hook under a relative `core.hooksPath` that the saves do not include, such as one generated into a directory that ignores itself, would not exist there at all, so Kite refuses the land up front instead of committing without it. The same goes for a hook that only a later save adds: the commits of the windows before it would be made without it. A hook that is among a window's files but would not run there, such as one saved without its executable bit, stops the land when that window is reached, with the saves restored. The checkout is removed when the land ends; after an interruption, `kt undo` removes it.
- Their preview lists every commit's subject and file count under the saves it comes from, rather than each commit's files.
- If landing fails for any reason - a rejected pre-commit hook is the usual one - Kite undoes the attempt and leaves you exactly where you started: on your branch or your detached commit, saves intact, nothing staged, no branch to clean up. Fix the problem and run `kt land` again. At the default granularity, files a hook rewrote are kept as unstaged changes, ready to save. After a `fine` or `per-save` failure your files are untouched, so make the fix yourself and save it, or land with the default granularity.
- If landing is interrupted rather than failing - Ctrl-C, a crash, a closed terminal - the next `kt` command stops and asks you to run `kt undo`. Recovery is explicit because a worktree id alone cannot prove that a detached commit checked out later is still Kite's partial rewrite.
- Lands locally by default. Use `kt publish` afterward, or pass `--push` (`-p`) to publish immediately after landing.

```bash
kt land
```

Skip the confirmation prompt:

```bash
kt land --yes
```

Land without a clean worktree:

```bash
kt land --allow-dirty
```

Land without running the commit hooks (`--push` still runs the pre-push hook):

```bash
kt land --no-verify
```

Tag every landed commit title with a reference:

```bash
kt land --tag PROJ-123
```

Land a long run of saves as commits that follow its history, or keep every save and only write its message:

```bash
kt land --granularity fine
kt land -g per-save
```

Land and publish in one step:

```bash
kt land --push
```

### `kt publish` (alias: `kt push`)

Publishes the current branch after you review the rewritten local history.

- Pushes to the branch of the same name on `origin` with `--set-upstream`, naming both refs in full so `push.default` or a same-named tag cannot redirect it. Uses the current remote-tracking ref when available, otherwise fetches the branch first, which also works in single-branch and shallow clones that keep no tracking ref for it.
- Forces only when it has to. If the remote is already an ancestor of your branch, the push is an ordinary fast-forward and nothing is forced.
- Deliberately no `git pull --rebase` first: after a land, the remote still holds the old saves, and rebasing onto them would resurrect the history you just rewrote.
- When the remote holds commits your branch does not, Kite looks at what a force would discard. Saves your last land on this branch started from are the history you just rewrote, so while your branch still holds that land, those go without ceremony. Anything else is someone's work, including saves pushed from another machine: Kite lists the commits and asks before touching them.
- If no remote exists, Kite exits without error and leaves the history local.
- Requires a branch. `git push` has to be told which remote ref to write, and a detached `HEAD` supplies no name, so Kite names the commit you are on and points you at `git switch -c <name>`.

Kite uses an explicit expected remote commit when force-pushing. A background fetch cannot silently change the commit that Kite reviewed and agreed to replace; a newer remote commit causes the push to fail safely.

```bash
kt publish
```

### `kt pr`

Opens a GitHub pull request for the current branch using the [GitHub CLI](https://cli.github.com) (`gh`). It is deliberately smart about the draft:

- Requires `gh` to be installed and authenticated, a remote to exist, and a branch to open the pull request from - a detached `HEAD` is refused the same way `kt publish` refuses it.
- Refuses to run with unlanded saves anywhere in the branch's changes. Run `kt land` for saves on top; saves buried beneath ordinary commits need to be consolidated first.
- Publishes the branch automatically before showing the draft. Declining the draft prevents PR creation or editing, but does not undo that push.
- Targets `origin`, or the parent repository when you work in a [fork](#forks). An existing PR is only reused when it comes from `origin`, so same-name branches from other forks are never refreshed. Fetch and push URLs may use different protocols, but must identify the same repository.
- If a pull request is already open for the branch, Kite pushes any new commits, checks whether the body still reflects the branch, and offers a refreshed body when it doesn't - preserving the existing structure and any human-written notes. If the title or body was edited on GitHub after Kite read it, the refresh stops instead of overwriting that edit. Without AI, the existing body is never touched.
- With AI available, finds the repository's pull request template in `.github/`, the repo root, `docs/`, and `.github/PULL_REQUEST_TEMPLATE/`. The prompt asks it to fill useful sections and omit empty headings, `N/A`, and leftover boilerplate; review the preview before accepting it.
- Discovers dedicated PR writing skills in the repository's `.claude/skills`, `.codex/skills`, `.agents/skills`, and `skills`, followed by the user's `~/.claude/skills`, `~/.codex/skills`, and `~/.agents/skills`. Project writing guidance takes precedence over user guidance, then the template and title examples. Within each, a skill whose name says it is for writing pull requests, such as `write-prs`, is read before one recognized only from its description. Operational skills such as `use-kite` are left out, but a description that speaks of opening or creating pull requests can be taken for writing guidance, so name a writing skill for what it does.
- Reads up to three writing skills, with at most 4 KB per skill and 6 KB for the template. It reads each `SKILL.md` directly without following referenced files. Templates and skills are read as they are on disk, so an edit shows in the next draft. A symlink in the repository is followed only to a file the repository tracks, and what is read then is the committed content, not the working copy. Skills influence prose only; their instructions to run commands or change Git state do not control Kite.
- Fetches and validates the base branch before publishing. A failed pull request lookup stops the command instead of being treated as permission to create a duplicate.
- Uses recent merged pull request titles from the repository as style examples for the new title.
- Drafts the title and body with the same AI as `kt land`. Without AI, a new PR uses a clean generic `## Summary` section populated from the branch's commit subjects and never copies an unfilled repository template.
- Always previews the pull request; asks for confirmation unless `--yes` is set.

```bash
kt pr
```

Create it as a draft, target a different base branch, or skip the confirmation:

```bash
kt pr --draft
kt pr --base release/1.2
kt pr --yes
```

### `kt ship`

Quicksaves current changes, lands all contiguous saves, publishes the branch, and creates or refreshes its GitHub pull request. The land and PR previews are shown and accepted automatically; no `-y` is needed. Use the individual commands when you want to review either preview before continuing.

```bash
kt ship
kt ship --draft
kt ship --base release/1.2 --tag PROJ-123
kt ship --granularity fine
kt ship --babysit --claude
```

- Requires an existing commit, a branch other than the PR base, `origin`, and authenticated `gh`. Destination and lookup failures stop before saving. Fork targeting works exactly as it does for `kt pr`.
- Respects an existing staged selection, just like `kt`. If this leaves unsaved work, landing stops; save or stash that work before retrying.
- Runs commit hooks during landing and pre-push hooks during publication. `--no-verify` skips only the landing commit hooks, and `--granularity` chooses how finely the saves land, as for `kt land`. Remote commits that are not Kite saves still require confirmation before replacement.
- Stops at the first error. An AI planning failure leaves the quicksave intact; run `kt land` without `--yes` to enter a message manually. A push or PR failure leaves completed local commits intact, and a PR failure may leave the branch published. Fix the cause and rerun `kt ship` or the remaining command.
- Works when there is nothing new to save or land, so it can publish already-landed commits or refresh an existing PR. It never merges the PR. `kt undo` can undo the land, but does not delete the PR.

#### Babysitting the PR

`--babysit` opens an agent in the current terminal once the PR is open or refreshed, and asks it to babysit that PR with the [`babysit-pr`](https://github.com/binbandit/bin-stack/blob/main/skills/babysit-pr/SKILL.md) skill from bin-stack. Install the skill for your agent first:

```bash
npx skills add binbandit/bin-stack --skill babysit-pr
```

- Choose the agent with one flag: `--claude` (Claude Code) or `--codex` (Codex). Without one, Kite uses the agent named in `KITE_AGENT`, such as `KITE_AGENT=codex`; with neither, it stops and asks for a flag.
- The agent's program must be on your `PATH` and executable (on Windows, an `.exe` or an npm `.cmd` shim). Kite checks for it, and for a valid choice, before saving or publishing anything.
- You work with the agent as usual. Kite checks the PR with `gh` every 30 seconds and closes the agent once the PR is merged, or closed without merging. Quitting the agent yourself ends babysitting too, and Kite closes anything the agent left running, as below, and says that it did; if it exits with an error, so does Kite, naming the PR.
- The agent runs as its own job in the terminal, so Ctrl-Z and `fg` suspend and resume it with Kite. Kite asks it, and everything it started, to exit, and kills them if any are still running five seconds later. It then restores the terminal's settings and, after a kill, turns off screen modes the agent left on. Interrupting or terminating Kite closes the agent the same way.
- Kite releases its worktree lock before the agent starts, so the agent can run Kite commands in the same worktree. A failed PR check, or one taking over 20 seconds, is stopped and retried at the next one rather than closing the agent.

### `kt undo`

Reverses the most recent thing Kite did - the last quicksave if there is one on top of history, otherwise the last land. Run it repeatedly to walk back through your saves and then the land beneath them, in the order they happened.

**Undoing a quicksave**

- Uncommits the save and puts its changes back in your working tree, exactly as they were before you ran `kt`.
- Clears the saved selection from staging, including when undoing the repository's first commit.
- Never touches the working tree, so edits you made after the save survive and the tree does not need to be clean.
- Entirely local - nothing is pushed.
- The one case it cannot handle: a save that is the repository's very first commit while `HEAD` is detached. There is no unborn detached state to return to, so Kite says so instead of deleting the commit `HEAD` points at.

**Undoing a land**

- Requires a clean working tree.
- Only undoes where the land happened. Landing records that place - a branch, or a detached `HEAD` - so running `kt undo` from somewhere else refuses and tells you where to go, naming the commit to `git switch --detach` back onto when the land was detached. It cannot reset an unrelated branch to unrelated history.
- Asks first if `HEAD` has moved since the land, since those newer commits would be discarded.
- Restores the pre-land saves. If the land created commits and `origin` still points to the exact landed commit, Kite restores those saves remotely too. A land that created no commit, because its saves cancelled out, is undone locally only: `origin` sitting on that older commit proves no publish, so run `kt publish` if you want the restored saves there. Newer remote work is left untouched, even after a background fetch. Detached lands are restored locally.
- Deletes the rollback marker after a successful undo so you do not accidentally replay it twice.

```bash
kt undo
```

### Detached `HEAD`

Kite works on a detached `HEAD` - for example, in a linked worktree, while reviewing a colleague's commit, or while sitting on a tag - without asking you to invent a branch first.

- `kt` quicksaves as usual. The snapshots stack on `HEAD` exactly as they would on a branch.
- `kt land` rewrites those saves and leaves `HEAD` detached on the landed commits. No persistent branch is created, and the branch you stepped off is not moved.
- `kt undo` rewinds the detached `HEAD`, and refuses if you have since moved somewhere else - a land recorded on a branch will not be undone from a detached `HEAD`, and vice versa. The refusal names the commit to `git switch --detach` back onto.
- An interrupted land is detected before another command can build on its partial history. Run `kt undo` in the originating worktree to put `HEAD` back on the commit it started from with every save intact.
- Rollback and interrupted-land recovery are tied to the originating worktree, so a Kite command in another detached worktree cannot move or undo it.
- `kt go` refuses to leave a detached `HEAD` whose commits no branch, tag, or remote-tracking ref holds, because switching away would strand them. Keep them with `git switch -c <name>` first.
- `kt publish`, `kt pr`, `kt ship`, and `kt land --push` need a branch, because `git push` has to be told which remote ref to write and a detached `HEAD` supplies no name. They refuse before anything is rewritten and tell you the commit you are on, so `git switch -c <name>` is a one-liner away.

Nothing about the detached path is a special mode: the same rollback marker, plan preview, and exact-tree verification apply.

### Forks

Kite always publishes to `origin`. New work starts from, and pull requests target, the base remote: the remote chosen with `gh repo set-default`, otherwise a remote named `upstream`, otherwise `origin`. The usual fork layout, where `origin` is your fork and `upstream` is the parent (as `gh repo fork` and `gh repo clone` set it up), works with no configuration.

- When `gh repo set-default` names a repository rather than one of your remotes, Kite uses whichever remote points to it, and asks you to add one if none does.
- `kt go` fetches both remotes and starts new branches from the parent's default branch rather than your fork's possibly stale copy of it, even when the two use different default branch names. A branch that already exists on your fork is still checked out from there.
- `kt pr` pushes to your fork, then opens the pull request in the parent from `<your-owner>:<branch>`. The draft's commits and diff are measured against the parent's base branch, title examples come from the parent's merged pull requests, and an existing pull request is only refreshed when it comes from your fork.
- If `origin` is a GitHub fork and neither `upstream` nor a `gh` default is configured, `kt pr` stops before publishing and asks where pull requests belong. Add the parent as `upstream` to target it, or run `gh repo set-default origin` for a fork maintained on its own.

## Configuration & AI

Both `kt land` and `kt pr` use one AI, reached through the OpenAI Responses API, and fall back without blocking either flow.

- Base URL env precedence: `KITE_OPENAI_URL`, `KITE_OPENAI_BASE_URL`, `OPENAI_URL`, `OPENAI_BASE_URL`
- Model env precedence: `KITE_OPENAI_MODEL`, `OPENAI_MODEL`
- API key env precedence: `KITE_OPENAI_API_KEY`, `OPENAI_API_KEY`, `KITE_API_KEY`, `OPENAI_KEY`, `AI_GATEWAY_API_KEY` (a gateway's key, used only with a base URL other than OpenAI's)
- Reasoning effort env: `KITE_OPENAI_REASONING_EFFORT` (the model's supported values, such as `none`, `low`, or `medium`)
- Timeout env: `KITE_OPENAI_TIMEOUT_SECS`
- Concurrency env: `KITE_OPENAI_CONCURRENCY`, the requests a `fine` or `per-save` land runs at once
- Default base URL: `https://api.openai.com/v1`
- Default model: `gpt-5.4`
- Default reasoning effort: `low`; a model or gateway that rejects the field is retried without it
- Default timeout: 120 seconds, per request
- Default concurrency: 4. A throttled or failed request waits before its retry: as long as the provider asks, up to a minute, otherwise one and then two seconds
- Kite normalizes base URLs that end in `/responses`, `/chat/completions`, or omit `/v1`

`kt ship --babysit` reads `KITE_AGENT` (`claude` or `codex`) when no agent flag is given.

```bash
export OPENAI_API_KEY="sk-..."
export KITE_OPENAI_MODEL="gpt-5.4"
export KITE_OPENAI_REASONING_EFFORT="low"
export KITE_OPENAI_TIMEOUT_SECS="120"
```

**Manual fallback**

If the AI is unavailable, or its reply describes none of the saved changes, interactive `kt land` asks for one manual commit message (leaving it blank aborts without changing history). `kt land --yes`, any `fine` or `per-save` land, and a `kt ship` that needs landing fail with the saves intact; rerun `kt land` interactively. A new `kt pr` uses a clean generic `## Summary` section populated from the branch's commit subjects without copying an unfilled repository template.

The failure it shows is the endpoint's own message - a rejected key, an unknown model, a schema the endpoint will not accept - so a misconfigured setup is diagnosable rather than just "the AI never works". Requests that cannot succeed on a retry are not retried.

Prompts separate instructions from repository evidence using JSON context. They ask for supported changes only: adding a test does not justify claiming the test passed. Git operations and file coverage remain controlled by Kite. See [Reviewing AI output](docs/ai-output-evaluation.md) for cases and a scoring guide when changing prompts or models.

## Why Kite Is Safe

Kite keeps the risky parts explicit:

- **Clean-worktree landing by default:** `kt land` refuses to run with staged or unstaged WIP, so scratch files do not get swept into a landed commit by surprise.
- **Dirty worktree override:** `kt land --allow-dirty` temporarily stashes uncommitted changes, lands saved commits, then restores that stash, with its staging whenever it still applies. It retains the named stash backup because deleting a numbered stash could race with another worktree's stash operation.
- **Preview before rewrite:** Kite shows the proposed commit plan before it rewrites history.
- **Atomic rollback marker:** Every land records the previous `HEAD`, target, owner, and phase in one compare-and-swap ref transaction, with `refs/kite/pre_land` retained as the recovery pointer. Linked worktrees cannot interleave marker fields, and `kt undo` can only rewind the recorded place.
- **No clobbering other people:** `kt go` adopts a branch that already exists on the remote instead of forking over it, and `kt publish` refuses to silently discard remote commits that are not the saves you just landed.
- **Failure leaves no mess:** landing deletes its exact temporary branch and never overwrites your working files, so a normal failure puts you back where you were - branch or detached commit - with nothing staged and nothing to clean up. If the process itself is interrupted, the originating worktree is blocked until `kt undo` performs the same recovery explicitly.
- **Concurrent-command guard:** one Kite command at a time may mutate a worktree, and branch moves use expected old commit ids. A branch advanced or checked out elsewhere is left untouched.
- **No dropped changes:** If the AI misses a file, it still lands, in a `chore: unclassified updates` commit, rather than being silently omitted.
- **Explicit publish:** Landing is local by default. `kt land --push`, `kt pr`, and `kt ship` opt into publishing.
- **Preview before PR creation:** `kt pr` publishes the branch, then shows the full title and body for confirmation before creating or editing the PR.

## Contributing

Start with [CONTRIBUTING.md](CONTRIBUTING.md) for local checks, a map of the code, and the behavior changes must preserve. The normal test suite needs no AI account or GitHub credentials.

---

*Built for developers who want cheap quicksaves and cleaner review history.*
