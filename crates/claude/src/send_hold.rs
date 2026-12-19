//! New work sent to a heavy worker, held once (giverny#584).
//!
//! Ita: "a poly manager piled on tasks on a 300k worker and im trying to
//! think how to avoid it". The reuse limit (`[management_panel.workers]
//! reuse_max_tokens`, 200k by default) was only looked at on an `Agent`
//! spawn ([`crate::reuse_hint`]): a manager that sent its next asks to a
//! worker already running, at 184k and at 305k, heard nothing.
//!
//! **When it speaks** ([`look`]): on a session's own `SendMessage`
//! (`PreToolUse`, no `agent_id`) to one of its own subagents, whose
//! transcript is in the `subagents/` of the session or of an earlier
//! session of the manager's; by agent id, or by the name its `Agent` call
//! gave it. Anyone else it writes to — another session, a teammate, an
//! unknown name — is none of this. The worker's context is what its last
//! reply carried ([`crate::tokens::tokens_of`]), so one that compacted
//! counts by what it has now.
//!
//! - **Over the reuse limit:** the call is held once, idle or busy. The
//!   reason gives the context against the limit and the two ways on: new
//!   work gets its own row and a fresh worker; what belongs to the
//!   worker's own task is sent again as it is, and passes. A text once
//!   held to a worker is never held again.
//! - **Under it, and busy:** the call runs, and the session is told the
//!   worker's context, again only once that has grown by [`TELL_EVERY`].
//! - **Under it, and idle:** nothing. That is reuse, as the skill asks.
//!
//! A line the person typed in the worker's page (`Send this to x's worker
//! (agent a1): …`) is never held: they asked for that message. An answer to
//! a notice of Giverny's about the worker is held like any other, as the
//! two cannot be told apart: the 305k message this comes from was new work
//! sent five minutes after such a notice.
//!
//! Giverny suggests, the session decides: one repeat always goes through,
//! and a hold that could not be recorded is not made.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::manage::Lock;
use crate::reuse_hint::{self, Env};
use crate::subagents::{self, AgentMeta};
use crate::tokens::fmt_tokens;

/// The directory under the feed dir this keeps its records in.
pub const DIR: &str = "send-hold";

/// How much a busy worker's context grows before the session is told again.
pub const TELL_EVERY: u64 = 50_000;

/// How many held messages a session remembers.
const HELD_MAX: usize = 200;

/// A worker whose run has not ended but that wrote nothing for this long is
/// taken for gone, not busy: its claude died with it running.
const SILENT_MS: u64 = 30 * 60 * 1000;

/// How much of the session's transcript is searched for a line typed in a
/// worker's page: it is the prompt the session is acting on.
const TYPED_TAIL: u64 = 4 << 20;

/// A typed line this long may be part of a longer message and still be it;
/// a shorter one ("go on") must be the whole message.
const TYPED_PART: usize = 20;

/// A session's own `SendMessage` call, as its `PreToolUse` payload gives it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Send {
    pub session: String,
    pub transcript: PathBuf,
    pub to: String,
    pub text: String,
}

/// What to do about a [`Send`].
#[derive(Debug, Clone, PartialEq)]
pub enum Say {
    /// Hold it back, with this reason.
    Hold(String),
    /// Let it go, with this told to the session.
    Tell(String),
}

/// What a session's calls have been told: `<feeds>/send-hold/<session>.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Doc {
    /// The messages held back ([`key`]), oldest first.
    #[serde(default)]
    held: Vec<String>,
    /// By worker, the context its session was last told of.
    #[serde(default)]
    told: BTreeMap<String, u64>,
}

/// A `PreToolUse` payload that is a session's own `SendMessage` with a text;
/// `None` for any other, and for a subagent's.
pub fn send_of(input: &str) -> Option<Send> {
    #[derive(Deserialize)]
    struct In {
        to: Option<String>,
        message: Option<Value>,
    }
    #[derive(Deserialize)]
    struct Pre {
        session_id: Option<String>,
        agent_id: Option<String>,
        transcript_path: Option<String>,
        hook_event_name: Option<String>,
        tool_name: Option<String>,
        tool_input: Option<In>,
    }
    if !input.contains("\"PreToolUse\"") || !input.contains("\"SendMessage\"") {
        return None;
    }
    let p: Pre = serde_json::from_str(input).ok()?;
    if p.hook_event_name.as_deref() != Some("PreToolUse")
        || p.tool_name.as_deref() != Some("SendMessage")
        || p.agent_id.is_some_and(|a| !a.trim().is_empty())
    {
        return None;
    }
    let i = p.tool_input?;
    let nonempty = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Some(Send {
        session: nonempty(p.session_id)?,
        transcript: PathBuf::from(nonempty(p.transcript_path)?),
        to: nonempty(i.to)?,
        text: nonempty(i.message?.as_str().map(String::from))?,
    })
}

/// What to say of `send`, if anything (see the module doc).
pub fn look(send: &Send, env: &Env) -> Option<Say> {
    let file = reuse_hint::session_file(env.feeds, DIR, &send.session)?;
    let doc = reuse_hint::manager_doc(env.feeds, &send.session);
    let sessions = reuse_hint::sessions_of(doc.as_ref(), &send.session);
    let (id, path, meta) = worker(send, &sessions)?;
    let context = crate::tokens::tokens_of(&path)?;
    let max = reuse_hint::limit(env.config);
    let manager =
        || crate::managers::is_manager(env.feeds, &send.session, Some(send.transcript.as_path()));
    if context > max {
        if typed(&send.transcript, &id, &send.text) {
            return None;
        }
        let key = key(&id, &send.text);
        return edit(&file, |d| {
            if d.held.contains(&key) {
                return false;
            }
            d.held.push(key);
            let over = d.held.len().saturating_sub(HELD_MAX);
            d.held.drain(..over);
            true
        })
        .then(|| {
            let who = who(doc.as_ref(), &id, &meta);
            Say::Hold(hold_line(&who, context, max, manager()))
        });
    }
    let due = |d: &Doc| d.told.get(&id).is_none_or(|t| context >= t + TELL_EVERY);
    let told = read(&file);
    if !due(&told) {
        // Compacted since: its growth counts from here.
        if told.told.get(&id).is_some_and(|t| *t > context) {
            edit(&file, |d| d.told.insert(id.clone(), context).is_some());
        }
        return None;
    }
    if !busy(send, env, &sessions, &id, &path, &meta) {
        return None;
    }
    edit(&file, |d| {
        let due = due(d);
        if due {
            d.told.insert(id.clone(), context);
        }
        due
    })
    .then(|| {
        let who = who(doc.as_ref(), &id, &meta);
        Say::Tell(tell_line(&who, context, max, manager()))
    })
}

/// The session's own subagent `send` goes to: its id, transcript and meta.
fn worker(send: &Send, sessions: &[String]) -> Option<(String, PathBuf, AgentMeta)> {
    let project = send.transcript.parent()?;
    let dirs: Vec<PathBuf> = sessions
        .iter()
        .map(|s| project.join(s).join("subagents"))
        .filter(|d| d.is_dir())
        .collect();
    let by_id = |id: &str| {
        dirs.iter().find_map(|d| {
            let path = subagents::agent_transcript(d, id);
            path.is_file()
                .then(|| (id.to_string(), path, subagents::read_meta(d, id)))
        })
    };
    let plain = send
        .to
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let found = plain
        .then(|| by_id(&send.to))
        .flatten()
        .or_else(|| by_id(&named(send, &dirs)?))?;
    let own = found.2.parent_id.is_none() && found.2.depth.is_none_or(|d| d <= 1);
    own.then_some(found)
}

/// The subagent the session's latest `Agent` call with the `name` that
/// `send` goes to (`worker`, or `worker [3fa9c1]`) started.
fn named(send: &Send, dirs: &[PathBuf]) -> Option<String> {
    if dirs.is_empty() || send.to.contains([':', '/']) {
        return None;
    }
    let name = match send.to.split_once(" [") {
        Some((name, _)) => name,
        None => &send.to,
    };
    let quoted = serde_json::to_string(name).ok()?;
    let call = lines_back(&send.transcript, reuse_hint::LANDINGS_TAIL, |line| {
        if !(line.contains("\"Agent\"") && line.contains(&quoted)) {
            return None;
        }
        let v: Value = serde_json::from_str(line).ok()?;
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        let blocks = v.pointer("/message/content")?.as_array()?;
        blocks
            .iter()
            .find(|b| {
                b.get("name").and_then(Value::as_str) == Some("Agent")
                    && b.pointer("/input/name").and_then(Value::as_str) == Some(name)
            })?
            .get("id")?
            .as_str()
            .map(String::from)
    })?;
    dirs.iter().find_map(|d| {
        subagents::list_agent_ids(d).into_iter().find(|id| {
            std::fs::read(d.join(format!("agent-{id}.meta.json")))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|m| m.get("toolUseId").and_then(Value::as_str) == Some(&call))
        })
    })
}

/// Whether worker `id` is at work: its run has not ended, or something it
/// started still runs.
fn busy(
    send: &Send,
    env: &Env,
    sessions: &[String],
    id: &str,
    path: &Path,
    meta: &AgentMeta,
) -> bool {
    for s in sessions {
        crate::calls::sweep(env.feeds, s, env.now, env.probe);
    }
    if reuse_hint::runs(env, sessions, id) {
        return true;
    }
    let written = crate::manage_cmd::modified_ms(path);
    if meta.finished || written.is_none_or(|w| env.now.saturating_sub(w) > SILENT_MS) {
        return false;
    }
    // A killed one's meta may never say it finished; its landing does.
    subagents::read_completions_tail(&send.transcript, reuse_hint::LANDINGS_TAIL)
        .get(id)
        .is_none_or(|c| c.waiting || !subagents::is_finished(c, written))
}

/// Whether `text` is a line the person typed in worker `id`'s page, which
/// Giverny put at the session's prompt to pass on.
fn typed(transcript: &Path, id: &str, text: &str) -> bool {
    let agent = format!("(agent {id}): ");
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = flat(text);
    lines_back(transcript, TYPED_TAIL, |line| {
        if !(line.contains("Send this to ") && line.contains(&agent)) {
            return None;
        }
        let v: Value = serde_json::from_str(line).ok()?;
        prompts(&v)
            .into_iter()
            .filter_map(|p| {
                let (_, rest) = p.split_once("Send this to ")?;
                let (_, said) = rest.split_once(&agent)?;
                // A longer line goes in as a paste.
                Some(flat(said.split("\n</pasted_content").next()?))
            })
            .any(|said| {
                !said.is_empty()
                    && (text == said || (said.len() >= TYPED_PART && text.contains(&said)))
            })
            .then_some(())
    })
    .is_some()
}

/// What a transcript line holds of the person's own prompt: a `user`
/// record's text (a tool's result is none), or one queued mid-turn.
fn prompts(v: &Value) -> Vec<&str> {
    let content = match v.get("type").and_then(Value::as_str) {
        Some("user") => v.pointer("/message/content"),
        Some("attachment")
            if v.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") =>
        {
            v.pointer("/attachment/prompt")
        }
        _ => None,
    };
    match content {
        Some(Value::String(s)) => vec![s],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect(),
        _ => Vec::new(),
    }
}

/// The first answer `find` gives over the lines of `path`'s last `max`
/// bytes, newest first.
fn lines_back<T>(path: &Path, max: u64, find: impl Fn(&str) -> Option<T>) -> Option<T> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max))).ok()?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf).ok()?;
    buf.split(|b| *b == b'\n')
        .rev()
        .filter_map(|l| std::str::from_utf8(l).ok())
        .find_map(find)
}

/// How the notices name worker `id`: by its task (the last of its rows),
/// else by what its spawn said of it.
fn who(doc: Option<&Value>, id: &str, meta: &AgentMeta) -> String {
    let description = meta.description.as_deref();
    match reuse_hint::worker_tasks(doc, id, description).last() {
        Some(task) => format!("`{task}`'s worker {id}"),
        None => match description {
            Some(d) => format!("worker {id} (\"{d}\")"),
            None => format!("worker {id}"),
        },
    }
}

fn hold_line(who: &str, context: u64, max: u64, manager: bool) -> String {
    let fresh = if manager {
        "give it its own row (`giverny-manage plan`), its own brief and a fresh worker"
    } else {
        "give it to a fresh subagent, with its own brief"
    };
    format!(
        "Giverny: {who} carries {} context, over the {} reuse limit. If this is new work, \
         {fresh}. If it belongs to the worker's own task (an answer, a correction, stop, go \
         on), send the same message again: it goes through.",
        fmt_tokens(context),
        fmt_tokens(max)
    )
}

fn tell_line(who: &str, context: u64, max: u64, manager: bool) -> String {
    let fresh = if manager {
        "its own row and worker"
    } else {
        "a fresh subagent"
    };
    format!(
        "Giverny: {who} is still working and carries {} context (the reuse limit is {}). Your \
         message goes through; new work gets {fresh}.",
        fmt_tokens(context),
        fmt_tokens(max)
    )
}

/// A short stable name for a message: whom it goes to and its text.
fn key(id: &str, text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    text.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn read(file: &Path) -> Doc {
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Change `file` under its lock, as a session may send several messages at
/// once. Whether `change` made one and it was written.
fn edit(file: &Path, change: impl FnOnce(&mut Doc) -> bool) -> bool {
    let write = || -> Result<bool, String> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let _lock = Lock::take(file)?;
        let mut doc = read(file);
        if !change(&mut doc) {
            return Ok(false);
        }
        let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
        let json = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, file).map_err(|e| e.to_string())?;
        Ok(true)
    };
    write().unwrap_or_else(|e| {
        tracing::debug!("{} not written: {e}", file.display());
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    /// Session `s` with its transcript, workers and feeds.
    struct World(PathBuf);

    impl World {
        fn new(name: &str) -> World {
            let d =
                std::env::temp_dir().join(format!("giverny-send-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join("p/s/subagents")).unwrap();
            std::fs::create_dir_all(d.join("feeds")).unwrap();
            std::fs::write(d.join("p/s.jsonl"), "").unwrap();
            World(d)
        }

        fn feeds(&self) -> PathBuf {
            self.0.join("feeds")
        }

        /// A worker of `session`, its context last `context`.
        fn worker_in(&self, session: &str, id: &str, finished: bool, context: &[u64]) {
            let dir = self.0.join("p").join(session).join("subagents");
            std::fs::create_dir_all(&dir).unwrap();
            let meta = json!({"agentType": "general-purpose", "description": "the models page",
                "spawnDepth": 1, "toolUseId": format!("toolu_{id}"), "finished": finished});
            std::fs::write(dir.join(format!("agent-{id}.meta.json")), meta.to_string()).unwrap();
            let lines: String = context
                .iter()
                .map(|n| {
                    let l = json!({"type": "assistant", "message": {"role": "assistant",
                        "content": [], "usage": {"input_tokens": n, "output_tokens": 1}}});
                    format!("{l}\n")
                })
                .collect();
            std::fs::write(dir.join(format!("agent-{id}.jsonl")), lines).unwrap();
        }

        fn worker(&self, id: &str, finished: bool, context: u64) {
            self.worker_in("s", id, finished, &[context]);
        }

        fn say(&self, v: Value) {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(self.0.join("p/s.jsonl"))
                .unwrap();
            writeln!(f, "{v}").unwrap();
        }

        fn send(&self, to: &str, text: &str) -> Option<Say> {
            let payload = json!({"session_id": "s", "hook_event_name": "PreToolUse",
                "transcript_path": self.0.join("p/s.jsonl"), "tool_name": "SendMessage",
                "tool_input": {"to": to, "summary": "x", "message": text}});
            look(
                &send_of(&payload.to_string()).unwrap(),
                &Env {
                    feeds: &self.feeds(),
                    config: Some(&self.0.join("config.toml")),
                    probe: &Quiet,
                    now: crate::manage::now_ms(),
                },
            )
        }

        fn held(&self, to: &str, text: &str) -> String {
            match self.send(to, text) {
                Some(Say::Hold(why)) => why,
                other => panic!("not held: {other:?}"),
            }
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_message_to_a_heavy_worker_is_held_once() {
        let w = World::new("heavy");
        w.worker("a1", false, 305_000);
        let why = w.held("a1", "A second addition, from Ita");
        assert!(
            why.contains("worker a1 (\"the models page\") carries 305k context, over the 200k"),
            "{why}"
        );
        assert!(why.contains("a fresh subagent"), "{why}");
        assert!(!why.contains("giverny-manage"), "a plain session: {why}");
        // The same message passes, and is never held again.
        for _ in 0..3 {
            assert_eq!(w.send("a1", "A second addition, from Ita"), None);
        }
        // Another message, or the same to another worker, is its own.
        w.held("a1", "And a third");
        w.worker("a2", true, 250_000);
        w.held("a2", "A second addition, from Ita");
        assert_eq!(w.send("a1", "And a third"), None);
        assert_eq!(w.send("a2", "A second addition, from Ita"), None);
    }

    #[test]
    fn a_manager_is_sent_to_a_row_of_its_own() {
        let w = World::new("manager");
        crate::managers::mark(&w.feeds(), "s", None).unwrap();
        let doc = json!({"writer": crate::manage::WRITER, "session": "s",
            "aliases": ["old"], "rows": [
            {"key": "local-models", "stage": "running", "agent_id": "a1"}]});
        std::fs::write(crate::feed::feed_path(&w.feeds(), "s"), doc.to_string()).unwrap();
        w.worker("a1", false, 305_000);
        let why = w.held("a1", "more");
        assert!(
            why.contains("Giverny: `local-models`'s worker a1 carries"),
            "{why}"
        );
        assert!(why.contains("`giverny-manage plan`"), "{why}");
        // A worker of the manager's earlier session is its own too.
        w.worker_in("old", "o1", true, &[220_000]);
        w.held("o1", "more");
    }

    #[test]
    fn a_busy_light_worker_is_told_of_once_per_growth() {
        let w = World::new("busy");
        w.worker("a1", false, 120_000);
        let Some(Say::Tell(said)) = w.send("a1", "one") else {
            panic!("told");
        };
        assert!(
            said.contains("is still working and carries 120k context (the reuse limit is 200k)"),
            "{said}"
        );
        w.worker("a1", false, 160_000);
        assert_eq!(w.send("a1", "two"), None, "40k more");
        w.worker("a1", false, 171_000);
        assert!(matches!(w.send("a1", "three"), Some(Say::Tell(_))));
        // Compacted: it counts by its context now, and grows from there.
        w.worker_in("s", "a1", false, &[300_000, 30_000]);
        assert_eq!(w.send("a1", "four"), None);
        w.worker("a1", false, 81_000);
        assert!(matches!(w.send("a1", "five"), Some(Say::Tell(_))));
    }

    #[test]
    fn an_idle_light_worker_is_reused_in_silence() {
        let w = World::new("idle");
        w.worker("a1", true, 120_000);
        assert_eq!(w.send("a1", "next task"), None);
        // Killed, with a meta that never said so.
        w.worker("k1", false, 120_000);
        w.say(json!({"type": "user", "timestamp": "2099-01-01T00:00:00Z", "message": {"content":
            "<task-notification><task-id>k1</task-id><status>killed</status></task-notification>"}}));
        assert_eq!(w.send("k1", "go on"), None);
    }

    #[test]
    fn only_the_sessions_own_workers_count() {
        let w = World::new("others");
        w.worker_in("other", "b1", false, &[400_000]);
        for to in [
            "b1",
            "main",
            "giverny-61",
            "uds:/run/x.sock",
            "../other/b1",
            "Some session",
        ] {
            assert_eq!(w.send(to, "hi"), None, "{to}");
        }
        // A subagent's own message, a wait with no text, another tool.
        let p = |extra: Value| {
            let mut v = json!({"session_id": "s", "hook_event_name": "PreToolUse",
                "transcript_path": "/p/s.jsonl", "tool_name": "SendMessage",
                "tool_input": {"to": "a1", "message": "hi"}});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            send_of(&v.to_string())
        };
        assert!(p(json!({})).is_some());
        assert_eq!(p(json!({"agent_id": "a9"})), None);
        assert_eq!(p(json!({"tool_input": {"to": "a1"}})), None);
        assert_eq!(p(json!({"tool_name": "Bash"})), None);
        assert_eq!(p(json!({"hook_event_name": "PostToolUse"})), None);
    }

    #[test]
    fn a_worker_is_found_by_the_name_its_call_gave_it() {
        let w = World::new("named");
        w.worker("a1", false, 305_000);
        w.say(
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use",
            "id": "toolu_a1", "name": "Agent", "input": {"name": "models", "prompt": "x"}}]}}),
        );
        w.held("models", "one");
        w.held("models [3fa9c1]", "two");
        assert_eq!(w.send("a1", "one"), None, "the same worker and text");
        assert_eq!(w.send("model", "one"), None);
    }

    #[test]
    fn a_line_typed_in_the_workers_page_is_not_held() {
        let w = World::new("typed");
        w.worker("a1", false, 305_000);
        w.say(json!({"type": "user", "message": {"content":
            "Send this to acme#1's worker (agent a1): go on"}}));
        w.say(json!({"type": "attachment", "attachment": {"type": "queued_command", "prompt":
            "<pasted_content id=\"5\">\nSend this to the worker (agent a1): use the second\ntable, not the first\n</pasted_content id=\"5\">"}}));
        assert_eq!(w.send("a1", "go on"), None);
        assert_eq!(
            w.send("a1", "Use this: use the second table, not the first"),
            None
        );
        // Other words, or the same read out of a tool's result, are held.
        w.held("a1", "go on with a new page too");
        w.say(
            json!({"type": "user", "message": {"content": [{"type": "tool_result",
            "content": "Send this to the worker (agent a1): a whole new page for the app"}]}}),
        );
        w.held("a1", "a whole new page for the app");
    }

    #[test]
    fn a_hold_that_cannot_be_recorded_is_not_made() {
        let w = World::new("unwritable");
        w.worker("a1", false, 305_000);
        std::fs::write(w.feeds().join(DIR), "a file where the folder goes").unwrap();
        assert_eq!(w.send("a1", "more"), None);
    }

    #[test]
    fn the_limit_is_the_settings() {
        let w = World::new("limit");
        w.worker("a1", true, 120_000);
        assert_eq!(w.send("a1", "x"), None);
        std::fs::write(
            w.0.join("config.toml"),
            "[management_panel.workers]\nreuse_max_tokens = 100000\n",
        )
        .unwrap();
        assert!(w.held("a1", "x").contains("over the 100k reuse limit"));
    }
}
