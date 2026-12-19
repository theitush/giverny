//! The `giverny` Claude Code plugin: the manager the management panel needs,
//! carried inside the binary.
//!
//! The pane shows Running, Next up with ETAs and Done when a managing
//! session writes a feed; `giverny manage` writes it, and this plugin's
//! `manage` skill (`/giverny:manage`) tells Claude how to run a manager session
//! with it. Nothing outside Giverny is needed: no separate skill, no GitHub.
//!
//! How it reaches Claude Code, measured on 2.1.283:
//! - The plugin lives in a local **directory marketplace** under Giverny's
//!   own config dir. Two keys in an account's `settings.json` —
//!   `extraKnownMarketplaces.giverny` (a `directory` source) and
//!   `enabledPlugins["giverny@giverny"]` — are all Claude Code needs; no
//!   `claude plugin install`, no network.
//! - A directory source is loaded straight from the directory at session
//!   start, not from a cache, so the files this binary writes are what the
//!   next session runs. The plugin's version is the binary's.
//! - Its `bin/` is on the Bash tool's `PATH`, so its launchers work in any
//!   session and in its subagents without Giverny on `PATH`:
//!   `giverny-manage` (the manage skill's), `giverny-eta`
//!   (any subagent's ETA) and `giverny-hook` (the hook's).
//! - It coexists with a project's own `/manage` skill: plugin skills are
//!   namespaced. Its one command, `/giverny:clear-done`, runs
//!   `giverny-manage clear-done` to clear the management panel's Done rows.
//! - Removing the keys unloads it; a missing directory makes Claude Code skip
//!   it silently.
//!
//! - `hooks/hooks.json` carries a `PostToolUse` hook running `giverny-hook`
//!   ([`crate::plugin_hook`]): a dispatcher that just started a worker with
//!   no estimate is asked for one, and five minutes into its work the worker
//!   is asked, once, to correct it, so every subagent gets an ETA. Any other
//!   call costs a few `stat`s. The same launcher runs as a `PreToolUse` hook
//!   on Bash: a command that would leave its tab's resource cap
//!   (`systemd-run`, `systemctl --user set-property`, a write into
//!   `/sys/fs/cgroup`, …) runs with a reminder, once per kind a session
//!   ([`crate::bash_guard`], giverny#271), and one
//!   that reaches into another session's processes, run scopes or
//!   worktrees, and on Edit/Write an edit in such a worktree, is refused
//!   ([`crate::reach_guard`], giverny#415). Before a subagent's
//!   `SubagentHandback` it holds a task worker's report back once while
//!   background shells of its own still run ([`crate::plugin_hook::handback`],
//!   giverny#478). And with the
//!   skill in, it runs as a `UserPromptSubmit` hook: a prompt that asks to
//!   manage ("manage that task") gets context telling Claude to invoke
//!   `giverny:manage` first, since a skill picked only by its description
//!   loses to "manage" read as a plain verb ([`crate::manage_trigger`]).
//!   With the skill in it is a `PreToolUse` hook on the `Agent` tool too: a
//!   session that is no manager, starting a subagent that looks like task
//!   work, is told once that the skill is there ([`crate::manage_hint`],
//!   giverny#358).
//!
//! - It runs as a `SessionStart` hook as well: with
//!   `management_panel.ask_names` on (off by default, giverny#343), a
//!   session in a Giverny tab is named right there, before its first turn:
//!   the hook draws a name, records it and tells the session
//!   ([`crate::names`], giverny#364, giverny#401). The hook is there with
//!   the switch off too, and reads `<feeds>/names/on` itself: Claude Code
//!   reads `hooks.json` only when a claude starts (or on `/reload-plugins`),
//!   so a hook added when the switch goes on would never reach the sessions
//!   already running, not even at their `/clear` (giverny#356, measured on
//!   2.1.296).
//!
//! - And as a `SubagentStop` hook: a subagent finishing with a background
//!   shell or monitor of its own still running is asked, once, whether it
//!   should keep running after it reports, and its parent session told of
//!   what it kept ([`crate::leftovers`], giverny#370). By the same rule it
//!   reaches only sessions started after the update that wrote it.
//! - And as a `Stop` hook: a session's turn ending with a background shell
//!   of its own that its timeout moved there, or that has gone quiet, is
//!   asked about once per command ([`crate::strays`], giverny#450).
//!
//! - `hooks/hooks.json` also names a hooks module, `hooks/open.tsx`
//!   ([`crate::view_ask`], giverny#525): a click on a management-panel row
//!   opens that worker's view through it, by agent id, now that Claude
//!   Code's agent list names a busy worker by a summary of what it does.
//!   Like the hooks, it reaches only claudes started after it was written.
//!
//! The skill is its own switch (`management_panel.manage_skill`, on by
//! default): off, the plugin is written without `skills/` and without its
//! prompt hook, so the tool hooks, the launchers and `/giverny:clear-done`
//! the pane needs stay, and only the skill goes — from every account at once, since they all load this
//! one directory.
//!
//! - A plugin cannot grant permissions: of a plugin's own `settings.json`
//!   Claude Code keeps only `agent` and `subagentStatusLine`, and a skill's
//!   `allowed-tools` lasts one turn of the session that ran the skill — never
//!   a worker's. So the account's `settings.json` carries [`ALLOW_RULES`] in
//!   `permissions.allow` beside the two keys, or a worker's `eta`, `run` and
//!   `claim` each stop on a permission prompt (giverny#263).
//!
//! The settings keys follow the house rules the other management-panel key does:
//! written only with `claude.management_panel` on, never over a
//! marketplace called `giverny` that is not ours, removed when the setting
//! goes off and on uninstall, and a no-op writes nothing.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const MARKETPLACE: &str = "giverny";
pub const PLUGIN: &str = "giverny";
pub const PLUGIN_ID: &str = "giverny@giverny";
/// The Bash permission rules that let every session run the plugin's
/// launchers, and the subcommand they wrap, without asking.
///
/// Claude Code splits a command at `&&`, `;` and `|` and matches each part on
/// its own, and its read-only commands (`cd` within the project, `tail`,
/// `grep`, …) need no rule; so `cd <worktree> && giverny-manage run …` and
/// `giverny-manage eta … 2>&1 | tail -3` pass on the first rule alone.
/// `giverny-hook` runs as a hook, not through Bash, and needs none.
pub const ALLOW_RULES: &[&str] = &[
    "Bash(giverny-manage:*)",
    "Bash(giverny-eta:*)",
    "Bash(giverny manage:*)",
];

/// The marketplace directory's name under Giverny's config base.
pub const DIR_NAME: &str = "claude-plugin";
/// The plugin's version: the binary's.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const SKILL: &str = include_str!("../plugin/skills/manage/SKILL.md");
/// `/giverny:clear-done`: the management panel's Done rows, cleared.
const CLEAR_DONE: &str = include_str!("../plugin/commands/clear-done.md");

/// Where the marketplace lives: `<giverny config base>/claude-plugin`.
pub fn marketplace_dir(base: &Path) -> PathBuf {
    base.join(DIR_NAME)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A `bin/` launcher: runs `<the binary that wrote it> <sub>`. `exes` are
/// shell words ([`exe_candidates`]), tried in order.
fn wrapper(exes: &[String], sub: &str) -> String {
    let list = exes;
    format!(
        "#!/bin/sh\n\
         # Written by Giverny {VERSION}; rewritten each time it starts with the\n\
         # management panel on. Runs `giverny {sub}`: see `giverny {sub} --help`.\n\
         for g in {list}; do\n  \
           if [ -x \"$g\" ]; then exec \"$g\" {sub} \"$@\"; fi\n\
         done\n\
         if command -v giverny >/dev/null 2>&1; then exec giverny {sub} \"$@\"; fi\n\
         echo \"$0: the Giverny that wrote it is gone\" >&2\n\
         exit 127\n",
        list = list.join(" ")
    )
}

/// `hooks/hooks.json`: a `PostToolUse` hook, `giverny-hook`, which asks a
/// dispatcher for the estimate of a worker it just started, and a worker
/// five minutes in to correct it; on a manager's own calls it delivers
/// the session's `ask`/`reply` messages and renews its resource leases;
/// quiet and exit 0 whatever happens. The same launcher is a `PreToolUse`
/// hook on Bash, which refuses a command that would leave its tab's
/// resource cap ([`crate::bash_guard`]) — and on Bash and the editing tools
/// one that would reach into another session's processes, scopes or
/// worktrees ([`crate::reach_guard`], giverny#415) — and, with the manage skill in
/// (`skill`), a `UserPromptSubmit` hook that sends a prompt asking to manage
/// to that skill ([`crate::manage_trigger`]) and a `PreToolUse` hook on the
/// `Agent` tool (`Task` in older Claude Code) that nudges a session toward
/// the skill when a subagent it starts looks like task work
/// ([`crate::manage_hint`], giverny#358), also run on `SendMessage`, to hold
/// new work for a heavy worker once ([`crate::send_hold`], giverny#584).
/// With the skill off all go: they would point at a skill that is not there.
///
/// The same launcher is a `SessionStart` hook too, on every source (startup,
/// resume, clear, compact): with `management_panel.ask_names` on
/// (giverny#343), a Giverny tab's session is given a name and told it, or
/// told the name it has ([`crate::names`]). It is registered whatever the switch
/// says, which the hook reads as it runs: Claude Code loads `hooks.json` once
/// per process, so a hook written only with the switch on misses every
/// session started before it went on (giverny#356). Off, it costs a `stat`.
///
/// And it is a `SubagentStop` hook: a subagent finishing with a background
/// command of its own still running is asked, once, whether it should keep
/// running, and its parent told if it does ([`crate::leftovers`],
/// giverny#370). And a `Stop` hook: a session's turn ending with a
/// background shell of its own that its timeout moved there, or that has
/// gone quiet, is held once per command with a question
/// ([`crate::strays`], giverny#450). The `Stop` hook and a `SessionEnd`
/// hook also keep a named session's `/resume` row its name and its text
/// ([`crate::names::keep_title`], giverny#496). Like any hook here it reaches only
/// sessions started after the `hooks.json` that names it was written.
/// The tools the `PreToolUse` guard sees: Bash, for the cap
/// ([`crate::bash_guard`]) and for reaching into another session's work,
/// `Monitor`, whose command is a row of the panel as a Bash call's is
/// ([`crate::calls`], giverny#583),
/// and the editing tools, for its worktrees ([`crate::reach_guard`],
/// giverny#415), and a subagent's report tool, held back once while a task
/// worker's own background shells still run
/// ([`crate::plugin_hook::handback`], giverny#478).
pub const PRE_MATCHER: &str = "Bash|Monitor|Edit|Write|MultiEdit|NotebookEdit|SubagentHandback";

/// The tools it sees only with the manage skill in: a subagent's spawn
/// (`Task` in older Claude Code; [`crate::manage_hint`],
/// [`crate::reuse_hint`]) and a message to one ([`crate::send_hold`],
/// giverny#584).
pub const SKILL_MATCHER: &str = "Agent|Task|SendMessage";

/// The hooks module `hooks.json` names, beside it: [`crate::view_ask::MODULE`].
pub const OPEN_MODULE: &str = "open.tsx";

fn session_hooks(skill: bool) -> Value {
    let hook = || {
        json!([{
            "type": "command",
            "command": "\"${CLAUDE_PLUGIN_ROOT}/bin/giverny-hook\" 2>/dev/null || true"
        }])
    };
    let mut hooks = json!({
        "PreToolUse": [{ "matcher": PRE_MATCHER, "hooks": hook() }],
        "PostToolUse": [{ "matcher": "*", "hooks": hook() }],
        "SessionStart": [{ "hooks": hook() }],
        "SubagentStop": [{ "hooks": hook() }],
        "Stop": [{ "hooks": hook() }],
        "SessionEnd": [{ "hooks": hook() }]
    });
    if skill {
        hooks["UserPromptSubmit"] = json!([{ "hooks": hook() }]);
        hooks["PreToolUse"] = json!([
            { "matcher": PRE_MATCHER, "hooks": hook() },
            { "matcher": SKILL_MATCHER, "hooks": hook() }
        ]);
    }
    json!({
        "description": "Giverny: ETAs for subagents, manager sessions' upkeep, \
                        Bash commands kept inside their tab's resource cap \
                        and out of other sessions' work, \
                        \"manage this\" sent to the manage skill, \
                        task work pointed at it, \
                        and sessions and subagents asked about commands they leave running, \
                        and a management-panel row's click opened in the worker's view",
        "modules": [format!("./{OPEN_MODULE}")],
        "hooks": hooks
    })
}

/// Every file of the marketplace: (path under the dir, contents, executable).
/// `skill` false leaves the manage skill out. `view_dir` is where the app
/// puts its asks for the hooks module ([`crate::view_ask::dir`]).
pub fn files(exes: &[String], skill: bool, view_dir: &Path) -> Vec<(&'static str, String, bool)> {
    let marketplace = json!({
        "name": MARKETPLACE,
        "owner": { "name": "Giverny" },
        "description": "The Claude Code plugin that ships inside Giverny",
        "plugins": [{
            "name": PLUGIN,
            "source": "./plugins/giverny",
            "description": "Manage subagents and show them in Giverny's management panel",
            "version": VERSION
        }]
    });
    let plugin = json!({
        "name": PLUGIN,
        "version": VERSION,
        "description": "Manage subagents and show them in Giverny's management panel: \
                        Running, Next up with ETAs, Done",
        "author": { "name": "Giverny" }
    });
    let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_default() + "\n";
    let mut out = vec![
        (
            ".claude-plugin/marketplace.json",
            pretty(&marketplace),
            false,
        ),
        (
            "plugins/giverny/.claude-plugin/plugin.json",
            pretty(&plugin),
            false,
        ),
        (
            "plugins/giverny/commands/clear-done.md",
            CLEAR_DONE.to_string(),
            false,
        ),
        (
            "plugins/giverny/bin/giverny-manage",
            wrapper(exes, "manage"),
            true,
        ),
        (
            "plugins/giverny/bin/giverny-eta",
            wrapper(exes, "eta"),
            true,
        ),
        (
            "plugins/giverny/bin/giverny-hook",
            wrapper(exes, "hook"),
            true,
        ),
        (
            "plugins/giverny/hooks/hooks.json",
            pretty(&session_hooks(skill)),
            false,
        ),
        (
            "plugins/giverny/hooks/open.tsx",
            crate::view_ask::module_source(view_dir),
            false,
        ),
    ];
    if skill {
        out.push((SKILL_PATH, SKILL.to_string(), false));
    }
    out
}

/// Whether this build's own, native accounts get the plugin. Its launchers
/// (`bin/giverny-manage`, `bin/giverny-eta`, `bin/giverny-hook`) are
/// `#!/bin/sh` scripts, which native-Windows Claude Code cannot run; there
/// the plugin is named only in WSL accounts ([`offered_for`]), and what an
/// older build wrote into a native one is taken back as the switch's off does.
pub const NATIVE: bool = cfg!(unix);

/// Does one account get the plugin? On Windows a WSL account's answer
/// comes from its distribution, which is asked off the UI thread and may
/// not have answered yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Yes,
    No,
    /// Not known yet: nothing about this account is changed until it is.
    Undecided,
}

/// Does the account whose settings are at `settings_path` get the plugin?
/// Every account on Unix. On Windows only an account inside a WSL
/// distribution that has a Linux Giverny of its own
/// ([`crate::wsl::linux_giverny_now`]): the launchers run that one, since
/// `giverny manage` and the hook read `/proc`, start Linux commands and
/// take the session id Claude Code exports, none of which reach a
/// `giverny.exe` run through interop (giverny#546). A distribution with no
/// Linux Giverny is left without it, as a native account is. Never waits:
/// a distribution not asked yet is [`Offer::Undecided`] while it is asked.
/// `warm`: see [`crate::wsl::linux_giverny_now`].
pub fn offered_for(settings_path: &Path, warm: &[PathBuf]) -> Offer {
    if NATIVE {
        return Offer::Yes;
    }
    let Some((distro, _)) = crate::wsl::split_unc(settings_path) else {
        return Offer::No;
    };
    match crate::wsl::linux_giverny_now(&distro, warm) {
        crate::wsl::Found::Yes(_) => Offer::Yes,
        crate::wsl::Found::No => Offer::No,
        crate::wsl::Found::Undecided => Offer::Undecided,
    }
}

/// What following the switch does to the plugin ([`plan`]).
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Write the marketplace directory.
    pub write_dir: bool,
    /// Remove it: the switch is off.
    pub remove_dir: bool,
    /// Per account, in order: the keys on, off, or left as they are
    /// (`None`, an account not decided yet).
    pub keys: Vec<Option<bool>>,
}

impl Plan {
    /// Is any account still undecided (to be looked at again when its
    /// answer comes)?
    pub fn waiting(&self) -> bool {
        self.keys.iter().any(Option::is_none)
    }
}

/// The plugin's part of following `claude.management_panel` (`enable`):
/// `accounts` is, per account, whether it takes our hooks (the consent) and
/// its [`Offer`]. `native` is [`NATIVE`]. An undecided account is left
/// exactly as it is — keys and the directory they point at — so a working
/// WSL account's settings do not flap on every start while its
/// distribution boots (giverny#546). Off decides for every account.
///
/// The directory goes only with the switch, never because no account takes
/// the plugin now: before a cold WSL answers, the accounts known are the
/// empty Windows fallback or a WSL one whose settings cannot be read, each a
/// plain no. Removing it then left a claude started before it was written
/// back with no plugin for its whole life, `/clear` included: no ETA asks,
/// no manage skill (giverny#582). One no account names does nothing.
pub fn plan(native: bool, enable: bool, accounts: &[(bool, Offer)]) -> Plan {
    let keys: Vec<Option<bool>> = accounts
        .iter()
        .map(|(hooked, offer)| match (enable && *hooked, offer) {
            (false, _) => Some(false),
            (true, Offer::Yes) => Some(true),
            (true, Offer::No) => Some(false),
            (true, Offer::Undecided) => None,
        })
        .collect();
    let write_dir = enable && (native || keys.contains(&Some(true)));
    Plan {
        write_dir,
        remove_dir: !enable,
        keys,
    }
}

/// Where the manage skill sits in the marketplace.
pub const SKILL_PATH: &str = "plugins/giverny/skills/manage/SKILL.md";

/// Where a WSL account's launchers look for Giverny, as a shell word expanded
/// inside the distribution when the launcher runs: the stable link a Linux
/// Giverny points at itself ([`crate::hooks::link_path`] as Linux has it).
/// The launcher's own fallback, `giverny` on `PATH`, comes after it.
pub const LINUX_LINK_WORD: &str = r#""${XDG_CONFIG_HOME:-$HOME/.config}/giverny/bin/giverny""#;

/// The binary as the wrapper should name it, as shell words: this one.
///
/// On Windows the marketplace serves only WSL accounts ([`offered_for`]),
/// whose Claude must run a Linux Giverny inside its own distribution, never
/// this `giverny.exe` through interop: the launchers name that
/// distribution's stable link ([`LINUX_LINK_WORD`]), then fall back to
/// `giverny` on its `PATH` (giverny#546).
pub fn exe_candidates() -> Vec<String> {
    if !NATIVE {
        return vec![LINUX_LINK_WORD.to_string()];
    }
    // The stable link when there is one ([`crate::hooks::link_path`]): the
    // wrapper then stays byte-identical across rebuilds and reinstalls.
    #[cfg(unix)]
    if let Some(link) = crate::hooks::link_path()
        && link.exists()
    {
        return vec![sh_quote(&link.display().to_string())];
    }
    crate::hooks::running_exe()
        .map(|exe| sh_quote(&exe.display().to_string()))
        .into_iter()
        .collect()
}

/// Write the marketplace into `dir`, touching only files whose bytes differ,
/// and removing anything else there (the directory is ours alone). Returns
/// whether anything changed. `skill` false writes the plugin without its
/// manage skill (and so prunes one written before). `view_dir`: see [`files`].
pub fn sync(dir: &Path, exes: &[String], skill: bool, view_dir: &Path) -> std::io::Result<bool> {
    let want = files(exes, skill, view_dir);
    let mut changed = false;
    for (rel, body, exec) in &want {
        let path = dir.join(rel);
        if std::fs::read(&path).is_ok_and(|b| b == body.as_bytes()) {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("giverny-tmp");
        std::fs::write(&tmp, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if *exec { 0o755 } else { 0o644 };
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = exec;
        std::fs::rename(&tmp, &path)?;
        changed = true;
    }
    let keep: Vec<PathBuf> = want.iter().map(|(rel, _, _)| dir.join(rel)).collect();
    changed |= prune(dir, &keep)?;
    Ok(changed)
}

/// Remove every file under `dir` not in `keep`, and directories left empty.
fn prune(dir: &Path, keep: &[PathBuf]) -> std::io::Result<bool> {
    let mut changed = false;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(false);
    };
    for e in entries.flatten() {
        let p = e.path();
        if e.file_type()?.is_dir() {
            changed |= prune(&p, keep)?;
            if std::fs::read_dir(&p)?.next().is_none() {
                std::fs::remove_dir(&p)?;
                changed = true;
            }
        } else if !keep.contains(&p) {
            std::fs::remove_file(&p)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Delete the marketplace directory — only when it is ours (its
/// `marketplace.json` names the `giverny` marketplace).
pub fn remove_dir(dir: &Path) -> std::io::Result<bool> {
    let manifest = dir.join(".claude-plugin/marketplace.json");
    let ours = std::fs::read(&manifest)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v.get("name").and_then(Value::as_str) == Some(MARKETPLACE));
    if !ours {
        return Ok(false);
    }
    std::fs::remove_dir_all(dir)?;
    Ok(true)
}

/// The marketplace path as the account's Claude Code must read it: a WSL
/// account on Windows reads a Windows directory through `/mnt/<drive>`.
pub fn dir_for(settings_path: &Path, dir: &Path) -> String {
    #[cfg(windows)]
    if let Some((distro, _)) = crate::wsl::split_unc(settings_path)
        && let Some(inside) = crate::wsl::to_wsl_path(&distro, dir)
    {
        return inside;
    }
    let _ = settings_path;
    dir.display().to_string()
}

/// Is this `extraKnownMarketplaces` entry (or `known_marketplaces.json`
/// entry) Giverny's: a directory source ending in `giverny/claude-plugin`?
pub(crate) fn is_our_source(entry: &Value) -> bool {
    let src = entry.get("source");
    src.and_then(|s| s.get("source")).and_then(Value::as_str) == Some("directory")
        && src
            .and_then(|s| s.get("path"))
            .and_then(Value::as_str)
            .is_some_and(|p| {
                let p = p.trim_end_matches(['/', '\\']).replace('\\', "/");
                p.ends_with(&format!("giverny/{DIR_NAME}"))
            })
}

/// Is the plugin configured (ours, enabled) in this settings file?
pub fn installed_in(settings_path: &Path) -> bool {
    let Some(root) = std::fs::read(settings_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return false;
    };
    root.get("extraKnownMarketplaces")
        .and_then(|m| m.get(MARKETPLACE))
        .is_some_and(is_our_source)
        && root
            .get("enabledPlugins")
            .and_then(|m| m.get(PLUGIN_ID))
            .and_then(Value::as_bool)
            == Some(true)
}

/// Add or remove the plugin's two keys in one account's `settings.json`.
/// Returns whether the file changed.
///
/// On: `extraKnownMarketplaces.giverny` points at `dir` (refused when a
/// marketplace of that name is someone else's) and `enabledPlugins`
/// gains `giverny@giverny: true` unless the user already set it — a user who
/// ran `claude plugin disable` keeps it disabled. `permissions.allow` gains
/// whichever of [`ALLOW_RULES`] it lacks, at its end; the user's own rules
/// keep their order. Off: both are removed, only
/// when ours, a map we emptied goes with them, and Claude Code's own record
/// of the marketplace (`plugins/known_marketplaces.json`) loses its entry
/// too, as `claude plugin marketplace remove` would; so do our allow rules.
///
/// On, Claude Code's record of our marketplace is pointed at `dir` too when
/// it names another Giverny's: a Giverny that took the keys took that with
/// them, and its stale plugin kept loading (giverny#547).
pub fn set_plugin(settings_path: &Path, dir: &Path, enable: bool) -> anyhow::Result<bool> {
    let changed = set_keys(settings_path, dir, enable)?;
    if let Some(config) = settings_path.parent() {
        let known = config.join("plugins").join("known_marketplaces.json");
        if enable {
            point_known(&known, &dir_for(settings_path, dir));
        } else {
            forget_known(&known);
        }
    }
    Ok(changed)
}

fn set_keys(settings_path: &Path, dir: &Path, enable: bool) -> anyhow::Result<bool> {
    let mut root: Value = match std::fs::read(settings_path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("won't touch unparseable settings: {e}"))?,
        Err(_) if !enable => return Ok(false),
        Err(_) => json!({}),
    };
    // What is there now: a file this would not change is not written.
    let before = root.clone();
    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("settings root is not an object"))?;
    let current = obj
        .get("extraKnownMarketplaces")
        .and_then(|m| m.get(MARKETPLACE))
        .cloned();
    if let Some(entry) = &current
        && !is_our_source(entry)
    {
        anyhow::bail!("a marketplace called `giverny` is already configured — leaving it alone");
    }
    let want = json!({ "source": { "source": "directory", "path": dir_for(settings_path, dir) } });
    set_allow_rules(obj, enable);
    if enable {
        let m = obj
            .entry("extraKnownMarketplaces")
            .or_insert_with(|| json!({}));
        m.as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("extraKnownMarketplaces is not an object"))?
            .insert(MARKETPLACE.into(), want);
        let p = obj.entry("enabledPlugins").or_insert_with(|| json!({}));
        p.as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("enabledPlugins is not an object"))?
            .entry(PLUGIN_ID)
            .or_insert(json!(true));
    } else {
        for (map, key) in [
            ("extraKnownMarketplaces", MARKETPLACE),
            ("enabledPlugins", PLUGIN_ID),
        ] {
            let emptied = obj
                .get_mut(map)
                .and_then(Value::as_object_mut)
                .is_some_and(|m| m.remove(key).is_some() && m.is_empty());
            if emptied {
                obj.remove(map);
            }
        }
    }
    if root == before && settings_path.exists() {
        return Ok(false);
    }
    let backup = settings_path.with_extension("json.giverny-bak");
    if settings_path.exists() && !backup.exists() {
        let _ = std::fs::copy(settings_path, &backup);
    }
    let tmp = settings_path.with_extension("json.tmp");
    if let Some(d) = settings_path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&tmp, serde_json::to_vec_pretty(&root)?)?;
    std::fs::rename(&tmp, settings_path)?;
    Ok(true)
}

/// Append the [`ALLOW_RULES`] `permissions.allow` lacks, or take them out
/// again; every other rule stays where it is. A `permissions` or `allow`
/// that is not the shape Claude Code reads is the user's to fix, and is left
/// alone. Off, an `allow` or `permissions` that only we filled goes too.
fn set_allow_rules(obj: &mut serde_json::Map<String, Value>, enable: bool) {
    if enable {
        let Some(perms) = obj
            .entry("permissions")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        else {
            return;
        };
        let Some(list) = perms
            .entry("allow")
            .or_insert_with(|| json!([]))
            .as_array_mut()
        else {
            return;
        };
        for rule in ALLOW_RULES {
            if !list.iter().any(|v| v.as_str() == Some(rule)) {
                list.push(json!(rule));
            }
        }
        return;
    }
    let Some(perms) = obj.get_mut("permissions").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(list) = perms.get_mut("allow").and_then(Value::as_array_mut) else {
        return;
    };
    let had = list.len();
    list.retain(|v| !v.as_str().is_some_and(|r| ALLOW_RULES.contains(&r)));
    if had == list.len() || !list.is_empty() {
        return;
    }
    perms.remove("allow");
    if perms.is_empty() {
        obj.remove("permissions");
    }
}

/// Point our entry in Claude Code's `known_marketplaces.json` at `path`
/// when it is ours and names another directory. No entry, or one that is
/// someone else's, is left alone: Claude Code adds its own from the keys.
fn point_known(path: &Path, want: &str) {
    let Some(mut root) = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return;
    };
    let Some(entry) = root.get_mut(MARKETPLACE).filter(|e| is_our_source(e)) else {
        return;
    };
    if entry["source"]["path"].as_str() == Some(want) {
        return;
    }
    entry["source"]["path"] = json!(want);
    if entry.get("installLocation").is_some() {
        entry["installLocation"] = json!(want);
    }
    let tmp = path.with_extension("json.giverny-tmp");
    if serde_json::to_vec_pretty(&root)
        .ok()
        .and_then(|b| std::fs::write(&tmp, b).ok())
        .is_some()
    {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Drop our entry from Claude Code's `known_marketplaces.json`, which it
/// fills from `extraKnownMarketplaces` and does not empty by itself.
fn forget_known(path: &Path) {
    let Some(mut root) = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return;
    };
    let Some(map) = root.as_object_mut() else {
        return;
    };
    if !map.get(MARKETPLACE).is_some_and(is_our_source) {
        return;
    }
    map.remove(MARKETPLACE);
    let tmp = path.with_extension("json.giverny-tmp");
    if serde_json::to_vec_pretty(&root)
        .ok()
        .and_then(|b| std::fs::write(&tmp, b).ok())
        .is_some()
    {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Bring the manage skill in the plugin at `plugin_root` (`CLAUDE_PLUGIN_ROOT`,
/// `<marketplace>/plugins/giverny`) up to this binary's text, when the
/// marketplace is ours and the skill is in it (giverny#470). The app writes
/// the plugin only when it starts, while the launchers run the binary on
/// disk: rebuilt under a running app, the CLI is new and the skill telling
/// dispatchers and workers how to use it old. The hook calls this, so the
/// skill a session reads matches the `giverny-manage` it runs. Only the
/// skill's own file is touched, and only when its bytes differ; a skill
/// switched off (no file) stays off. True when it was rewritten.
pub fn refresh_skill(plugin_root: &Path) -> std::io::Result<bool> {
    let Some(market) = plugin_root.parent().and_then(Path::parent) else {
        return Ok(false);
    };
    let ours = std::fs::read(market.join(".claude-plugin/marketplace.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v.get("name").and_then(Value::as_str) == Some(MARKETPLACE));
    let path = market.join(SKILL_PATH);
    if !ours || path != plugin_root.join("skills/manage/SKILL.md") {
        return Ok(false);
    }
    match std::fs::read(&path) {
        Ok(b) if b != SKILL.as_bytes() => {}
        _ => return Ok(false),
    }
    let tmp = path.with_extension("giverny-tmp");
    std::fs::write(&tmp, SKILL)?;
    std::fs::rename(&tmp, &path)?;
    Ok(true)
}

/// [`refresh_skill`] for the plugin this hook runs from:
/// `$CLAUDE_PLUGIN_ROOT`, which Claude Code sets for a plugin's hooks, else
/// the plugin in Giverny's default config dir.
pub fn refresh_own_skill() {
    let root = std::env::var_os("CLAUDE_PLUGIN_ROOT")
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let base = crate::feed::default_dir().parent()?.to_path_buf();
            Some(marketplace_dir(&base).join("plugins").join(PLUGIN))
        });
    if let Some(root) = root {
        let _ = refresh_skill(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-plugin-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// An account whose distribution has not answered is left as it is:
    /// no keys taken out, no directory removed from under them; the switch
    /// off still decides for it (giverny#546).
    #[test]
    fn an_undecided_account_is_left_as_it_is() {
        use Offer::*;
        let p = plan(false, true, &[(true, Undecided)]);
        assert_eq!(p.keys, vec![None]);
        assert!(!p.write_dir && !p.remove_dir, "{p:?}");
        assert!(p.waiting());

        let p = plan(false, true, &[(true, Yes), (true, Undecided), (true, No)]);
        assert_eq!(p.keys, vec![Some(true), None, Some(false)]);
        assert!(p.write_dir && !p.remove_dir);

        // Decided, none takes it: no keys, but the directory stays.
        let p = plan(false, true, &[(true, No), (false, Yes)]);
        assert_eq!(p.keys, vec![Some(false), Some(false)]);
        assert!(!p.write_dir && !p.remove_dir && !p.waiting());

        // Off is off, undecided or not.
        let p = plan(false, false, &[(true, Undecided)]);
        assert_eq!(p.keys, vec![Some(false)]);
        assert!(p.remove_dir && !p.waiting());

        // Unix: the directory is written with the switch on, as before.
        let p = plan(true, true, &[(false, Yes)]);
        assert!(p.write_dir && p.keys == vec![Some(false)]);
    }

    /// A start before WSL answers knows no account that takes the plugin:
    /// the directory stays for a claude starting meanwhile, and goes only
    /// with the switch (giverny#582).
    #[test]
    fn a_cold_start_leaves_the_directory() {
        use Offer::*;
        for accounts in [
            vec![],            // none found
            vec![(false, No)], // the Windows fallback, or settings not read
            vec![(true, No)],  // a Windows account with our hooks
            vec![(false, No), (true, Undecided)],
        ] {
            let on = plan(false, true, &accounts);
            assert!(!on.write_dir && !on.remove_dir, "{accounts:?}: {on:?}");
            assert!(plan(false, false, &accounts).remove_dir, "{accounts:?}");
        }
    }

    /// A WSL account's launchers (the Windows build's) run the Linux
    /// Giverny in the distribution, by its link expanded there, then by
    /// `PATH`; never a `giverny.exe` (giverny#546). Run here, as `sh` would
    /// run it inside the distribution.
    #[cfg(unix)]
    #[test]
    fn the_wsl_launcher_runs_the_linux_giverny_in_the_distribution() {
        let text = wrapper(&[LINUX_LINK_WORD.to_string()], "manage");
        assert!(!text.contains(".exe"), "{text}");
        let home = scratch("wsl-launcher");
        let bin = home.join(".config/giverny/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let launcher = home.join("giverny-manage");
        std::fs::write(&launcher, &text).unwrap();
        let fake = bin.join("giverny");
        std::fs::write(&fake, "#!/bin/sh\necho \"linux giverny: $*\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |xdg: Option<&Path>| {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg(&launcher)
                .args(["plan", "x"])
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin");
            match xdg {
                Some(x) => cmd.env("XDG_CONFIG_HOME", x),
                None => cmd.env_remove("XDG_CONFIG_HOME"),
            };
            let out = cmd.output().unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).to_string(),
            )
        };
        assert_eq!(
            run(None),
            (Some(0), "linux giverny: manage plan x\n".to_string())
        );
        // `$XDG_CONFIG_HOME` moves it, as it moves Linux Giverny's own dir.
        let (code, _) = run(Some(&home.join("elsewhere")));
        assert_eq!(code, Some(127), "nothing there and nothing on PATH");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn hooks_json_names_the_open_module_written_beside_it() {
        let view = Path::new("/x/state/claude-view");
        let all = files(&["/bin/giverny".to_string()], false, view);
        let body = |rel: &str| {
            all.iter()
                .find(|f| f.0 == rel)
                .map(|f| (f.1.clone(), f.2))
                .unwrap_or_else(|| panic!("{rel} is not written"))
        };
        let (hooks, _) = body("plugins/giverny/hooks/hooks.json");
        let hooks: Value = serde_json::from_str(&hooks).unwrap();
        assert_eq!(hooks["modules"], json!([format!("./{OPEN_MODULE}")]));
        let (module, exec) = body("plugins/giverny/hooks/open.tsx");
        assert!(module.contains(r#"const DIR = "/x/state/claude-view""#));
        assert!(!exec);
        // Written whether or not the skill is.
        assert!(
            files(&[], true, view)
                .iter()
                .any(|f| f.0 == "plugins/giverny/hooks/open.tsx")
        );
    }

    #[test]
    fn settings_on_off_round_trips_and_leaves_the_rest() {
        let d = scratch("settings");
        let s = d.join("settings.json");
        let mine = r#"{"enabledPlugins":{"other@x":true},"model":"opus"}"#;
        std::fs::write(&s, mine).unwrap();
        let dir = d.join("giverny").join(DIR_NAME);
        assert!(set_plugin(&s, &dir, true).unwrap());
        assert!(installed_in(&s));
        assert!(!set_plugin(&s, &dir, true).unwrap(), "no-op writes nothing");
        let v: Value = serde_json::from_slice(&std::fs::read(&s).unwrap()).unwrap();
        assert_eq!(v["enabledPlugins"]["other@x"], true);
        assert_eq!(v["enabledPlugins"][PLUGIN_ID], true);
        assert_eq!(
            v["extraKnownMarketplaces"]["giverny"]["source"]["path"],
            dir.display().to_string()
        );
        // Claude Code's own record of the marketplace.
        let known = d.join("plugins/known_marketplaces.json");
        std::fs::create_dir_all(known.parent().unwrap()).unwrap();
        std::fs::write(
            &known,
            serde_json::to_vec(&json!({
                "giverny": v["extraKnownMarketplaces"]["giverny"].clone(),
                "theirs": {"source": {"source": "github", "repo": "a/b"}}
            }))
            .unwrap(),
        )
        .unwrap();
        // Another Giverny's directory in that record (giverny#547) is
        // pointed back here with the keys; someone else's entry stays.
        let elsewhere = json!({"source": {"source": "directory", "path": "/mnt/c/u/giverny/claude-plugin"}, "installLocation": "/mnt/c/u/giverny/claude-plugin"});
        let mut taken: Value = serde_json::from_slice(&std::fs::read(&known).unwrap()).unwrap();
        taken["giverny"] = elsewhere;
        std::fs::write(&known, serde_json::to_vec(&taken).unwrap()).unwrap();
        set_plugin(&s, &dir, true).unwrap();
        let k: Value = serde_json::from_slice(&std::fs::read(&known).unwrap()).unwrap();
        assert_eq!(k["giverny"]["source"]["path"], dir.display().to_string());
        assert_eq!(k["giverny"]["installLocation"], dir.display().to_string());
        assert_eq!(k["theirs"]["source"]["repo"], "a/b");
        assert!(set_plugin(&s, &dir, false).unwrap());
        assert!(!installed_in(&s));
        let v: Value = serde_json::from_slice(&std::fs::read(&s).unwrap()).unwrap();
        let orig: Value = serde_json::from_str(mine).unwrap();
        assert_eq!(v, orig, "off leaves the file as it was, as JSON");
        let k: Value = serde_json::from_slice(&std::fs::read(&known).unwrap()).unwrap();
        assert!(k.get("giverny").is_none() && k.get("theirs").is_some());
        assert!(
            !set_plugin(&s, &dir, false).unwrap(),
            "off twice is a no-op"
        );
    }

    #[test]
    fn unreadable_settings_and_odd_permissions_are_left_alone() {
        let d = scratch("allow-odd");
        let s = d.join("settings.json");
        let dir = d.join("giverny").join(DIR_NAME);
        let broken = r#"{"permissions":{"allow":["Bash(ls:*)",]}"#;
        std::fs::write(&s, broken).unwrap();
        assert!(set_plugin(&s, &dir, true).is_err());
        assert!(set_plugin(&s, &dir, false).is_err());
        assert_eq!(std::fs::read_to_string(&s).unwrap(), broken);
        assert!(!s.with_extension("json.giverny-bak").exists());

        // Valid JSON, but not the shape Claude Code reads: the plugin still
        // loads, and the user's odd value is theirs to fix.
        for odd in [
            r#"{"permissions":"ask"}"#,
            r#"{"permissions":{"allow":"Bash(ls:*)"}}"#,
        ] {
            std::fs::write(&s, odd).unwrap();
            assert!(set_plugin(&s, &dir, true).unwrap());
            assert!(installed_in(&s));
            let v: Value = serde_json::from_slice(&std::fs::read(&s).unwrap()).unwrap();
            let orig: Value = serde_json::from_str(odd).unwrap();
            assert_eq!(v["permissions"], orig["permissions"]);
            assert!(!set_plugin(&s, &dir, true).unwrap(), "no-op writes nothing");
        }
    }

    #[test]
    fn someone_elses_giverny_marketplace_and_a_users_disable_are_kept() {
        let d = scratch("theirs");
        let s = d.join("settings.json");
        let dir = d.join("giverny").join(DIR_NAME);
        let theirs = r#"{"extraKnownMarketplaces":{"giverny":{"source":{"source":"github","repo":"x/giverny"}}}}"#;
        std::fs::write(&s, theirs).unwrap();
        assert!(set_plugin(&s, &dir, true).is_err());
        assert!(set_plugin(&s, &dir, false).is_err());
        assert_eq!(std::fs::read_to_string(&s).unwrap(), theirs);

        std::fs::write(
            &s,
            format!(r#"{{"enabledPlugins":{{"{PLUGIN_ID}":false}}}}"#),
        )
        .unwrap();
        assert!(set_plugin(&s, &dir, true).unwrap());
        let v: Value = serde_json::from_slice(&std::fs::read(&s).unwrap()).unwrap();
        assert_eq!(
            v["enabledPlugins"][PLUGIN_ID], false,
            "their disable stands"
        );
        assert!(!installed_in(&s));
    }
}
