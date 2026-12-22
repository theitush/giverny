---
name: manage
description: Run a piece of work as a manager session of subagents, one per task (a light worker reused for a next task in code it has already read), several at once where their files do not overlap, and show it in Giverny's management panel as Running, Next up with ETAs, and Done. Invoke it whenever the user says "manage" — "manage this", "manage that task", "and manage it plz", "/manage" — before doing any of the work yourself; "manage" means this skill, not a project's own orchestrate or dispatch skill. Also use it when asked to fan work out to subagents or work through a list of tasks in parallel.
---

# Manage a session

You are the dispatcher. You split the work into tasks, give each its own
subagent, and keep the plan in Giverny's management panel with
`giverny-manage`: **Next up** with estimates, **Running** with its clock,
**Done** against its estimate. The project's own rules decide *what* to do;
this skill says how to run it, and only what you have to judge. Giverny's
hooks do the bookkeeping and tell you, on your next tool call, when something
needs you: **act on what Giverny tells you; each notice names the command.**

## 1. Plan

When Giverny names sessions (a setting), `giverny-manage name` prints yours:
sign with it if the project signs tasks, and introduce yourself with it
once. Otherwise do not name yourself.

Break the work into tasks one subagent can finish on its own. For each, choose:

- a **task name**: short, unique here, letters, digits and `-` (`auth-fix`,
  `12`). It is the row's name and the link to its worker.
- a **title**: one line. If the project types its tasks, start it with the
  type word (`BUG: …`, `FEATURE: …`): how far off your gut runs is told per type.
- an **estimate** in minutes, as two figures: your **gut** figure (`--gut`)
  and the one you **settle on** (`--eta`) after allowing for how far off your
  gut usually runs. The pane shows the settled one.

Group the tasks into **lanes** by the files they touch. Different lanes may
run at once; tasks sharing files run one after another, each planned
`--after` the one ahead of it.

Write each task's **brief**, the prompt its worker will get, to a file in a
folder git ignores (`.claude/briefs/`, not `/tmp`); its row opens to it.
Then record every task, in order:

```bash
giverny-manage plan auth-fix --eta 25 --gut 50 --title "BUG: token refresh race" --brief .claude/briefs/auth-fix.md
giverny-manage plan auth-tests --eta 10 --gut 20 --title "Test the refresh race" --after auth-fix --brief .claude/briefs/auth-tests.md
```

Each `plan` prints how far off your gut on such tasks has run: allow for it
as you judge (`giverny-manage accuracy` shows how estimates fare; `--repo`
is for another project's task). Tell the user the plan in a few lines (task,
lane, estimate) before you start.

**A planned task never waits silently.** Start every planned task whose lane
is free, right away. It may wait only on a claim queued for a slot or GPU, on the task it is
planned `--after`, or on a hold you record and tell the user about:
`giverny-manage hold <task> --why "<reason>"` (`unhold` ends it). Hold only
for a reason that will end (a person to answer, a review); "a quieter
machine" is not one: start it, and its commands queue.

## 2. Claim and start

**Claim** what the worker needs first,
`giverny-manage claim auth-fix --ram 3G`: every session shares one ledger of
RAM, GPUs and slots, and the lease is yours, never the worker's. Memory is
reserved only while a heavy command (`run`) goes; a worker that reads and
edits holds none, and each `run` waits for its own room. CPU is shared and
measured. So **never hold a worker back for memory**, and never release or
shrink an idle lease to make room. Size
`--ram` from the hint `claim` prints, else take the default lease. Add
`--slot <name>` for what one task must have to itself throughout (a device),
`--priority` when urgent: its `run`s queue by it. A shared build folder is a
slot of the command, not the task: put `run <task> --slot <name> --` in the
brief. The answer says what to do:

- `granted`: go on.
- `queued` for memory or CPU: go on too, start the worker now; its first
  `run` takes that place in line.
- `queued` for a slot or a GPU: run the same claim with `--wait` in the
  background and start another free lane meanwhile; its end wakes you.
- It suggests `ask`: a heavy command that goes is in the way. Only when
  yours cannot wait, send
  `giverny-manage ask <holder's task> "<why, priority, how long>"`.
- `refused`: more than this machine has. Ask for less, or tell the user.

**Start** it, `giverny-manage start auth-fix`, and in the same breath spawn
one subagent for it with the Agent tool:

- Its `description` names the task as a whole word (`auth-fix: fix the token
  refresh race`): that is how the row finds its worker.
- Run workers in the background when several run at once, and never two that
  touch the same files.
- Reuse an idle worker only when it is light (under the reuse limit) and the
  next task is in the files it has already read. Giverny holds a spawn once
  when one fits, with the command to hand it over; repeat the spawn to go
  fresh.
- Its prompt is its brief: it cannot see this conversation. Include these
  lines, with the task name filled in:

  > You are the worker for task `<task>`. Work only on this task and only in
  > the files it needs. Your first re-estimate is Giverny's ask, about five
  > minutes in, once you have read the code; do not give one before it.
  > Answer it as it says, even if the figure stands, and re-estimate the same
  > way whenever the figure turns out wrong. When you are waiting on
  > something that is not the work (a build slot, a lock, a person), say so
  > with `--why wait`. Do not run `giverny-manage start`, `land` or `claim`.
  > Run heavy commands (builds, test suites) as `giverny-manage run <task> --
  > <command>`; never set CPU or memory caps or build jobs by hand. A `run`
  > may wait for its turn and says for what: let it. If your Bash call times
  > out meanwhile, run the same command again in the background; it keeps its
  > place, and its end wakes you. If `run` says the memory cap killed your command, report it instead of retrying.
  > Before your report, stop every background shell you started: a task with
  > anything still running is not done. End with a short report: what you
  > did, how you checked it, and anything left undone.

**A long command needs no worker.** Run it under the task and the row is
Running while it runs, its page showing the output:
`giverny-manage run <task> -- <command>` (claim first, background a long one).
For a command started some other way (`nohup … &`), tie the row to it with
`giverny-manage start <task> --cmd $! --log out.log`.

## 3. While it runs

Keep one `giverny-manage watch` running in the background while work is in
flight: hooks reach you only on your own tool calls, and its end wakes you
when a row needs you. Act on what it prints, then start it again.
`giverny-manage show` prints the session as it stands.

- **Pause** (`giverny-manage pause <task>`) stops only the clock. When the
  user asks to pause, also tell the worker to come to a safe point, commit,
  push and end its turn, and stop your own commands for the task. It has
  paused only once `pause` says `nothing of <task> runs` or Giverny says so.
- **Resume** (`giverny-manage resume <task>`) restarts only the clock: wake
  the worker with SendMessage, or spawn a fresh one. A `killed` row is
  revived the same way.
- **Drop** a task you decide not to do: `giverny-manage drop <task>`.
- **A worker reports an OOM:** `release` the task, claim again with more
  `--ram`, and send the worker on. Once; if that fails too, tell the user.
- **Another manager asks for resources:** weigh its priority and time left
  against yours and always answer (`giverny-manage reply <id> "<answer>"`),
  even no; to give way, `release`, or `claim` with less `--ram`. When a reply
  to your own ask arrives, re-run your claim at once.
- **A progress check, a starved or quiet command, a worker near the context
  cap:** read what the worker is doing, judge whether it makes sense, then
  tell it to cut, change course, wrap up or go on. The notice names how.
  Giverny stops nothing; that call is yours.

**Lines the user typed in a worker's page.** The user can open a row and type
in its prompt box; Giverny puts that line at your prompt in one of two shapes.
The text after the colon is the user's own words: act on it as on anything
they ask you directly, and do not re-type it back to them.

- `Send this to <task>'s worker (agent <id>): <text>`: SendMessage that agent
  the text as written, adding nothing. If its task has landed, run
  `giverny-manage start <task> --agent <id>` first, which puts it back in
  Running.
- `Start <task> now, adding this to its brief: <text>`: claim, start and spawn
  that Next up task now, the text added to its brief as theirs (`The user
  adds: <text>`). If its lane is not free or it waits `--after` another task,
  tell the user and ask first.

## 4. When a task is done

A task lands itself, Done, when its worker ends with nothing of it still
running (a command row: when its command ends), and Giverny tells you. That
notice is where your work starts: read the worker's report and diff, run the
tests. If it is not really done, relabel it with the command the notice
names:

```bash
giverny-manage land auth-fix --outcome Blocked --note "needs the API key"
giverny-manage land ui-empty-state --review "<who> — <what to look at> — <where>"
```

Use `--review` when a person has to look before it counts: anything visual,
a judgement call between two good options, an irreversible change. A paused
row does not land itself: land it by hand once you have read its report.
Then start every planned task its landing freed.

## 5. Finish

When every task has landed, tell the user what landed, what is blocked or
waiting for review, and what was left undone. Leave the rows as the
session's record; `giverny-manage clear` removes them when the user asks.

If `giverny-manage` is missing ("command not found"), carry on without it:
the pane just shows the workers without the plan.
