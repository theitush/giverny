# giverny

This is `theitush/giverny`, Ita's fork of **`y0av/giverny`** — a Rust/eframe terminal workspace for Claude Code (terminal engine, workspace model, Claude Code state, the app shell; `CONTRIBUTING.md` says where each lives, `docs/architecture.md` why). This file is thin on purpose: it grows a line at a time, when something proves worth writing down.

**Upstream is y0av's.** A PR to `y0av/giverny` is opened only on Ita's explicit go, and every PR branch passes upstream's gate first: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`. **That full gate runs only there**, on the PR branch before the PR: it is slow and heavy. While working, and before merging a task branch into `agents-pane`, run `cargo fmt --all` and clippy and tests for just the crates you changed (`-p giverny-claude`, `-p giverny-term`, …). Upstream's CI is upstream's; Actions are **disabled on this fork** so `ci.yml` and `release.yml` never run here — never enable them, and add no workflow of ours but `mirror-sync.yml`.

**Our scaffolding never reaches upstream.** This fork's `main` is `upstream/main` plus coo scaffolding only (`CLAUDE.md`, `.claude/`, `.github/workflows/mirror-sync.yml`) and the README's "manager fork" top section with its demo (`assets/agents-pane-demo.*`, giverny#537; a PR carries neither); bring upstream in with `git merge upstream/main`. Code work goes on a branch cut from **`upstream/main`**, never from `main`, checked out as a worktree under `.claude/worktrees/` so this checkout (and this file) stays put: `git fetch upstream && git worktree add .claude/worktrees/<b> -b <b> upstream/main`. Before any PR, `git diff --name-only upstream/main...<b>` must list none of those paths.

**Toolchain lives in the repo, not in `~`.** No Rust on the machine, so a user-local rustup sits in the untracked, excluded `.toolchain/`: `export RUSTUP_HOME=$PWD/.toolchain/rustup CARGO_HOME=$PWD/.toolchain/cargo PATH=$PWD/.toolchain/cargo/bin:$PATH` from the repo root. A release build peaks at ~1.5 GB RSS; run it on its row, `giverny-manage run <task> -- cargo build --release`, which caps it and shows its CPU there. Never wrap a command given to `run` in a `systemd-run` of its own: that puts it beside the row, which then reads 0 cpu (giverny#559). Only a build on no row gets its own cap (`systemd-run --user --scope --slice-inherit -p MemoryMax=10G -p MemorySwapMax=0 -p CPUQuota=400% -- cargo build --release`; without `--slice-inherit` the scope leaves Giverny's capped slice, giverny#556).

**Worker worktrees share one build folder.** Each private `target/` was 12–13 GB and started cold (20–30 min), so every worktree but integ builds into the excluded `.claude/target-shared/` with lean debug info: `export CARGO_TARGET_DIR=/home/ita/giverny/.claude/target-shared CARGO_PROFILE_DEV_DEBUG=line-tables-only` on top of the toolchain exports — env only, never `Cargo.toml`, which is upstream's. **Build there only through `/home/ita/giverny/.claude/bin/cargo-shared`** (same arguments as `cargo`), never plain `cargo`: a workspace crate's artifact name ignores the worktree, so plain cargo silently links whichever worktree built last (giverny#171). Under a task, call it as `giverny-manage run <task> --slot cargo:/home/ita/giverny/.claude/target-shared -- /home/ita/giverny/.claude/bin/cargo-shared <args>`: the slot goes on `run`, never on `claim`, so a build waiting for the folder reserves no memory (giverny#589). The wrapper locks the folder (the one-build-at-a-time queue) and, after another worktree's build, rebuilds this one's crates (~70 s at 3 cores). Copy a binary out with `--then '<cmd>'` so nothing overwrites it first. **integ is the exception and keeps its own `target/`:** Ita's running Giverny and `~/.claude/settings.json` point at `integ/target/release/giverny`, and that path must not move (giverny#148).

**Giverny suggests, managers decide.** Nothing in `giverny-manage`, the hooks or the pane kills, stops, pauses or overrides a process or a worker on its own: it notices, tells the manager in its context, and names the command to run; the manager decides and runs it (Ita, 2026-10-19: "managers decide and giveryn suggest. that should be a rule"). The memory cap (#262) is the only hard floor. A design that acts by itself is the wrong design, however handy. That rule is about processes and workers, not Giverny's own commands: Giverny can and should say which of its own actions are allowed when, e.g. `land` refuses a task with anything still running, with no override, since running means not done (Ita, 2026-10-21, giverny#478).

**The native Windows `giverny.exe` is cross-built from WSL** with `/home/ita/giverny/.claude/bin/build-win` (in the worktree to build; `--install` swaps it into `%LOCALAPPDATA%\Giverny\bin`, keeping only the running one as `giverny.exe.old`): Rust's `x86_64-pc-windows-gnu` target linked by zig through cargo-zigbuild, all in `.toolchain/`, with the icons relinked from a `zig rc` `.res` (giverny#239). Since 2026-12-06 it is Ita's daily Giverny, manager and panel included, with Claude in WSL tabs, so a finished Windows fix is installed right away.

## Tasks

*Generated from `coo/templates/CLAUDE-tasks.md` and overwritten whenever it changes — put this repo's own rules above this heading.*

This repo's tasks are its GitHub issues: **"task 5" means issue #5 here.** Each is also an item on Project #2 `COO` (https://coo-board.pages.dev), whose columns hold `Status` (backlog / Queued / In Progress / Blocked / Review / Done / Cancelled), `Priority` (ASAP / high / medium / low), `Worker` (ita / fable / opus / sonnet / haiku) and `Due`. Look a task up when one is named; don't read the queue at startup.

**Issues go over REST, never `gh issue`** (that is GraphQL, a shared budget that runs out). **Columns go only through `/home/ita/coo/tools/board`** — never `gh project`, and never a retry loop; it queues what it cannot send. Running it is the one thing you may do outside this directory.

```bash
gh api repos/theitush/giverny/issues/<n> -q .body                                     # read one
gh api "repos/theitush/giverny/issues?state=open&per_page=100" -q '.[] | select(.pull_request == null) | "#\(.number) \(.title)"'
gh api repos/theitush/giverny/issues -X POST -f title="..." -F body=@file -q .number   # file one
/home/ita/coo/tools/board add giverny $n;  /home/ita/coo/tools/board set giverny $n Status "In Progress"   # or Priority high, Worker opus, Due 2026-09-05
```

**Titles start with their type:** `BUG:` behaves wrong (wrong docs and hurtful slowness too) · `FEATURE:` new or visibly changed capability · `RESEARCH:` a question answered by measuring · `RUN:` existing machinery executed · `CLEANUP:` no behaviour change · `DECIDE:` a call only a person can make (`Worker: ita`). An area tag follows the type: `BUG: backtest(#61): …`.

**The body**, in order: an optional one-line `**Review:**`, the `**Agent:**` line, the **Ask**, the details, and at the end `---` + `**Result**`.

**Work starts from a task.** Ita names an issue — that is the task. He asks for something with no issue — file one first: his words byte for byte in an Ask block (`**Ask** — Ita, <date>, \`<transcript path>\`:` then `> …`, typos and all), a few lines of what they mean, then add it and set In Progress before starting. An issue nobody asked for says so: `**Ask** — none; filed by <name> while working giverny#12.` If his ask carries an open question, settle it with him before filing. A question, a read or a five-minute look is not a task. **Everything else you file goes to `backlog`**, with an honest `Priority`; `Queued` is a promotion only a person or triage makes — if something can't wait, say so instead.

**Working one:**
1. Read it. `Worker: ita` is his — don't do it, don't close it.
2. Sign and set In Progress, before any work: pick a one-word first name and run `/home/ita/coo/tools/sign giverny $n Pike` (a surname is drawn: Pike Vance; revived, pass both words). No `tools/sign` (cloud run): write `**Agent:** <name> · <hostname> · in \`<pwd>\` · no resumable session` at the top of the body by hand.
3. Do the work; commit and push (below).
4. Finish — write the result signed with your full name, close, set Done:
   ```bash
   { gh api repos/theitush/giverny/issues/$n -q .body; printf '\n---\n**Result**\n\n%s\n' "<what, how verified> — Pike Vance"; } > /tmp/task-$n.md
   gh api -X PATCH repos/theitush/giverny/issues/$n -F body=@/tmp/task-$n.md -f state=closed
   /home/ita/coo/tools/board set giverny $n Status Done
   ```
   Cancelled: add `-f state_reason=not_planned`, `Status Cancelled`. Blocked: `Status Blocked`, blocker in the body, issue left open.

**Review, not Done,** when finished work needs a person's eye — anything visual, a judgement call, an outward-facing or irreversible change. Status `Review`, issue stays open, and only the reviewer closes it. The body's first line is **one line** — `**Review:** ita — <what exactly> <where: URL, branch + command, file:line>`. Commits say `Refs #n`, never `Closes`/`Fixes`, which would close it. Mere doubt is not Review: it is Done with the doubt in the result, or Blocked.

**Leftovers go in your report, not on the board.** A skipped step, an unrun check, an uncovered case, something you noticed on the way — write it in the result and say it in your final report to whoever sent you (your manager, or Ita); they decide what happens to it. An issue is only for what must outlive the session: a real bug nobody is fixing now, a call only Ita can make (`DECIDE:`), work too big for this session. The result names those: `Left over: #40 (…)`. Filing every leftover took the board from 946 items to 2,504 in four weeks, and Ita now works from the managers, not the board (coo#241).

**Another repo's work is handed off, not taken:** say it in one line in your report; if it must outlive the session, file it in that repo over REST and `tools/board add` it at `backlog`. Then get back to your task. Never write into another repo's tree; read it there or in `coo/mirror/<name>/`.

**Stay focused.** An unrelated finding is a line in your report, then straight back; only one that must outlive the session becomes a `backlog` issue of three to five lines (where, symptom, hunch, done-when). Related is not a detour — if the task can't be finished correctly without it, it is the task. Write only inside this repo's directory (or your session scratchpad).

**Git.** Never end with unpushed work: complete and verified → trunk; incomplete or risky → branch `task-<n>-<slug>`, pushed, with `In flight on branch …` written into the issue. The tree is shared, so **you hold what you dirty and touch nothing dirty that is not yours**: check `git status --short -- <path>` when you reach for a file; if it is held, use a new file or ask — never guess. Commit by path (`git add <files>`, never `-A`/`-a`); never `stash`, `reset`, `restore`, `clean`, `pull --rebase`/`--autostash`, or a branch switch over others' files. Plain `git pull` is safe.

**No GitHub Actions.** Never add a workflow; `mirror-sync.yml` (plus a real deploy) is the whole list, and more is Ita's call in advance. Automatic checks are a tracked `pre-commit` hook on `core.hooksPath`.

**The org.** Nine repos, all Ita's, one machine, one board: `WeatherBaseline` (`~/HowHotWasIt`, ERA5 baselines + public site), `inbar` (`~/Inbar`, trading research), `lead-machine` (`~/leadgen`, outreach pipeline + cockpit), `planets` (`~/planets`, astronomical poster editor), `yajna` (`~/yajna`, journal app), `giverny` (`~/giverny`, fork of the Giverny terminal), `ToLaD` (`~/ToLaD`, tree-of-life visualiser + mammal data pipeline), `poly` (`~/poly`, Polymarket trading tool), `coo` (`~/coo`). The COO owns what is shared — the board, this section, `coo/mirror/`, `coo/STATUS.md` — and is the one that dispatches work into other repos, so cross-repo work goes to it.

`giverny:manage` (the Giverny plugin's skill — what Ita means by "manage") is how a queue pass runs; it is not needed to work one task.
