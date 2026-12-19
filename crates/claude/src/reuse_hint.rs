//! Reuse an idle worker, from the settings (giverny#580).
//!
//! Ita: "when to reuse a worker should eb hooks based on our settings
//! also". A worker that has read the files a new task is in already knows
//! them: handing it the task spares a fresh worker reading them all again.
//! The reuse limit (`[management_panel.workers] reuse_max_tokens`, 200k by
//! default, giverny#280) says when a worker is too heavy for that; whether
//! the files are the same was left to the manager's memory of the skill.
//!
//! **When it speaks** ([`hint`]): on a session's own `Agent` call
//! (`PreToolUse`, no `agent_id`) that starts a worker — general-purpose,
//! fork, or untyped, the filter [`crate::manage_hint::is_worker`] uses —
//! when one of the session's own workers is **idle**:
//! - its run has ended (its meta's `finished`, which Claude Code drops
//!   when the worker is messaged again), and not killed, stopped or failed
//!   (its latest landing in the session's transcript, read from the last
//!   [`LANDINGS_TAIL`] bytes);
//! - nothing of it runs: no background call of it recorded
//!   ([`crate::calls`], swept first), no background shell of it alive
//!   ([`crate::bg_shells`]), no live `giverny manage run` its call started
//!   ([`crate::run_live`], [`crate::calls::run_agent`]);
//! - its context, counted as [`crate::tokens::tokens_of`] counts it, is
//!   under the reuse limit, read from `config.toml` at each call;
//!
//! and it has read or edited files the new prompt names (its transcript's
//! `Read`, `Edit`, `MultiEdit`, `Write`, `NotebookEdit`, `Grep` and `Glob`
//! paths, and the file paths its Bash commands name, since workers read
//! with `cat`, `sed` and `grep` as often), or the prompt or the call's
//! description names the task it worked on (its manager row's key, else
//! the key its spawn description starts with). A brief file the prompt
//! points to (`*.md` by absolute path, under [`BRIEF_MAX`] bytes) is read
//! as part of the prompt. Then the call is **held once** ([`hold`]), as
//! an estimate-less run is (giverny#562, Ita's "ask first"): denied with a
//! reason naming the worker, its context against the limit, what it shares
//! with the new brief, and how to reuse it — for a manager session
//! `giverny-manage start <task> --agent <id>` then SendMessage, for a plain
//! one SendMessage — or, to spawn fresh anyway, to repeat the same call.
//! Held rather than told on a call that goes ahead: a spawn that went ahead
//! is a worker to stop before the reuse, every time the hint is taken. The
//! same call again (same session, prompt and description) passes, silently:
//! its key is kept in `<feeds>/reuse-hint/<session>.json` while it is held
//! and dropped as it passes. Only the [`LOOK_AT`] most recently written
//! finished workers are looked at, so a session with a hundred workers
//! costs a handful of transcript reads.
//!
//! It rides the plugin's `PreToolUse` `Agent` hook, the one
//! [`crate::manage_hint`] answers on, which is registered only while the
//! manage skill is in: with the skill off there is no hint either.
//!
//! **Silent** for a read-only helper's spawn, a subagent's spawn, and when
//! nothing qualifies; a worker over the limit is never suggested. A hold
//! that could not be recorded is not made, since its retry could not pass.
//! Giverny suggests, the session decides: one repeat and the spawn goes
//! ahead. One hold per spawn at most, naming the best fit: the task named
//! first, then the most files in common, then the lightest.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::manage_hint::Spawn;
use crate::subagents::{self, Outcome};

/// How many of the session's finished workers are looked at, newest
/// transcript first.
pub const LOOK_AT: usize = 8;

/// How much of the session's transcript is read for its workers' landings.
pub const LANDINGS_TAIL: u64 = 16 << 20;

/// The largest brief file read as part of the prompt.
pub const BRIEF_MAX: u64 = 256 << 10;

/// How many files in common the notice names.
const NAME_FILES: usize = 6;

/// The tools whose paths count as read or edited.
const FILE_TOOLS: &[&str] = &[
    "Read",
    "Edit",
    "MultiEdit",
    "Write",
    "NotebookEdit",
    "Grep",
    "Glob",
];

/// File names too common to say which file: named alone they match nothing.
const GENERIC: &[&str] = &[
    "mod", "lib", "main", "index", "__init__", "readme", "cargo", "package", "claude", "config",
    "settings", "test", "tests", "utils", "util", "types", "setup",
];

/// What else the hint reads: the processes, `config.toml`, the clock.
pub struct Env<'a> {
    /// The feed dir: managers, calls, background shells, runs.
    pub feeds: &'a Path,
    /// Giverny's `config.toml`, for the reuse limit; `None` is Giverny's own.
    pub config: Option<&'a Path>,
    pub probe: &'a dyn crate::bg_shells::Probe,
    pub now: u64,
}

/// An idle worker that could take the new task.
#[derive(Debug, Clone, PartialEq)]
struct Fit {
    agent: String,
    description: Option<String>,
    context: Option<u64>,
    /// The files in common, as the prompt names them.
    files: Vec<String>,
    /// The task of its the prompt names.
    task: Option<String>,
    /// Its transcript's mtime, for the order.
    written_ms: u64,
}

/// The reuse limit: `[management_panel.workers] reuse_max_tokens` in
/// `config` (Giverny's own `config.toml` for `None`), read at each call.
pub fn limit(config: Option<&Path>) -> u64 {
    match config {
        Some(path) => giverny_core::config::WorkerContext::load_from(path),
        None => giverny_core::config::WorkerContext::load(),
    }
    .reuse_max_tokens
}

/// The context to add to `spawn`, or `None` (see the module doc).
pub fn hint(spawn: &Spawn, env: &Env) -> Option<String> {
    if !crate::manage_hint::is_worker(spawn) {
        return None;
    }
    let transcript = spawn.transcript.as_deref()?;
    let project = transcript.parent()?;
    let manager = crate::managers::is_manager(env.feeds, &spawn.session, Some(transcript));
    let doc = manager_doc(env.feeds, &spawn.session);
    let sessions = sessions_of(doc.as_ref(), &spawn.session);
    // The session's own finished workers, newest first.
    let mut finished: Vec<(String, PathBuf, subagents::AgentMeta, u64)> = Vec::new();
    for s in &sessions {
        let dir = project.join(s).join("subagents");
        for id in subagents::list_agent_ids(&dir) {
            let meta = subagents::read_meta(&dir, &id);
            let own = meta.parent_id.is_none() && meta.depth.is_none_or(|d| d <= 1);
            let worker = matches!(
                meta.agent_type.as_deref(),
                None | Some("general-purpose" | "fork")
            );
            if !(meta.finished && own && worker) {
                continue;
            }
            let path = subagents::agent_transcript(&dir, &id);
            let written = crate::manage_cmd::modified_ms(&path).unwrap_or(0);
            finished.push((id, path, meta, written));
        }
    }
    if finished.is_empty() {
        return None;
    }
    finished.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
    finished.truncate(LOOK_AT);
    let max = limit(env.config);
    let text = prompt_text(&spawn.prompt);
    let asked = format!(
        "{text}\n{}",
        spawn.description.as_deref().unwrap_or_default()
    );
    for s in &sessions {
        crate::calls::sweep(env.feeds, s, env.now, env.probe);
    }
    let mut fits = Vec::new();
    for (id, path, meta, written) in finished {
        let context = crate::tokens::tokens_of(&path);
        if context.is_some_and(|n| n > max) || runs(env, &sessions, &id) {
            continue;
        }
        let task = worker_tasks(doc.as_ref(), &id, meta.description.as_deref())
            .into_iter()
            .find(|k| crate::feed::names_key(&asked, k));
        let files = in_common(&text, &touched(&path));
        if task.is_none() && files.is_empty() {
            continue;
        }
        fits.push(Fit {
            agent: id,
            description: meta.description,
            context,
            files,
            task,
            written_ms: written,
        });
    }
    if fits.is_empty() {
        return None;
    }
    // A worker killed, stopped or failed is not idle, whatever its meta;
    // nor one waiting on its own background work (giverny#563), which
    // Claude Code wakes when that ends.
    let landings = subagents::read_completions_tail(transcript, LANDINGS_TAIL);
    fits.retain(|f| {
        landings.get(&f.agent).is_none_or(|c| {
            matches!(c.outcome, Outcome::Completed | Outcome::Unknown) && !c.waiting
        })
    });
    fits.sort_by(|a, b| {
        b.task
            .is_some()
            .cmp(&a.task.is_some())
            .then_with(|| b.files.len().cmp(&a.files.len()))
            .then_with(|| a.context.unwrap_or(0).cmp(&b.context.unwrap_or(0)))
            .then_with(|| b.written_ms.cmp(&a.written_ms))
    });
    let best = fits.first()?;
    let new_task = manager
        .then(|| new_task(doc.as_ref(), spawn))
        .map(|t| t.unwrap_or_else(|| "<task>".to_string()));
    Some(notice(best, max, new_task.as_deref()))
}

/// `session` and the earlier ones its manager feed `doc` continues, whose
/// workers are its own.
pub(crate) fn sessions_of(doc: Option<&Value>, session: &str) -> Vec<String> {
    let mut sessions = doc.map(crate::continuation::ids).unwrap_or_default();
    if !sessions.iter().any(|s| s == session) {
        sessions.insert(0, session.to_string());
    }
    sessions
}

/// The `config.toml` beside the feed dir: the app's own, the Windows app's
/// for its WSL tabs. `None`, Giverny's own, when there is none.
pub fn config_beside(feeds: &Path) -> Option<PathBuf> {
    let file = feeds.parent()?.join("config.toml");
    file.is_file().then_some(file)
}

/// The session's manager feed, when this writer wrote it.
pub(crate) fn manager_doc(feeds: &Path, session: &str) -> Option<Value> {
    let doc: Value =
        serde_json::from_slice(&std::fs::read(crate::manage::file_for(feeds, session)).ok()?)
            .ok()?;
    (crate::manage::writer_of(&doc) == Some(crate::manage::WRITER)).then_some(doc)
}

/// Whether anything of worker `agent` still runs: a background call, a
/// background shell, a `run` its call started.
pub(crate) fn runs(env: &Env, sessions: &[String], agent: &str) -> bool {
    let runs_dir = crate::run_live::runs_dir(&crate::resources::ledger_path(env.feeds));
    sessions.iter().any(|s| {
        crate::calls::agent_running(env.feeds, s, agent)
            || !crate::bg_shells::agent_shells(env.feeds, s, agent, env.probe).is_empty()
            || crate::run_live::session_runs(&runs_dir, s)
                .iter()
                .any(|(task, _)| {
                    crate::calls::run_agent(env.feeds, s, task).as_deref() == Some(agent)
                })
    })
}

/// The tasks worker `agent` worked on: its manager rows' keys, else the
/// key its spawn description starts with (`580-land: …`).
pub(crate) fn worker_tasks(
    doc: Option<&Value>,
    agent: &str,
    description: Option<&str>,
) -> Vec<String> {
    let mut keys: Vec<String> = doc
        .and_then(|d| d.get("rows"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("agent_id").and_then(Value::as_str) == Some(agent))
        .filter_map(|r| r.get("key").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    if keys.is_empty()
        && let Some(k) = description.and_then(leading_key)
    {
        keys.push(k);
    }
    keys
}

/// A description's leading key: the word before a `:` that carries a digit
/// or a `#` (`580-land`, `demo#7`), as a manager writes them.
fn leading_key(description: &str) -> Option<String> {
    let (head, _) = description.split_once(':')?;
    let head = head.trim();
    let keyish = !head.is_empty()
        && !head.contains(char::is_whitespace)
        && head.chars().any(|c| c.is_ascii_digit() || c == '#');
    keyish.then(|| head.to_string())
}

/// The key of the manager row this spawn is for: a row not yet Done that
/// its description (else its prompt) names.
fn new_task(doc: Option<&Value>, spawn: &Spawn) -> Option<String> {
    let keys: Vec<&str> = doc?
        .get("rows")?
        .as_array()?
        .iter()
        .filter(|r| r.get("stage").and_then(Value::as_str) != Some("done"))
        .filter_map(|r| r.get("key").and_then(Value::as_str))
        .collect();
    [spawn.description.as_deref(), Some(spawn.prompt.as_str())]
        .into_iter()
        .flatten()
        .find_map(|t| keys.iter().find(|k| crate::feed::names_key(t, k)))
        .map(|k| k.to_string())
}

/// The prompt, with any brief file it points to (an existing `*.md`
/// under [`BRIEF_MAX`] bytes, named by an absolute path) read in after it.
fn prompt_text(prompt: &str) -> String {
    let mut text = prompt.to_string();
    let mut seen = HashSet::new();
    for word in prompt.split(|c: char| c.is_whitespace() || "`'\"()<>[],;".contains(c)) {
        let word = word.trim_end_matches(['.', ':']);
        if !(word.starts_with('/') && word.ends_with(".md")) || !seen.insert(word) {
            continue;
        }
        let path = Path::new(word);
        if std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= BRIEF_MAX)
            && let Ok(brief) = std::fs::read_to_string(path)
        {
            text.push('\n');
            text.push_str(&brief);
        }
    }
    text
}

/// The paths worker transcript `path` read or edited, in first-seen order.
pub fn touched(path: &Path) -> Vec<String> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
        // Tool results are most of a transcript's bytes: only lines with a
        // call in them are parsed.
        if !contains(&line, b"\"tool_use\"") {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let blocks = v.pointer("/message/content").and_then(Value::as_array);
        for b in blocks.into_iter().flatten() {
            if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let input = &b["input"];
            let found: Vec<String> = match b.get("name").and_then(Value::as_str) {
                Some("Bash") => input
                    .get("command")
                    .and_then(Value::as_str)
                    .map(bash_files)
                    .unwrap_or_default(),
                Some(n) if FILE_TOOLS.contains(&n) => ["file_path", "notebook_path", "path"]
                    .iter()
                    .filter_map(|k| input.get(*k).and_then(Value::as_str))
                    .filter(|p| !p.trim().is_empty())
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
            for p in found {
                if seen.insert(p.clone()) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// The files a Bash command names: its words that look like a file path
/// with an extension (`sed -n 1,40p src/manage.rs`, `cat a/b.md`). Workers
/// read with `cat`, `sed` and `grep` as often as with Read; a word that is
/// no file costs nothing, since only what the new brief names counts.
fn bash_files(cmd: &str) -> Vec<String> {
    cmd.split(|c: char| c.is_whitespace() || "'\"`;|&<>()=,".contains(c))
        .filter(|w| !w.starts_with('-') && !w.contains("://") && !w.contains(['*', '$', '{']))
        .filter(|w| {
            let name = w.rsplit('/').next().unwrap_or(w);
            name.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && (1..=5).contains(&ext.len())
                    && ext.chars().all(|c| c.is_ascii_alphanumeric())
                    && ext.chars().any(|c| c.is_ascii_alphabetic())
            })
        })
        .map(str::to_string)
        .collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The files of `paths` that `text` names, each as it names it, in order,
/// once each.
pub fn in_common(text: &str, paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in paths {
        if let Some(named) = named_as(text, p)
            && !out.contains(&named)
        {
            out.push(named);
        }
    }
    out
}

/// How `text` names `path`, if it does: the longest tail of its path
/// (`crates/claude/src/manage.rs`, `src/manage.rs`) found in `text` as a
/// whole word (a longer path ending in it counts), or its file name alone when that is distinctive (it has an
/// extension and is no `mod.rs`, `README.md`, ...). A folder (no extension)
/// is named only by two parts or more of its path.
fn named_as(text: &str, path: &str) -> Option<String> {
    let norm = path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    let name = *parts.last()?;
    let file = name
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty());
    let generic = name
        .split('.')
        .next()
        .is_some_and(|stem| GENERIC.contains(&stem.to_lowercase().as_str()));
    for k in (1..=parts.len()).rev() {
        if k == 1 && (!file || generic || name.len() < 4) {
            break;
        }
        if k < 2 && !file {
            break;
        }
        let tail = parts[parts.len() - k..].join("/");
        let lead = if k == parts.len() && norm.starts_with('/') {
            format!("/{tail}")
        } else {
            tail
        };
        if word_in(text, &lead) {
            return Some(lead);
        }
    }
    None
}

/// Does `text` hold `word` with no name character either side, nor a
/// `/` after it? A `/` before it is a longer path ending the same way.
fn word_in(text: &str, word: &str) -> bool {
    let inner = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(word).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + word.len()..].chars().next();
        before.is_none_or(|c| !inner(c) && c != '.') && after.is_none_or(|c| !inner(c) && c != '/')
    })
}

/// The notice for `fit` under the reuse limit `max`; `task` is the manager
/// row the spawn is for (`Some("<task>")` when none was found), `None` for
/// a session that is no manager.
fn notice(fit: &Fit, max: u64, task: Option<&str>) -> String {
    let id = &fit.agent;
    let who = match &fit.description {
        Some(d) => format!("{id} (\"{d}\")"),
        None => id.clone(),
    };
    let weight = match fit.context {
        Some(n) => format!(
            "carrying {} context, under the {} reuse limit",
            crate::tokens::fmt_tokens(n),
            crate::tokens::fmt_tokens(max)
        ),
        None => format!("under the {} reuse limit", crate::tokens::fmt_tokens(max)),
    };
    let mut why = Vec::new();
    if let Some(k) = &fit.task {
        why.push(format!("worked on `{k}`, which this spawn names"));
    }
    if !fit.files.is_empty() {
        let shown: Vec<String> = fit
            .files
            .iter()
            .take(NAME_FILES)
            .map(|f| format!("`{f}`"))
            .collect();
        let more = match fit.files.len().saturating_sub(NAME_FILES) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        why.push(format!(
            "has already read files this brief names: {}{more}",
            shown.join(", ")
        ));
    }
    let reuse = match task {
        Some(t) => {
            format!("`giverny-manage start {t} --agent {id}`, then SendMessage {id} the brief")
        }
        None => format!("SendMessage {id} the brief"),
    };
    format!(
        "Giverny: worker {who} is idle, {weight}, and {}. To reuse it: {reuse}. To spawn fresh \
         anyway, repeat this same call — it goes through. A fresh worker is the better choice \
         when the task is unrelated.",
        why.join(" and ")
    )
}

/// The directory under the feed dir the held spawns are kept in.
pub const DIR: &str = "reuse-hint";

/// How many held spawns a session remembers.
const HELD_MAX: usize = 50;

/// The hold on `spawn` (see the module doc): the deny reason the first
/// time a worker qualifies, `None` when nothing does and for the same call
/// repeated after a hold, which passes once and is forgotten.
pub fn hold(spawn: &Spawn, env: &Env) -> Option<String> {
    if !crate::manage_hint::is_worker(spawn) {
        return None;
    }
    let file = session_file(env.feeds, DIR, &spawn.session)?;
    let key = spawn_key(spawn);
    let mut held: Vec<String> = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if held.contains(&key) {
        held.retain(|k| *k != key);
        let _ = keep_held(&file, &held);
        return None;
    }
    let why = hint(spawn, env)?;
    held.push(key);
    let over = held.len().saturating_sub(HELD_MAX);
    held.drain(..over);
    if let Err(e) = keep_held(&file, &held) {
        tracing::debug!("reuse hold for {} not recorded: {e}", spawn.session);
        return None;
    }
    Some(why)
}

/// `<feeds>/<dir>/<session>.json`; `None` for an id unfit for a file name.
pub(crate) fn session_file(feeds: &Path, dir: &str, session: &str) -> Option<PathBuf> {
    let safe = !session.is_empty() && !session.contains(['/', '\\']) && !session.starts_with('.');
    safe.then(|| feeds.join(dir).join(format!("{session}.json")))
}

fn keep_held(file: &Path, held: &[String]) -> std::io::Result<()> {
    if held.is_empty() {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(held)?)?;
    std::fs::rename(&tmp, file)
}

/// A short stable name for a spawn: its prompt and description.
fn spawn_key(spawn: &Spawn) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    spawn.prompt.hash(&mut h);
    spawn.description.hash(&mut h);
    format!("{:016x}", h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giverny-reuse-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Nothing runs, as far as the probe can tell.
    struct Quiet;
    impl crate::bg_shells::Probe for Quiet {
        fn look(
            &self,
            _: &str,
            shells: &[crate::bg_shells::Shell],
        ) -> Vec<crate::bg_shells::Found> {
            vec![
                crate::bg_shells::Found {
                    running: Some(false),
                    pid: None
                };
                shells.len()
            ]
        }
    }

    /// A project dir with session `s`'s transcript, and its feeds dir.
    struct World {
        root: PathBuf,
        project: PathBuf,
        feeds: PathBuf,
        config: PathBuf,
    }

    impl World {
        fn new(name: &str) -> World {
            let root = scratch(name);
            let project = root.join("projects/-p");
            let feeds = root.join("feeds");
            std::fs::create_dir_all(project.join("s/subagents")).unwrap();
            std::fs::create_dir_all(&feeds).unwrap();
            std::fs::write(project.join("s.jsonl"), "").unwrap();
            World {
                config: root.join("config.toml"),
                root,
                project,
                feeds,
            }
        }

        /// A worker of session `s` that read `files`, carrying `context`.
        fn worker(&self, id: &str, desc: &str, finished: bool, context: u64, files: &[&str]) {
            let dir = self.project.join("s/subagents");
            let meta = json!({
                "agentType": "general-purpose",
                "description": desc,
                "spawnDepth": 1,
                "finished": finished,
            });
            std::fs::write(dir.join(format!("agent-{id}.meta.json")), meta.to_string()).unwrap();
            let mut lines = vec![json!({"type": "user", "message": {"content": "go"}}).to_string()];
            for (i, f) in files.iter().enumerate() {
                let name = if i % 2 == 0 { "Read" } else { "Edit" };
                lines.push(
                    json!({"type": "assistant", "message": {"content": [
                        {"type": "tool_use", "id": format!("t{i}"), "name": name,
                         "input": {"file_path": f}}
                    ]}})
                    .to_string(),
                );
            }
            lines.push(
                json!({"type": "assistant", "timestamp": "2026-12-08T10:00:00Z", "message": {
                    "role": "assistant",
                    "model": "claude-opus-5-5",
                    "content": [{"type": "text", "text": "done"}],
                    "usage": {"input_tokens": context, "cache_creation_input_tokens": 0,
                              "cache_read_input_tokens": 0, "output_tokens": 10}
                }})
                .to_string(),
            );
            std::fs::write(
                dir.join(format!("agent-{id}.jsonl")),
                lines.join("\n") + "\n",
            )
            .unwrap();
        }

        fn spawn(&self, kind: Option<&str>, prompt: &str) -> Spawn {
            Spawn {
                session: "s".into(),
                transcript: Some(self.project.join("s.jsonl")),
                kind: kind.map(str::to_string),
                prompt: prompt.into(),
                description: Some("next thing".into()),
                background: true,
                isolation: None,
            }
        }

        fn hint(&self, spawn: &Spawn) -> Option<String> {
            hint(
                spawn,
                &Env {
                    feeds: &self.feeds,
                    config: Some(&self.config),
                    probe: &Quiet,
                    now: 1_800_000_000_000,
                },
            )
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn an_idle_light_worker_sharing_a_named_file_is_suggested() {
        let w = World::new("light");
        w.worker(
            "a1",
            "580-land: auto-land",
            true,
            80_000,
            &[
                "/r/crates/claude/src/manage_hint.rs",
                "/r/crates/claude/src/lib.rs",
            ],
        );
        let spawn = w.spawn(
            None,
            "Change crates/claude/src/manage_hint.rs so the nudge waits; then fix lib.rs.",
        );
        let out = w.hint(&spawn).expect("suggested");
        assert!(
            out.contains("worker a1 (\"580-land: auto-land\") is idle"),
            "{out}"
        );
        assert!(
            out.contains("carrying 80k context, under the 200k reuse limit"),
            "{out}"
        );
        assert!(out.contains("`crates/claude/src/manage_hint.rs`"), "{out}");
        // `lib.rs` alone says no file.
        assert!(!out.contains("lib.rs"), "{out}");
        // A plain session: SendMessage, no giverny-manage.
        assert!(
            out.contains("To reuse it: SendMessage a1 the brief."),
            "{out}"
        );
        assert!(!out.contains("giverny-manage"), "{out}");
    }

    #[test]
    fn a_brief_file_the_prompt_points_to_counts_as_the_prompt() {
        let w = World::new("brief");
        w.worker(
            "a1",
            "580-land: auto-land",
            true,
            50_000,
            &["/r/src/plugin_hook.rs"],
        );
        let brief = w.root.join("brief-580.md");
        std::fs::write(&brief, "Pointers: `crates/claude/src/plugin_hook.rs`.\n").unwrap();
        let spawn = w.spawn(
            None,
            &format!("Your brief is in {} — read it.", brief.display()),
        );
        let out = w.hint(&spawn).expect("suggested");
        assert!(out.contains("`src/plugin_hook.rs`"), "{out}");
    }

    #[test]
    fn a_heavy_or_busy_worker_is_not_suggested() {
        let w = World::new("heavy");
        let prompt = "Edit src/manage_hint.rs";
        w.worker("big", "x", true, 250_000, &["/r/src/manage_hint.rs"]);
        w.worker("busy", "y", false, 10_000, &["/r/src/manage_hint.rs"]);
        assert_eq!(w.hint(&w.spawn(None, prompt)), None);
        // One with a background call still recorded runs too.
        w.worker("bg", "z", true, 10_000, &["/r/src/manage_hint.rs"]);
        let calls = json!({"calls": [{
            "id": "toolu_1", "agent": "bg", "cmd": "sleep 600", "started_ms": 1_800_000_000_000u64,
            "timeout_ms": 120000, "background": true, "pid": std::process::id(),
        }]});
        std::fs::create_dir_all(w.feeds.join("calls")).unwrap();
        std::fs::write(w.feeds.join("calls/s.json"), calls.to_string()).unwrap();
        assert_eq!(w.hint(&w.spawn(None, prompt)), None);
    }

    #[test]
    fn a_killed_worker_is_not_suggested() {
        let w = World::new("killed");
        w.worker("k1", "x", true, 10_000, &["/r/src/manage_hint.rs"]);
        let note = json!({"type": "user", "timestamp": "2026-12-08T10:01:00Z", "message": {
            "content": "<task-notification><task-id>k1</task-id><status>killed</status></task-notification>"
        }});
        std::fs::write(w.project.join("s.jsonl"), format!("{note}\n")).unwrap();
        assert_eq!(w.hint(&w.spawn(None, "Edit src/manage_hint.rs")), None);
    }

    #[test]
    fn a_read_only_helper_spawn_gets_nothing() {
        let w = World::new("helper");
        w.worker("a1", "x", true, 10_000, &["/r/src/manage_hint.rs"]);
        assert_eq!(
            w.hint(&w.spawn(Some("Explore"), "Find src/manage_hint.rs")),
            None
        );
        assert!(
            w.hint(&w.spawn(Some("fork"), "Edit src/manage_hint.rs"))
                .is_some()
        );
    }

    #[test]
    fn the_limit_comes_from_the_config() {
        let w = World::new("config");
        w.worker("a1", "x", true, 80_000, &["/r/src/manage_hint.rs"]);
        let spawn = w.spawn(None, "Edit src/manage_hint.rs");
        assert!(w.hint(&spawn).is_some());
        std::fs::write(
            &w.config,
            "[management_panel.workers]\nreuse_max_tokens = 50000\n",
        )
        .unwrap();
        assert_eq!(w.hint(&spawn), None, "80k is over a 50k limit");
        std::fs::write(
            &w.config,
            "[management_panel.workers]\nreuse_max_tokens = 90000\n",
        )
        .unwrap();
        let out = w.hint(&spawn).expect("80k is under 90k");
        assert!(out.contains("under the 90k reuse limit"), "{out}");
    }

    #[test]
    fn a_manager_is_told_the_start_command_and_a_named_task_wins() {
        let w = World::new("manager");
        crate::managers::mark(&w.feeds, "s", None).unwrap();
        w.worker(
            "a1",
            "580-land: auto-land",
            true,
            30_000,
            &["/r/src/a_file.rs"],
        );
        w.worker(
            "a2",
            "other",
            true,
            20_000,
            &["/r/src/a_file.rs", "/r/src/b_file.rs"],
        );
        let doc = json!({
            "writer": crate::manage::WRITER, "session": "s",
            "rows": [
                {"key": "580-land", "stage": "done", "agent_id": "a1"},
                {"key": "580-more", "stage": "running"},
            ]
        });
        std::fs::write(crate::feed::feed_path(&w.feeds, "s"), doc.to_string()).unwrap();
        let mut spawn = w.spawn(
            None,
            "Follow on from 580-land: edit src/a_file.rs and src/b_file.rs",
        );
        spawn.description = Some("580-more: the rest".into());
        let out = w.hint(&spawn).expect("suggested");
        assert!(
            out.contains("worker a1"),
            "the named task wins over more files: {out}"
        );
        assert!(out.contains("worked on `580-land`"), "{out}");
        assert!(
            out.contains("To reuse it: `giverny-manage start 580-more --agent a1`, then SendMessage a1 the brief."),
            "{out}"
        );
    }

    #[test]
    fn a_spawn_is_held_once_and_its_repeat_passes_silently() {
        let w = World::new("hold");
        w.worker("a1", "x", true, 10_000, &["/r/src/manage_hint.rs"]);
        let spawn = w.spawn(None, "Edit src/manage_hint.rs");
        let env = Env {
            feeds: &w.feeds,
            config: Some(&w.config),
            probe: &Quiet,
            now: 1_800_000_000_000,
        };
        let why = hold(&spawn, &env).expect("held");
        assert!(
            why.contains("repeat this same call — it goes through"),
            "{why}"
        );
        assert_eq!(hold(&spawn, &env), None, "the repeat passes");
        assert!(
            !w.feeds.join(DIR).join("s.json").exists(),
            "and is forgotten"
        );
        // Another spawn is a spawn of its own; the same one later is held again.
        let mut other = spawn.clone();
        other.description = Some("another".into());
        assert!(hold(&other, &env).is_some());
        assert!(hold(&spawn, &env).is_some());
        // A read-only helper is never held.
        assert_eq!(
            hold(&w.spawn(Some("Explore"), "Edit src/manage_hint.rs"), &env),
            None
        );
    }

    #[test]
    fn a_bash_command_names_its_files() {
        assert_eq!(
            bash_files("cd /r && sed -n 1,40p src/manage.rs; grep -n x a/b.md 2>&1 | head -3"),
            vec!["src/manage.rs", "a/b.md"]
        );
        assert!(bash_files("curl https://x.io/a.json -o out.v2 && echo 1.5").len() == 1);
    }

    #[test]
    fn a_path_is_named_by_its_tail_or_a_distinctive_name() {
        let p = "/home/x/crates/claude/src/manage.rs";
        assert_eq!(
            named_as("see src/manage.rs", p).as_deref(),
            Some("src/manage.rs")
        );
        assert_eq!(
            named_as("in manage.rs too", p).as_deref(),
            Some("manage.rs")
        );
        assert_eq!(named_as("in my_manage.rs", p), None);
        assert_eq!(named_as("in manage.rsx", p), None);
        assert_eq!(named_as(&format!("at {p}."), p).as_deref(), Some(p));
        assert_eq!(named_as("mod.rs", "/a/b/mod.rs"), None);
        assert_eq!(
            named_as("b/mod.rs", "/a/b/mod.rs").as_deref(),
            Some("b/mod.rs")
        );
        // A folder needs two parts.
        assert_eq!(named_as("src", "/a/crates/src"), None);
        assert_eq!(
            named_as("crates/src", "/a/crates/src").as_deref(),
            Some("crates/src")
        );
    }
}
