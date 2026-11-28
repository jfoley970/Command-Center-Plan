//! Voice commands from a Pocket recorder (heypocket.com).
//!
//! Press record, say "Command Center, remind me to call Dana at 3 PM", stop.
//! Once Pocket has transcribed the recording, this module finds every command
//! that follows the wake phrase and turns it into a todo, a reminder, a new
//! project or an agent request. Recordings arrive two ways, and both may be on at once:
//!
//! - Polling: the backend lists new recordings every two minutes with the
//!   Pocket API key. Works anywhere, including the desktop app.
//! - Webhook: on the server, Pocket can POST to `/hooks/pocket` the moment a
//!   transcript is ready. Requests are verified with Pocket's HMAC signature.
//!
//! Simple commands are read with fixed rules. When the rules can't tell what a
//! command means (or when a reminder has no time they recognise), the local
//! model in Ollama reads it instead, so the words never leave the server.
//! Without Ollama the rules' best guess stands.
//!
//! When the wake phrase is an agent's name ("Cortana"), she takes whatever the
//! rules can't place, and saying her name in the middle or at the end of a
//! recording hands her the whole recording to file its todos and reminders.
//!
//! Otherwise only recordings that start with the wake phrase are acted on, and only the
//! command words are stored. Transcripts of every other recording are read,
//! found to hold no command, and dropped; their ids are kept for 30 days so the
//! same recording isn't read twice.

use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone, Utc};
use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, LazyLock, Mutex};

use crate::secrets::{POCKET_KEY, POCKET_WEBHOOK_SECRET};
use crate::{commands, db, ollama, providers, Core};

const API_URL: &str = "https://public.heypocketai.com/api/v1/public/recordings";
const POLL_SECS: u64 = 120;
const PAGE_SIZE: u32 = 50;
const MAX_PAGES: u32 = 5;
/// A recording without a transcript yet is retried for this long.
const TRANSCRIPT_WAIT_HOURS: i64 = 6;
/// Pocket's signature timestamp must be this fresh, so a captured request can't be replayed later.
const WEBHOOK_MAX_AGE_MS: i64 = 5 * 60 * 1000;
/// Longest todo, reminder or project title kept; anything past this was
/// probably not meant as one.
const MAX_COMMAND_CHARS: usize = 500;
/// Longest request handed to an AI. A question dictated to Claude can run on.
const MAX_REQUEST_CHARS: usize = 4000;
/// Names that may open a recording in place of the wake phrase ("Claude, ...").
/// "Local", "Ollama" and "Copilot" are left out: the first starts too many
/// ordinary sentences, and the others can't answer on their own.
const NAME_WAKE_PROVIDERS: &[&str] = &["claude", "chatgpt", "gpt", "openai", "grok", "cursor"];

pub const DEFAULT_WAKE: &str = "command center";

const SET_WAKE: &str = "pocket_wake";
const SET_AUTO: &str = "pocket_auto";
const SET_SINCE: &str = "pocket_since";
const SET_AI: &str = "pocket_ai";
const SET_AI_MODEL: &str = "pocket_ai_model";
const SET_TRIGGERS: &str = "pocket_triggers";
const MAX_TRIGGERS: usize = 20;
/// How long a local model may take over one command (it may have to load first).
const AI_TIMEOUT_SECS: u64 = 120;

// ---------- Storage ----------

#[derive(Serialize, Clone, Debug)]
pub struct Command {
    pub id: i64,
    pub recording_id: String,
    pub recorded_at: Option<String>,
    /// The words after the wake phrase, as transcribed.
    pub heard: String,
    /// "todo", "reminder", "project" or "agent".
    pub kind: String,
    pub title: String,
    pub due_at: Option<String>,
    /// For agent requests: "agent:<id>" or "provider:<id>".
    pub target: String,
    /// Who handles an agent request, for display. For a new project, the
    /// project it should sit under, as spoken.
    pub target_name: String,
    /// "pending", "done", "dismissed" or "error".
    pub status: String,
    pub result: String,
    pub created_at: String,
    /// "rules" or "local" (the local model read it).
    pub via: String,
    /// Where to see the outcome in the app, such as "#agents/2" for an agent's chat.
    pub link: String,
}

const COLS: &str = "id, recording_id, recorded_at, heard, kind, title, due_at, target, target_name, status, result, created_at, via, link";

fn from_row(r: &Row) -> rusqlite::Result<Command> {
    Ok(Command {
        id: r.get(0)?,
        recording_id: r.get(1)?,
        recorded_at: r.get(2)?,
        heard: r.get(3)?,
        kind: r.get(4)?,
        title: r.get(5)?,
        due_at: r.get(6)?,
        target: r.get(7)?,
        target_name: r.get(8)?,
        status: r.get(9)?,
        result: r.get(10)?,
        created_at: r.get(11)?,
        via: r.get(12)?,
        link: r.get(13)?,
    })
}

pub fn list(conn: &Connection, limit: i64) -> rusqlite::Result<Vec<Command>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM pocket_commands ORDER BY status != 'pending', id DESC LIMIT ?1"
    ))?;
    let rows = stmt.query_map([limit], from_row)?;
    rows.collect()
}

fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<Command>> {
    conn.query_row(&format!("SELECT {COLS} FROM pocket_commands WHERE id = ?1"), [id], from_row).optional()
}

fn finish(conn: &Connection, id: i64, status: &str, result: &str, link: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE pocket_commands SET status = ?2, result = ?3, link = ?4 WHERE id = ?1", params![id, status, result, link])?;
    Ok(())
}

/// Marks a recording as read. Returns false if it already was, so a recording
/// that arrives by webhook and by polling at the same time runs only once.
fn claim(conn: &Connection, recording_id: &str) -> rusqlite::Result<bool> {
    let n = conn.execute(
        "INSERT OR IGNORE INTO pocket_seen (recording_id, seen_at) VALUES (?1, ?2)",
        params![recording_id, db::now()],
    )?;
    Ok(n == 1)
}

fn is_seen(conn: &Connection, recording_id: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM pocket_seen WHERE recording_id = ?1", [recording_id], |_| Ok(()))
        .optional()
        .map(|r| r.is_some())
}

fn prune_seen(conn: &Connection) -> rusqlite::Result<()> {
    let cutoff = (Utc::now() - Duration::days(30)).to_rfc3339();
    conn.execute("DELETE FROM pocket_seen WHERE seen_at < ?1", [cutoff])?;
    Ok(())
}

// ---------- Options ----------

/// Which commands run without a tap.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Auto {
    /// Todos, new projects and timed reminders run at once; agent requests wait for approval.
    Tasks,
    /// Agent requests run too.
    All,
    /// Everything waits for approval.
    None,
}

impl Auto {
    fn parse(s: Option<String>) -> Self {
        match s.as_deref() {
            Some("all") => Auto::All,
            Some("none") => Auto::None,
            _ => Auto::Tasks,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Auto::Tasks => "tasks",
            Auto::All => "all",
            Auto::None => "none",
        }
    }
    /// `background` says the request goes to an agent that changes things on
    /// its own (Cursor works on a repository), so it still waits for a tap
    /// unless everything runs. A question to a chat AI only gets an answer, so
    /// it runs at once like a todo.
    fn runs(self, p: &Parsed, background: bool) -> bool {
        match p.kind.as_str() {
            "reminder" if p.due_at.is_none() => false,
            "agent" if background => self == Auto::All,
            _ => self != Auto::None,
        }
    }
}

fn setting(conn: &Connection, key: &str) -> Option<String> {
    db::get_setting(conn, key).ok().flatten().filter(|v| !v.trim().is_empty())
}

fn ai_on(conn: &Connection) -> bool {
    setting(conn, SET_AI).as_deref() != Some("off")
}

pub fn set_options(core: &Core, wake: &str, auto: Auto, ai: bool, ai_model: &str) -> Result<(), String> {
    let wake = wake.trim();
    if words(wake).is_empty() {
        return Err("The wake phrase needs at least one word.".into());
    }
    if wake.len() > 40 {
        return Err("Keep the wake phrase short, a word or two.".into());
    }
    let conn = core.db.0.lock().unwrap();
    db::set_setting(&conn, SET_WAKE, wake).map_err(|e| e.to_string())?;
    db::set_setting(&conn, SET_AUTO, auto.as_str()).map_err(|e| e.to_string())?;
    db::set_setting(&conn, SET_AI, if ai { "local" } else { "off" }).map_err(|e| e.to_string())?;
    db::set_setting(&conn, SET_AI_MODEL, ai_model.trim()).map_err(|e| e.to_string())?;
    drop(conn);
    core.changed("pocket-changed");
    Ok(())
}

// ---------- Trigger words ----------

/// A word you choose and what it does when a recording (or a command after the
/// wake phrase) opens with it: "Jeeves, ..." asks Claude, "Note, ..." adds a todo.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Trigger {
    pub word: String,
    /// `provider:<id>`, `agent:<id>`, or one of `todo`, `reminder`, `project`.
    pub target: String,
    /// What the target is called, filled in when saved, for display.
    #[serde(default)]
    pub target_name: String,
}

pub fn triggers(conn: &Connection) -> Vec<Trigger> {
    setting(conn, SET_TRIGGERS).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Checks and saves the whole list. Each word must be new, and each target
/// must be something that can run.
pub fn set_triggers(core: &Core, list: Vec<Trigger>) -> Result<Vec<Trigger>, String> {
    if list.len() > MAX_TRIGGERS {
        return Err(format!("Keep it to {MAX_TRIGGERS} trigger words."));
    }
    let conn = core.db.0.lock().unwrap();
    let wake = norm(&setting(&conn, SET_WAKE).unwrap_or_else(|| DEFAULT_WAKE.into()));
    let agents = db::list_agents(&conn).map_err(|e| e.to_string())?;
    let mut seen = vec![];
    let mut out = vec![];
    for t in list {
        let word = tidy(&t.word);
        let key = norm(&word);
        if key.is_empty() {
            return Err("Each trigger needs a word.".into());
        }
        if word.len() > 40 || words(&word).len() > 3 {
            return Err(format!("\"{word}\" is long for a trigger. Keep it to a word or two."));
        }
        if key == wake {
            return Err(format!("\"{word}\" is already your wake phrase."));
        }
        if seen.contains(&key) {
            return Err(format!("\"{word}\" is listed twice."));
        }
        seen.push(key);
        let target_name = match t.target.split_once(':') {
            Some(("provider", id)) => match providers::find(id) {
                Some(p) if p.unavailable.is_none() => p.name.to_string(),
                Some(p) => return Err(format!("{} can't take requests yet.", p.name)),
                None => return Err("That AI isn't one the Command Center knows.".into()),
            },
            Some(("agent", id)) => agents
                .iter()
                .find(|a| id.parse() == Ok(a.id))
                .map(|a| a.name.clone())
                .ok_or("That agent no longer exists.")?,
            None if t.target == "todo" => "New todo".into(),
            None if t.target == "reminder" => "New reminder".into(),
            None if t.target == "project" => "New project".into(),
            _ => return Err(format!("Pick what \"{word}\" should do.")),
        };
        out.push(Trigger { word, target: t.target, target_name });
    }
    db::set_setting(&conn, SET_TRIGGERS, &serde_json::to_string(&out).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    drop(conn);
    core.changed("pocket-changed");
    Ok(out)
}

/// The trigger a command opens with, and the words after it.
fn match_trigger<'a>(text: &str, triggers: &'a [Trigger]) -> Option<(&'a Trigger, String)> {
    let ws = words(text);
    triggers
        .iter()
        .filter_map(|t| {
            let tw = words(&t.word);
            let n = tw.len();
            let hit = n > 0 && ws.len() >= n && ws[..n].iter().map(|(_, w)| w).eq(tw.iter().map(|(_, w)| w));
            hit.then(|| {
                let from = ws.get(n).map_or(text.len(), |(s, _)| *s);
                (n, t, tidy(&text[from..]))
            })
        })
        .max_by_key(|(n, _, _)| *n)
        .map(|(_, t, rest)| (t, rest))
}

/// Called when a key or webhook secret is first saved: only recordings made
/// from now on are read, so connecting doesn't replay old ones.
pub fn mark_connected(core: &Core) -> Result<(), String> {
    let conn = core.db.0.lock().unwrap();
    if setting(&conn, SET_SINCE).is_none() {
        db::set_setting(&conn, SET_SINCE, &Utc::now().to_rfc3339()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ---------- Finding commands in a transcript ----------

/// Lowercase words without punctuation, keeping where each started in the text.
fn words(text: &str) -> Vec<(usize, String)> {
    let mut out = vec![];
    let mut start = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        let part_of_word = c.is_alphanumeric() || c == '\'';
        match (part_of_word, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                let w: String = text[s..i].chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
                // Pocket may spell it either way.
                let w = if w == "centre" { "center".to_string() } else { w };
                if !w.is_empty() {
                    out.push((s, w));
                }
                start = None;
            }
            _ => {}
        }
    }
    out
}

/// Every command in a transcript. The recording must open with the wake phrase
/// (a word or two such as "OK" or "hey" before it is fine); each later "Command
/// Center" starts another command.
/// How transcription tends to mishear a name, for the names people give
/// their assistant. Each entry is the name, then what it may come out as.
const SOUND_ALIKES: &[(&str, &[&str])] = &[
    ("cortana", &["kortana", "cortanna", "katana", "cortina", "quartana", "cotana", "cortona", "kotana", "katanna", "courtana"]),
    ("jarvis", &["jarvas", "jervis", "javis", "jarves"]),
];

/// Whether a heard word is the wanted one: the same, a known mishearing of
/// it, or (for longer names) one letter off.
fn sounds_like(heard: &str, want: &str) -> bool {
    heard == want
        || SOUND_ALIKES.iter().any(|(name, alikes)| *name == want && alikes.contains(&heard))
        || (want.chars().count() >= 6 && one_edit(heard, want))
}

/// One letter added, dropped or changed.
fn one_edit(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (short, long) = if a.len() <= b.len() { (&a, &b) } else { (&b, &a) };
    if long.len() - short.len() > 1 {
        return false;
    }
    let lead = short.iter().zip(long.iter()).take_while(|(x, y)| x == y).count();
    if short.len() == long.len() {
        lead == short.len() || short[lead + 1..] == long[lead + 1..]
    } else {
        short[lead..] == long[lead + 1..]
    }
}

/// The agent the wake phrase names, if any: with the wake phrase "Cortana"
/// and an agent called Cortana, she takes whatever the rules can't place.
pub fn wake_agent(wake: &str, agents: &[(i64, String)]) -> Option<(i64, String)> {
    let w = norm(wake);
    agents.iter().find(|(_, name)| !w.is_empty() && norm(name) == w).cloned()
}

/// Sends a command the rules only guessed at, and app questions meant for
/// Local AI, to the agent the wake phrase names. Clear commands stay as they are.
/// The agent gets the words as said, so "remind me ... after lunch" keeps its "remind me".
pub fn to_wake_agent(p: Parsed, heard: &str, agent: Option<&(i64, String)>) -> Parsed {
    let Some((id, name)) = agent else { return p };
    if !p.sure || p.target == "provider:local" {
        let title = capitalize(&tidy(heard));
        return Parsed { kind: "agent".into(), title, due_at: None, target: format!("agent:{id}"), target_name: name.clone(), sure: true };
    }
    p
}

/// Whether the wake phrase is said anywhere in the recording, not just at the start.
pub fn mentions(transcript: &str, wake: &str) -> bool {
    let wake: Vec<String> = words(wake).into_iter().map(|(_, w)| w).collect();
    let ws = words(transcript);
    !wake.is_empty() && ws.windows(wake.len()).any(|win| win.iter().zip(&wake).all(|((_, w), want)| sounds_like(w, want)))
}

/// Longest recording handed over whole for action items, about 2k tokens, so
/// it fits Local AI's 8k context with the tools and their results.
const MAX_RECORDING_CHARS: usize = 8000;
/// Marks an action-items request. Other people's words are in the recording,
/// so such a run is offered only the todo and reminder tools, and nothing is
/// learned from it.
pub const ACTION_ITEMS_MARK: &str = "Master Chief named you in this recording.";

/// What the wake agent is asked when it's named in the middle or at the end
/// of a recording: read all of it and file what needs doing (James, 2026-11-02).
pub fn action_items_request(transcript: &str, name: &str) -> String {
    let text: String = transcript.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = text.chars().count() > MAX_RECORDING_CHARS;
    let text: String = text.chars().take(MAX_RECORDING_CHARS).collect();
    format!(
        "{name}, {ACTION_ITEMS_MARK} Read it and add his todos, reminders and action items: \
         add_todo for each thing he or his team needs to do, add_reminder for anything tied to a time. \
         Only add what is clearly a task for him, once each, in a few words; skip small talk and things already done. \
         Then list what you added.\n\nRecording{}:\n“{text}”",
        if cut { " (the start of it)" } else { "" }
    )
}

pub fn extract(transcript: &str, wake: &str) -> Vec<String> {
    let wake: Vec<String> = words(wake).into_iter().map(|(_, w)| w).collect();
    let ws = words(transcript);
    if wake.is_empty() {
        return vec![];
    }
    // Also accept the phrase run together, such as "commandcenter".
    let joined = wake.concat();
    let match_at = |i: usize| -> Option<usize> {
        if ws.len() >= i + wake.len() && ws[i..i + wake.len()].iter().zip(wake.iter()).all(|((_, w), want)| sounds_like(w, want)) {
            Some(wake.len())
        } else if wake.len() > 1 && ws.get(i).is_some_and(|(_, w)| *w == joined) {
            Some(1)
        } else {
            None
        }
    };
    let Some((first, len)) = (0..ws.len().min(3)).find_map(|i| match_at(i).map(|n| (i, n))) else {
        return vec![];
    };

    // Byte ranges of each command: from after one wake phrase to the next.
    let mut bounds = vec![];
    let mut cmd_start = first + len;
    let mut i = cmd_start;
    while i < ws.len() {
        // A later wake phrase starts a new command only at the start of a
        // sentence: "..., uh, Cortana, the Grok integration" is one thought.
        let new_sentence = i > 0 && transcript[ws[i - 1].0..ws[i].0].contains(['.', '?', '!']);
        if let Some(n) = match_at(i).filter(|_| new_sentence) {
            bounds.push((cmd_start, i));
            cmd_start = i + n;
            i = cmd_start;
        } else {
            i += 1;
        }
    }
    bounds.push((cmd_start, ws.len()));

    bounds
        .into_iter()
        .filter(|(a, b)| a < b)
        .map(|(a, b)| {
            let from = ws[a].0;
            let to = ws.get(b).map_or(transcript.len(), |(s, _)| *s);
            tidy(&transcript[from..to]).chars().take(MAX_REQUEST_CHARS).collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// A recording that opens with an AI's or agent's name instead of the wake
/// phrase ("Claude, what should I cook tonight?") is one request to it, the
/// whole recording long. A word such as "hey" or "OK" before the name is fine.
pub fn name_led(transcript: &str, agents: &[(i64, String)], triggers: &[Trigger]) -> Option<String> {
    let ws = words(transcript);
    let skip = ws.iter().take_while(|(_, w)| ["hey", "ok", "okay", "hi", "yo"].contains(&w.as_str())).count().min(2);
    let (from, first) = ws.get(skip)?;
    let text = tidy(&transcript[*from..]).chars().take(MAX_REQUEST_CHARS).collect::<String>();
    let names_agent = agents.iter().any(|(_, name)| {
        let n = words(name);
        !n.is_empty() && ws.len() > skip + n.len() && ws[skip..skip + n.len()].iter().map(|(_, w)| w).eq(n.iter().map(|(_, w)| w))
    });
    let names_provider = NAME_WAKE_PROVIDERS.contains(&first.as_str()) && ws.len() > skip + 1;
    let names_trigger = match_trigger(&text, triggers).is_some_and(|(_, rest)| !rest.is_empty());
    (names_agent || names_provider || names_trigger).then_some(text)
}

fn tidy(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    s.trim_matches(|c: char| !c.is_alphanumeric() && c != '?' && c != ')' && c != '"' && c != '\'').to_string()
}

/// The start of `s` on one line, at most `max` characters, for a notification.
fn preview(s: &str, max: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match one_line.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", one_line[..at].trim_end()),
        None => one_line,
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

// ---------- Working out what a command means ----------

#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub kind: String,
    pub title: String,
    pub due_at: Option<String>,
    pub target: String,
    pub target_name: String,
    /// False when the rules only guessed (an unrecognised command became a
    /// todo, or a reminder has no time), so the local model should read it.
    pub sure: bool,
}

static REMIND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:please\s+)?(?:remind\s+me|(?:set|create|add)\s+(?:a\s+)?reminder|reminder)\b[\s,:.\-]*(?:(?:to|that|about)\s+)?").unwrap()
});
static TODO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:add|create|new|make)\s+(?:a\s+|an\s+|new\s+)?)?(?:to[\s\-]?do|task)(?:\s+item)?\b[\s,:.\-]*(?:(?:to|that)\s+)?").unwrap()
});
static PROJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:please\s+)?(?:(?:create|make|start(?:\s*up)?|add|set\s+up|open|begin)\s+(?:a\s+|an\s+)?(?:new\s+)?|new\s+)(?:sub[\s\-]?)?project\b[\s,:.\-]*(?:(?:called|named|titled|for)\s+)?").unwrap()
});
/// "create a website redesign project"
static NAMED_PROJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:please\s+)?(?:create|make|start|set\s+up|begin)\s+(?:a\s+|an\s+)?(?:new\s+)?(.+?)\s+(?:sub[\s\-]?)?project$").unwrap()
});
/// "... under the Homelab project", for a sub-project.
static UNDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:under|inside|within|beneath)\s+(?:the\s+|my\s+)?(.+?)(?:\s+project)?$").unwrap()
});
static ADD_TO_LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^add\s+(.+?)\s+to\s+(?:my\s+|the\s+)?(?:to[\s\-]?do\s+|task\s+)?list$").unwrap());
/// A question or request about what's in the app ("what's due today?", "any
/// UniFi alerts?", "can you snooze the Dana reminder?"). These go to Local AI,
/// which can look things up and change them, instead of becoming a todo.
static APP_ASK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:hey|ok|okay|so|and|please)[\s,]+)?(?:what|which|who|when|where|why|how|is|are|am|was|were|can|could|would|will|should|any|anything|do\s+(?:i|we|you)|does|did|have\s+(?:i|we|you)|has|show|list|read|give|tell|check|find|look|delete|remove|reschedule|move|rename|change|start|stop|pause|resume)\b").unwrap()
});
static APP_NOUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:to[\s\-]?dos?|tasks?|remind(?:er|ers)?|projects?|pomodoros?|focus\s+timer|timer|alerts?|atera|unifi|sites?|inbox|e-?mails?|mail|outlook|flagged|pocket|recordings?|agenda|due|overdue|(?:my|the)\s+list)\b").unwrap()
});
/// Verbs that only make sense about something already in the app, so they
/// need no noun: "mark the domain renewal done".
static ITEM_VERB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:please|can\s+you|could\s+you)\s+)?(?:mark|snooze|reopen|un[\s\-]?check|check\s+off|cross\s+off|tick\s+off)\b").unwrap()
});

/// Whether a command is a question or request about the app's own data.
pub fn about_app(text: &str) -> bool {
    ITEM_VERB.is_match(text) || (APP_ASK.is_match(text) && APP_NOUN.is_match(text)) || (text.ends_with('?') && APP_NOUN.is_match(text))
}

static ASK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:ask|tell|have)\s+").unwrap());
static IN_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bin\s+(half\s+an\s+hour|an?|\d+|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|fifteen|twenty|thirty|forty[\s\-]five|forty|fifty|ninety)\s*(minutes?|mins?|hours?|hrs?|days?)?\b").unwrap()
});
static AT_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b(today|tomorrow|tonight)\s+)?\bat\s+(noon|midnight|\d{1,2})(?::(\d{2}))?\s*(a\.?\s?m\.?|p\.?\s?m\.?)?(?:\s+(today|tomorrow|tonight))?").unwrap()
});
static DAY_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(tomorrow|tonight)(?:\s+(morning|afternoon|evening))?\b").unwrap());

fn number(word: &str) -> Option<i64> {
    let w = word.to_lowercase().replace('-', " ");
    let w = w.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(match w.as_str() {
        "a" | "an" | "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        "fifteen" => 15,
        "twenty" => 20,
        "thirty" => 30,
        "forty" => 40,
        "forty five" => 45,
        "fifty" => 50,
        "ninety" => 90,
        _ => w.parse().ok()?,
    })
}

fn local_at(day: chrono::NaiveDate, h: u32, m: u32) -> Option<DateTime<Local>> {
    Local.from_local_datetime(&day.and_time(NaiveTime::from_hms_opt(h, m, 0)?)).earliest()
}

/// Finds a spoken time in a reminder and returns it with the text minus the time.
fn when(text: &str, now: DateTime<Local>) -> (Option<DateTime<Local>>, String) {
    let cut = |m: regex::Match| format!("{} {}", &text[..m.start()], &text[m.end()..]);

    if let Some(c) = IN_TIME.captures(text) {
        let amount = c.get(1).unwrap().as_str();
        let unit = c.get(2).map(|u| u.as_str().to_lowercase());
        let minutes = if amount.to_lowercase().starts_with("half") {
            Some(30)
        } else {
            number(amount).and_then(|n| match unit.as_deref() {
                Some(u) if u.starts_with("min") => Some(n),
                Some(u) if u.starts_with('h') => Some(n * 60),
                Some(u) if u.starts_with('d') => Some(n * 60 * 24),
                _ => None,
            })
        };
        if let Some(min) = minutes.filter(|m| (1..=60 * 24 * 60).contains(m)) {
            return (Some(now + Duration::minutes(min)), cut(c.get(0).unwrap()));
        }
    }

    if let Some(c) = AT_TIME.captures(text) {
        let day_word = c.get(1).or(c.get(5)).map(|d| d.as_str().to_lowercase());
        let hour_word = c.get(2).unwrap().as_str().to_lowercase();
        let minute: u32 = c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        let meridiem = c.get(4).map(|m| m.as_str().to_lowercase().starts_with('p'));
        let hour: Option<u32> = match hour_word.as_str() {
            "noon" => Some(12),
            "midnight" => Some(0),
            h => h.parse::<u32>().ok().map(|h| match meridiem {
                Some(true) if h < 12 => h + 12,
                Some(false) if h == 12 => 0,
                // "at 3" means the afternoon; nobody sets a 3 AM reminder by voice.
                None if (1..=7).contains(&h) => h + 12,
                None if day_word.as_deref() == Some("tonight") && h < 12 => h + 12,
                _ => h,
            }),
        };
        if let Some(hour) = hour.filter(|h| *h < 24 && minute < 60) {
            let today = now.date_naive();
            let day = match day_word.as_deref() {
                Some("tomorrow") => today.succ_opt().unwrap_or(today),
                _ => today,
            };
            if let Some(mut at) = local_at(day, hour, minute) {
                if at <= now && day_word.is_none() {
                    at += Duration::days(1);
                }
                return (Some(at), cut(c.get(0).unwrap()));
            }
        }
    }

    if let Some(c) = DAY_ONLY.captures(text) {
        let tomorrow = c.get(1).unwrap().as_str().eq_ignore_ascii_case("tomorrow");
        let hour = match (tomorrow, c.get(2).map(|p| p.as_str().to_lowercase())) {
            (_, Some(p)) if p == "afternoon" => 14,
            (_, Some(p)) if p == "evening" => 18,
            (false, _) => 19,
            _ => 9,
        };
        let today = now.date_naive();
        let day = if tomorrow { today.succ_opt().unwrap_or(today) } else { today };
        if let Some(at) = local_at(day, hour, 0).filter(|at| *at > now) {
            return (Some(at), cut(c.get(0).unwrap()));
        }
    }

    (None, text.to_string())
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

const ALIASES: &[(&str, &str)] = &[
    ("claude", "claude"),
    ("chatgpt", "chatgpt"),
    ("gpt", "chatgpt"),
    ("openai", "chatgpt"),
    ("grok", "grok"),
    ("cursor", "cursor"),
    ("copilot", "copilot"),
    ("local", "local"),
    ("ollama", "local"),
];

/// Matches the start of a command against agent names, then provider names,
/// like the dashboard's ask box does with "grok: ..." and "Daily Planner, ...".
fn route(text: &str, agents: &[(i64, String)]) -> Option<(String, String, String)> {
    let ws = words(text);
    let rest_after = |n: usize| -> String {
        let from = ws.get(n).map_or(text.len(), |(s, _)| *s);
        let rest = tidy(&text[from..]);
        rest.strip_prefix("to ").map(str::to_string).unwrap_or(rest)
    };
    let mut best: Option<(usize, i64, &String)> = None;
    for (id, name) in agents {
        let n = words(name).len();
        if n == 0 || n > ws.len() {
            continue;
        }
        let spoken: String = ws[..n].iter().map(|(_, w)| w.as_str()).collect();
        if spoken == norm(name) && best.is_none_or(|(len, _, _)| n > len) {
            best = Some((n, *id, name));
        }
    }
    if let Some((n, id, name)) = best {
        return Some((format!("agent:{id}"), name.clone(), rest_after(n)));
    }
    let first = ws.first()?;
    let (_, provider) = ALIASES.iter().find(|(alias, _)| *alias == first.1)?;
    let name = providers::find(provider).map_or(*provider, |p| p.name);
    Some((format!("provider:{provider}"), name.to_string(), rest_after(1)))
}

/// Decides what a spoken command is. Anything that isn't clearly a reminder,
/// a new project or an agent request becomes a todo, the same as Enter in the command bar.
pub fn parse(command: &str, agents: &[(i64, String)], now: DateTime<Local>) -> Parsed {
    parse_with(command, agents, &[], now)
}

/// [`parse`], with your trigger words read first.
pub fn parse_with(command: &str, agents: &[(i64, String)], triggers: &[Trigger], now: DateTime<Local>) -> Parsed {
    let text = tidy(command);
    if let Some((t, rest)) = match_trigger(&text, triggers) {
        if !rest.is_empty() {
            // The kinds reuse the rules by saying what the trigger stands for.
            let rest = rest.strip_prefix("to ").unwrap_or(&rest);
            match t.target.as_str() {
                "todo" => return parse(&format!("add a todo {rest}"), agents, now),
                "reminder" => return parse(&format!("remind me {rest}"), agents, now),
                "project" => return parse(&format!("new project {rest}"), agents, now),
                target => {
                    return Parsed {
                        kind: "agent".into(),
                        title: capitalize(rest),
                        due_at: None,
                        target: target.to_string(),
                        target_name: t.target_name.clone(),
                        sure: true,
                    }
                }
            }
        }
    }
    // "add a todo to call Bob tomorrow" is due tomorrow. Unclear commands keep
    // their words as they are; the local model may find a date in them.
    let todo = |title: &str, sure: bool| {
        let (due, title) = if sure { when(title, now) } else { (None, title.to_string()) };
        let title = tidy(&title);
        Parsed {
            kind: "todo".into(),
            title: capitalize(tidy(title.strip_prefix("to ").unwrap_or(&title)).as_str()),
            due_at: due.map(|a| a.with_timezone(&Utc).to_rfc3339()),
            target: String::new(),
            target_name: String::new(),
            sure,
        }
    };

    // A command that opens with an AI's or agent's name is a request to it,
    // whatever it says next: "Claude, remind me how DNS works" asks Claude.
    if let Some((target, target_name, rest)) = route(&text, agents) {
        if !rest.is_empty() {
            return Parsed { kind: "agent".into(), title: capitalize(&rest), due_at: None, target, target_name, sure: true };
        }
    }

    if let Some(m) = REMIND.find(&text) {
        let (at, rest) = when(&text[m.end()..], now);
        let rest = tidy(&rest);
        let rest = rest.strip_prefix("to ").unwrap_or(&rest);
        return Parsed {
            kind: "reminder".into(),
            title: capitalize(tidy(rest).as_str()),
            due_at: at.map(|a| a.with_timezone(&Utc).to_rfc3339()),
            target: String::new(),
            target_name: String::new(),
            sure: at.is_some(),
        };
    }
    if let Some(c) = ADD_TO_LIST.captures(&text) {
        return todo(c.get(1).unwrap().as_str(), true);
    }
    if let Some(m) = TODO.find(&text) {
        if m.end() < text.len() {
            return todo(&text[m.end()..], true);
        }
    }
    let project = |name: &str| {
        let (name, parent) = match UNDER.captures(name) {
            Some(c) => (&name[..c.get(0).unwrap().start()], tidy(c.get(1).unwrap().as_str())),
            None => (name, String::new()),
        };
        Parsed {
            kind: "project".into(),
            title: capitalize(&tidy(name)),
            due_at: None,
            target: String::new(),
            target_name: parent,
            sure: true,
        }
    };
    if let Some(m) = PROJECT.find(&text) {
        if m.end() < text.len() {
            return project(&text[m.end()..]);
        }
    }
    if let Some(c) = NAMED_PROJECT.captures(&text) {
        return project(c.get(1).unwrap().as_str());
    }
    let asked = ASK.find(&text).map_or(text.as_str(), |m| &text[m.end()..]);
    if let Some((target, target_name, rest)) = route(asked, agents) {
        if !rest.is_empty() {
            return Parsed { kind: "agent".into(), title: capitalize(&rest), due_at: None, target, target_name, sure: true };
        }
    }
    // Only Local AI has the app's tools, so questions and changes about todos,
    // reminders, alerts and the like go to it, whoever is on screen.
    if about_app(&text) {
        return local_ai(&text);
    }
    todo(&text, false)
}

/// A request for Local AI, which works with the app's own data.
fn local_ai(text: &str) -> Parsed {
    let name = providers::find("local").map_or("Local AI", |p| p.name);
    Parsed {
        kind: "agent".into(),
        title: capitalize(text),
        due_at: None,
        target: "provider:local".into(),
        target_name: name.into(),
        sure: true,
    }
}

// ---------- The local model, for commands the rules can't place ----------

fn ai_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "kind": { "type": "string", "enum": ["todo", "reminder", "project", "agent"] },
            "title": { "type": "string" },
            "remind_at": { "type": "string" },
            "agent": { "type": "string" },
            "parent": { "type": "string" }
        },
        "required": ["kind", "title", "remind_at", "agent", "parent"]
    })
}

fn ai_prompt(agents: &[(i64, String)], now: DateTime<Local>) -> String {
    let mut names: Vec<String> = agents.iter().map(|(_, n)| n.clone()).collect();
    names.extend(["Claude", "ChatGPT", "Grok", "Cursor", "Local AI"].map(String::from));
    format!(
        "You read one spoken command Master Chief gave his personal command center app and say what it should do. \
         Reply with JSON only.\n\
         - kind \"reminder\": he wants to be alerted at a time. remind_at is that local time as YYYY-MM-DDTHH:MM.\n\
         - kind \"project\": he wants a new project made in his project list. title is the project's name only. \
         If he says it goes under another project, parent is that project's name.\n\
         - kind \"agent\": he is asking one of these AI agents to do something: {}. agent is that name. \
         A question about his todos, reminders, projects, alerts, sites, mail or recordings, or a request to change, \
         finish, move, snooze or delete one that already exists, goes to agent \"Local AI\", with title his request as he said it.\n\
         - kind \"todo\": anything else he needs to do. If he says when it is due, remind_at is that local time.\n\
         title is a short task in his words, without the time or the agent's name, starting with a capital letter. \
         Leave remind_at, agent and parent empty when they don't apply.\n\
         It is now {} ({}).",
        names.join(", "),
        now.format("%Y-%m-%dT%H:%M"),
        now.format("%A"),
    )
}

/// Turns the model's answer into a command, checking everything it says.
/// None if the answer is unusable, so the rules' guess stands.
fn from_ai(v: &Value, agents: &[(i64, String)], now: DateTime<Local>) -> Option<Parsed> {
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    let title = capitalize(&tidy(field("title")));
    if title.is_empty() {
        return None;
    }
    let at = chrono::NaiveDateTime::parse_from_str(field("remind_at"), "%Y-%m-%dT%H:%M")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(field("remind_at"), "%Y-%m-%dT%H:%M:%S"))
        .ok()
        .and_then(|t| Local.from_local_datetime(&t).earliest())
        .filter(|t| *t > now)
        .map(|a| a.with_timezone(&Utc).to_rfc3339());
    let base = Parsed { kind: "todo".into(), title, due_at: None, target: String::new(), target_name: String::new(), sure: true };
    match field("kind") {
        "reminder" => Some(Parsed { kind: "reminder".into(), sure: at.is_some(), due_at: at, ..base }),
        "project" => Some(Parsed { kind: "project".into(), target_name: tidy(field("parent")), ..base }),
        "agent" => match route(field("agent"), agents) {
            Some((target, target_name, _)) => Some(Parsed { kind: "agent".into(), target, target_name, ..base }),
            None => Some(base),
        },
        _ => Some(Parsed { due_at: at, ..base }),
    }
}

/// When the business day closes.
const CLOSE_HOUR: u32 = 16;

/// The default due time for a todo or reminder that names no time of its own
/// (James, 2026-10-23): close of business, 4 PM, today if it's a weekday before
/// 4, else the next weekday at 4.
fn business_close(now: DateTime<Local>) -> DateTime<Local> {
    use chrono::{Datelike, Weekday};
    let mut day = now.date_naive();
    loop {
        let weekday = !matches!(day.weekday(), Weekday::Sat | Weekday::Sun);
        if let Some(close) = local_at(day, CLOSE_HOUR, 0).filter(|c| weekday && *c > now) {
            return close;
        }
        day = day.succ_opt().unwrap_or(day);
    }
}

fn business_close_utc() -> String {
    business_close(Local::now()).with_timezone(&Utc).to_rfc3339()
}

async fn interpret(heard: &str, agents: &[(i64, String)], now: DateTime<Local>, model: &str) -> Result<Option<Parsed>, String> {
    let v = ollama::complete_json(
        model,
        &ai_prompt(agents, now),
        heard,
        ai_schema(),
        std::time::Duration::from_secs(AI_TIMEOUT_SECS),
    )
    .await?;
    Ok(from_ai(&v, agents, now))
}

// ---------- Acting on commands ----------

/// Stores the commands found in one recording and runs the ones the
/// auto-run setting allows.
async fn ingest(core: &Arc<Core>, recording_id: &str, recorded_at: Option<String>, transcript: &str) -> Result<(), String> {
    let (wake, auto, ai, ai_model, agents, background, triggers) = {
        let conn = core.db.0.lock().unwrap();
        let all = db::list_agents(&conn).map_err(|e| e.to_string())?;
        let background: Vec<String> = all
            .iter()
            .filter(|a| providers::find(&a.provider).is_some_and(|p| p.background))
            .map(|a| format!("agent:{}", a.id))
            .chain(providers::PROVIDERS.iter().filter(|p| p.background).map(|p| format!("provider:{}", p.id)))
            .collect();
        let agents: Vec<(i64, String)> = all.into_iter().map(|a| (a.id, a.name)).collect();
        (
            setting(&conn, SET_WAKE).unwrap_or_else(|| DEFAULT_WAKE.into()),
            Auto::parse(setting(&conn, SET_AUTO)),
            ai_on(&conn),
            setting(&conn, SET_AI_MODEL).unwrap_or_default(),
            agents,
            background,
            triggers(&conn),
        )
    };
    let mut found = extract(transcript, &wake);
    let from_wake = !found.is_empty();
    if found.is_empty() {
        found.extend(name_led(transcript, &agents, &triggers));
    }
    let named = wake_agent(&wake, &agents);
    let now = Local::now();
    let mut read = vec![];
    // Named in the middle or at the end ("... Cortana, get the action items
    // from that"): the agent reads the whole recording and files what needs doing.
    if found.is_empty() {
        let Some((id, name)) = named.as_ref().filter(|_| mentions(transcript, &wake)) else {
            return Ok(());
        };
        found.push(format!("Action items from this recording ({} words)", transcript.split_whitespace().count()));
        read.push((
            Parsed {
                kind: "agent".into(),
                title: action_items_request(transcript, name),
                due_at: None,
                target: format!("agent:{id}"),
                target_name: name.clone(),
                sure: true,
            },
            "rules",
        ));
    }
    // Commands after a wake phrase that names an agent ("Cortana, ...") go to
    // that agent when the rules aren't sure, instead of being guessed at.
    let named = if from_wake { named } else { None };
    for heard in found.iter().skip(read.len()) {
        let p = to_wake_agent(parse_with(heard, &agents, &triggers, now), heard, named.as_ref());
        if p.sure || !ai {
            read.push((p, "rules"));
            continue;
        }
        match interpret(heard, &agents, now, &ai_model).await {
            Ok(Some(better)) => read.push((better, "local")),
            Ok(None) => read.push((p, "rules")),
            Err(e) => {
                eprintln!("pocket: local model unavailable, using the rules: {e}");
                read.push((p, "rules"));
            }
        }
    }
    // A reminder with no time goes off at close of business instead of
    // waiting in the Pocket widget for one.
    let read: Vec<(Parsed, &str)> = read
        .into_iter()
        .map(|(p, via)| match p.kind.as_str() {
            "reminder" if p.due_at.is_none() => (Parsed { due_at: Some(business_close_utc()), ..p }, via),
            "agent" => (p, via),
            _ => (Parsed { title: p.title.chars().take(MAX_COMMAND_CHARS).collect(), ..p }, via),
        })
        .collect();
    let mut to_run = vec![];
    {
        let conn = core.db.0.lock().unwrap();
        for (seq, (heard, (p, via))) in found.iter().zip(read).enumerate() {
            conn.execute(
                "INSERT OR IGNORE INTO pocket_commands (recording_id, seq, recorded_at, heard, kind, title, due_at, target, target_name, status, created_at, via)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', ?10, ?11)",
                params![recording_id, seq as i64, recorded_at, heard, p.kind, p.title, p.due_at, p.target, p.target_name, db::now(), via],
            )
            .map_err(|e| e.to_string())?;
            let id = conn.last_insert_rowid();
            if auto.runs(&p, background.contains(&p.target)) {
                to_run.push(id);
            } else {
                core.notify("Pocket command to review", describe(&p.kind, &p.title, &p.target_name));
            }
        }
    }
    core.changed("pocket-changed");
    for id in to_run {
        match run(core, id, None).await {
            Ok(c) if c.status == "done" => core.notify_link("Pocket", c.result, c.link),
            Ok(c) => core.notify_link("Pocket command failed", c.result, c.link),
            Err(e) => core.notify("Pocket command failed", e),
        }
    }
    Ok(())
}

/// The wake phrase in use.
pub fn wake(conn: &Connection) -> String {
    setting(conn, SET_WAKE).unwrap_or_else(|| DEFAULT_WAKE.into())
}

/// Records a command heard somewhere other than a Pocket recording (the
/// dashboard's mic) and carries it out now, so it shows with the others.
pub async fn run_heard(core: &Arc<Core>, source: &str, heard: &str, p: Parsed) -> Result<Command, String> {
    let p = match p.kind.as_str() {
        "reminder" if p.due_at.is_none() => Parsed { due_at: Some(business_close_utc()), ..p },
        "agent" => p,
        _ => Parsed { title: p.title.chars().take(MAX_COMMAND_CHARS).collect(), ..p },
    };
    let id = {
        let conn = core.db.0.lock().unwrap();
        let recording_id = format!("{source}-{}", Utc::now().timestamp_millis());
        conn.execute(
            "INSERT INTO pocket_commands (recording_id, seq, recorded_at, heard, kind, title, due_at, target, target_name, status, created_at, via)
             VALUES (?1, 0, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?2, 'rules')",
            params![recording_id, db::now(), heard, p.kind, p.title, p.due_at, p.target, p.target_name],
        )
        .map_err(|e| e.to_string())?;
        conn.last_insert_rowid()
    };
    core.changed("pocket-changed");
    run(core, id, None).await
}

fn describe(kind: &str, title: &str, target_name: &str) -> String {
    match kind {
        "reminder" => format!("Reminder: {title}"),
        "agent" => format!("Ask {target_name}: {title}"),
        "project" if !target_name.is_empty() => format!("New project under {target_name}: {title}"),
        "project" => format!("New project: {title}"),
        _ => format!("Todo: {title}"),
    }
}

/// Changes made before approving a command.
#[derive(Deserialize, Debug, Default)]
pub struct Edit {
    pub kind: Option<String>,
    pub title: Option<String>,
    pub due_at: Option<String>,
}

/// Carries out one command, with any edits, and records how it went.
pub async fn run(core: &Arc<Core>, id: i64, edit: Option<Edit>) -> Result<Command, String> {
    let mut c = get(&core.db.0.lock().unwrap(), id).map_err(|e| e.to_string())?.ok_or("That command no longer exists.")?;
    if c.status == "done" {
        return Err("That command already ran.".into());
    }
    let from = if c.recording_id.starts_with("voice-") { "mic" } else { "pocket" };
    crate::neural::flow(&[from, "app"], "request", describe(&c.kind, &c.title, &c.target_name));
    if let Some(e) = edit {
        if let Some(k) = e.kind.filter(|k| ["todo", "reminder", "project", "agent"].contains(&k.as_str())) {
            c.kind = k;
        }
        if let Some(t) = e.title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
            c.title = t;
        }
        if e.due_at.is_some() {
            c.due_at = e.due_at.filter(|d| !d.trim().is_empty());
        }
        core.db
            .0
            .lock()
            .unwrap()
            .execute(
                "UPDATE pocket_commands SET kind = ?2, title = ?3, due_at = ?4 WHERE id = ?1",
                params![id, c.kind, c.title, c.due_at],
            )
            .map_err(|e| e.to_string())?;
    }

    // An agent's reply is in its chat, so the command links there.
    let mut link = String::new();
    let outcome: Result<String, String> = match c.kind.as_str() {
        "reminder" => match &c.due_at {
            None => Err("Pick a time for this reminder first.".into()),
            Some(at) => {
                let r = db::add_reminder(
                    &core.db.0.lock().unwrap(),
                    db::NewReminder { title: c.title.clone(), remind_at: at.clone(), repeat: "none".into(), project_id: None },
                );
                r.map(|r| {
                    core.changed("reminders-changed");
                    let at = DateTime::parse_from_rfc3339(&r.remind_at).map(|d| d.with_timezone(&Local).format("%a %-I:%M %p").to_string());
                    format!("Reminder set for {}: {}", at.unwrap_or(r.remind_at), r.title)
                })
            }
        },
        "project" => add_project(&core.db.0.lock().unwrap(), &c.title, &c.target_name),
        "agent" => {
            let ran = match c.target.split_once(':') {
                Some(("agent", id)) => match id.parse() {
                    Ok(id) => commands::run_agent(core, id, c.title.clone(), "pocket").await,
                    Err(_) => Err("That agent no longer exists.".into()),
                },
                Some(("provider", p)) => commands::ask_provider(core, p, c.title.clone(), "pocket").await,
                _ => Err("Say which agent should handle this, such as \"Cursor, ...\".".into()),
            };
            ran.and_then(|r| {
                link = format!("#agents/{}", r.agent_id);
                match r.status.as_str() {
                    "done" => Ok(format!("{} replied: {}", r.agent_name, preview(&r.output, 160))),
                    // Background agents (Cursor) finish later and notify then.
                    "running" => Ok(format!("Sent to {}: {}", r.agent_name, c.title)),
                    _ => Err(format!("{} couldn't answer: {}", r.agent_name, preview(&r.output, 160))),
                }
            })
        }
        _ => {
            let when = c.recorded_at.as_deref().and_then(|d| DateTime::parse_from_rfc3339(d).ok());
            let notes = match when {
                Some(d) => format!("From Pocket, {}: “{}”", d.with_timezone(&Local).format("%a %b %-d %-I:%M %p"), c.heard),
                None => format!("From Pocket: “{}”", c.heard),
            };
            db::add_todo(
                &core.db.0.lock().unwrap(),
                db::NewTodo { title: c.title.clone(), notes, priority: 2, due_at: c.due_at.clone().or_else(|| Some(business_close_utc())), project_id: None },
            )
            .map(|t| format!("Todo added: {}", t.title))
            .map_err(|e| e.to_string())
        }
    };

    let (status, result) = match outcome {
        Ok(r) => ("done", r),
        Err(e) => ("error", e),
    };
    let conn = core.db.0.lock().unwrap();
    finish(&conn, id, status, &result, &link).map_err(|e| e.to_string())?;
    let c = get(&conn, id).map_err(|e| e.to_string())?.ok_or("That command no longer exists.")?;
    drop(conn);
    core.changed("pocket-changed");
    Ok(c)
}

/// Makes the project a command asked for, under the named parent if there is
/// one. Saying it twice doesn't make two.
fn add_project(conn: &Connection, name: &str, parent: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Say what the project is called.".into());
    }
    let projects = db::list_projects(conn).map_err(|e| e.to_string())?;
    let find = |n: &str| {
        let n = n.trim();
        let n = ["the ", "my ", "The ", "My "].iter().find_map(|a| n.strip_prefix(a)).unwrap_or(n);
        let n = norm(n);
        let n = n.strip_suffix("project").filter(|s| !s.is_empty()).unwrap_or(&n).to_string();
        projects.iter().filter(|p| !p.archived).find(|p| norm(&p.name) == n || norm(&p.name) == format!("{n}project"))
    };
    let under = if parent.trim().is_empty() { None } else { find(parent) };
    let missing = if !parent.trim().is_empty() && under.is_none() { format!(" (no project called {parent}, so it's at the top level)") } else { String::new() };
    let parent_id = under.map(|p| p.id);
    if let Some(p) = projects.iter().find(|p| norm(&p.name) == norm(name) && p.parent_id == parent_id && !p.archived) {
        return Ok(format!("Project already exists: {}", p.name));
    }
    let p = db::save_project(
        conn,
        db::ProjectInput { id: None, name: name.into(), description: String::new(), color: "#4c8dff".into(), archived: false, parent_id },
    )
    .map_err(|e| e.to_string())?;
    Ok(match under {
        Some(u) => format!("Project added under {}: {}", u.name, p.name),
        None => format!("Project added: {}{missing}", p.name),
    })
}

pub fn dismiss(core: &Core, id: i64) -> Result<(), String> {
    let conn = core.db.0.lock().unwrap();
    conn.execute("UPDATE pocket_commands SET status = 'dismissed' WHERE id = ?1 AND status != 'done'", [id])
        .map_err(|e| e.to_string())?;
    drop(conn);
    core.changed("pocket-changed");
    Ok(())
}

// ---------- Polling ----------

#[derive(Deserialize)]
struct ListPage {
    #[serde(default)]
    data: Vec<Value>,
    pagination: Option<Pagination>,
}

#[derive(Deserialize)]
struct Pagination {
    #[serde(default)]
    has_more: bool,
}

/// Joins transcript segments into one string. The API returns
/// `{ "segments": [...] }` and the webhook a bare array; both are accepted.
fn transcript_text(v: &Value) -> String {
    let segments = v.get("segments").unwrap_or(v);
    segments
        .as_array()
        .map(|a| a.iter().filter_map(|s| s.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

fn parse_time(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_str).and_then(|s| DateTime::parse_from_rfc3339(s).ok()).map(|d| d.with_timezone(&Utc))
}

async fn get_json(client: &reqwest::Client, key: &str, url: &str, query: &[(&str, String)]) -> Result<Value, String> {
    let res = client
        .get(url)
        .bearer_auth(key)
        .header("Accept", "application/json")
        .query(query)
        .send()
        .await
        .map_err(|e| format!("Could not reach Pocket: {e}"))?;
    let status = res.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err("Pocket rejected the API key. Make a new one in the Pocket app under Settings, Developer, API Keys.".into());
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err("Pocket refused the request. Your Pocket plan may not include API access.".into());
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err("Pocket is rate limiting requests. Will retry shortly.".into());
    }
    if !status.is_success() {
        return Err(format!("Pocket returned {status}."));
    }
    res.json().await.map_err(|e| format!("Unexpected response from Pocket: {e}"))
}

/// Reads recordings made since connecting that haven't been read yet.
async fn poll(core: &Arc<Core>, key: &str) -> Result<(), String> {
    let since = {
        let conn = core.db.0.lock().unwrap();
        prune_seen(&conn).map_err(|e| e.to_string())?;
        setting(&conn, SET_SINCE).and_then(|s| DateTime::parse_from_rfc3339(&s).ok()).map(|d| d.with_timezone(&Utc))
    };
    let since = since.unwrap_or_else(Utc::now);
    let client = reqwest::Client::new();
    let mut fresh = vec![];
    for page in 1..=MAX_PAGES {
        let query = [
            ("start_date", since.format("%Y-%m-%d").to_string()),
            ("page", page.to_string()),
            ("limit", PAGE_SIZE.to_string()),
        ];
        let body: ListPage = serde_json::from_value(get_json(&client, key, API_URL, &query).await?)
            .map_err(|e| format!("Unexpected response from Pocket: {e}"))?;
        for r in &body.data {
            let Some(id) = r.get("id").and_then(Value::as_str) else { continue };
            let at = parse_time(r.get("recording_at")).or_else(|| parse_time(r.get("created_at")));
            if at.is_some_and(|at| at < since) || is_seen(&core.db.0.lock().unwrap(), id).map_err(|e| e.to_string())? {
                continue;
            }
            fresh.push((id.to_string(), at));
        }
        if !body.pagination.is_some_and(|p| p.has_more) {
            break;
        }
    }

    for (id, at) in fresh {
        let url = format!("{API_URL}/{id}");
        let detail = get_json(&client, key, &url, &[("include_summarizations", "false".into())]).await?;
        let data = detail.get("data").unwrap_or(&detail);
        let text = data.get("transcript").map(transcript_text).unwrap_or_default();
        if text.trim().is_empty() {
            // Still being transcribed; look again next time, but not forever.
            let old = at.is_some_and(|at| Utc::now() - at > Duration::hours(TRANSCRIPT_WAIT_HOURS));
            if old {
                claim(&core.db.0.lock().unwrap(), &id).map_err(|e| e.to_string())?;
            }
            continue;
        }
        if claim(&core.db.0.lock().unwrap(), &id).map_err(|e| e.to_string())? {
            ingest(core, &id, at.map(|a| a.to_rfc3339()), &text).await?;
        }
    }
    Ok(())
}

// ---------- Webhook ----------

/// HMAC-SHA256 (RFC 2104), so no extra crate is needed for one signature check.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let (mut ipad, mut opad) = ([0x36u8; 64], [0x5cu8; 64]);
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new().chain_update(ipad).chain_update(msg).finalize();
    Sha256::new().chain_update(opad).chain_update(inner).finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Checks Pocket's `X-HeyPocket-Signature` (hex HMAC-SHA256 of
/// "{timestamp}.{raw body}") and that `X-HeyPocket-Timestamp` (milliseconds) is recent.
pub fn verify(secret: &str, timestamp: &str, signature: &str, body: &[u8], now_ms: i64) -> bool {
    let Ok(ts) = timestamp.trim().parse::<i64>() else { return false };
    if (now_ms - ts).abs() > WEBHOOK_MAX_AGE_MS {
        return false;
    }
    let mut msg = Vec::with_capacity(timestamp.len() + 1 + body.len());
    msg.extend_from_slice(timestamp.trim().as_bytes());
    msg.push(b'.');
    msg.extend_from_slice(body);
    let expected = hex(&hmac_sha256(secret.as_bytes(), &msg));
    let given = signature.trim();
    let given = given.strip_prefix("sha256=").unwrap_or(given).to_ascii_lowercase();
    given.len() == expected.len() && given.bytes().zip(expected.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

pub enum HookError {
    /// No webhook secret is saved, so the hook is off.
    Disabled,
    BadSignature,
    BadBody(String),
}

/// Handles one webhook delivery. Returns once the request is verified and
/// parsed; the commands run in the background so Pocket isn't kept waiting.
pub fn webhook(core: &Arc<Core>, timestamp: &str, signature: &str, body: &[u8]) -> Result<(), HookError> {
    let secret = core.secrets.get(POCKET_WEBHOOK_SECRET).ok().flatten().ok_or(HookError::Disabled)?;
    if !verify(&secret, timestamp, signature, body, Utc::now().timestamp_millis()) {
        return Err(HookError::BadSignature);
    }
    let v: Value = serde_json::from_slice(body).map_err(|e| HookError::BadBody(e.to_string()))?;
    let Some(recording) = v.get("recording") else { return Ok(()) };
    let Some(id) = recording.get("id").and_then(Value::as_str).map(str::to_string) else { return Ok(()) };
    let text = v.get("transcript").map(transcript_text).unwrap_or_default();
    if text.trim().is_empty() {
        // Not transcribed yet (or a deletion); a later event or the poll picks it up.
        return Ok(());
    }
    let at = parse_time(recording.get("recordingAt")).or_else(|| parse_time(recording.get("createdAt")));
    let core = core.clone();
    tokio::spawn(async move {
        let since = setting(&core.db.0.lock().unwrap(), SET_SINCE).and_then(|s| DateTime::parse_from_rfc3339(&s).ok());
        if at.zip(since).is_some_and(|(at, since)| at < since) {
            return;
        }
        let claimed = claim(&core.db.0.lock().unwrap(), &id).unwrap_or(false);
        if claimed {
            if let Err(e) = ingest(&core, &id, at.map(|a| a.to_rfc3339()), &text).await {
                eprintln!("pocket webhook failed: {e}");
            }
        }
    });
    Ok(())
}

// ---------- State ----------

#[derive(Serialize, Clone)]
pub struct Snapshot {
    pub has_key: bool,
    pub has_webhook_secret: bool,
    pub wake: String,
    pub auto: Auto,
    /// Whether the local model reads commands the rules can't place.
    pub ai: bool,
    /// Which local model; empty means the smallest one pulled.
    pub ai_model: String,
    /// Recordings made before this are ignored.
    pub since: Option<String>,
    pub checked_at: Option<String>,
    pub error: Option<String>,
    pub commands: Vec<Command>,
    pub triggers: Vec<Trigger>,
}

#[derive(Default)]
pub struct PocketState {
    inner: Mutex<(Option<String>, Option<String>)>,
}

impl PocketState {
    pub fn snapshot(&self, core: &Core) -> Result<Snapshot, String> {
        let has_key = core.secrets.get(POCKET_KEY)?.is_some();
        let has_webhook_secret = core.secrets.get(POCKET_WEBHOOK_SECRET)?.is_some();
        let conn = core.db.0.lock().unwrap();
        let (checked_at, error) = self.inner.lock().unwrap().clone();
        Ok(Snapshot {
            has_key,
            has_webhook_secret,
            wake: setting(&conn, SET_WAKE).unwrap_or_else(|| DEFAULT_WAKE.into()),
            auto: Auto::parse(setting(&conn, SET_AUTO)),
            ai: ai_on(&conn),
            ai_model: setting(&conn, SET_AI_MODEL).unwrap_or_default(),
            since: setting(&conn, SET_SINCE),
            checked_at: if has_key { checked_at } else { None },
            error: if has_key { error } else { None },
            commands: list(&conn, 50).map_err(|e| e.to_string())?,
            triggers: triggers(&conn),
        })
    }
}

/// Checks Pocket now and returns the latest state.
pub async fn refresh(core: &Arc<Core>) -> Result<Snapshot, String> {
    if let Some(key) = core.secrets.get(POCKET_KEY)? {
        let result = poll(core, &key).await;
        *core.pocket.inner.lock().unwrap() = (Some(Utc::now().to_rfc3339()), result.err());
        core.changed("pocket-changed");
    }
    core.pocket.snapshot(core)
}

pub async fn poll_loop(core: Arc<Core>) {
    loop {
        if let Err(e) = refresh(&core).await {
            eprintln!("pocket poll failed: {e}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(POLL_SECS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u32, m: u32) -> DateTime<Local> {
        Local.from_local_datetime(&chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap().and_hms_opt(h, m, 0).unwrap()).unwrap()
    }

    fn local(s: &Option<String>) -> String {
        DateTime::parse_from_rfc3339(s.as_ref().unwrap()).unwrap().with_timezone(&Local).format("%d %H:%M").to_string()
    }

    #[test]
    fn finds_commands_only_after_the_wake_phrase() {
        assert_eq!(extract("Command Center, add a todo to renew the domain.", DEFAULT_WAKE), vec!["add a todo to renew the domain"]);
        assert_eq!(extract("Okay, command centre remind me at 3 PM to call Dana.", DEFAULT_WAKE), vec!["remind me at 3 PM to call Dana"]);
        assert_eq!(
            extract("Command center, todo order cables. Command center, Cursor fix the login bug.", DEFAULT_WAKE),
            vec!["todo order cables", "Cursor fix the login bug"]
        );
        assert_eq!(extract("Commandcenter: todo test", DEFAULT_WAKE), vec!["todo test"]);
        // A meeting that mentions the app later on is not a command.
        assert!(extract("So we talked about the budget and the command center rollout.", DEFAULT_WAKE).is_empty());
        assert!(extract("Command center.", DEFAULT_WAKE).is_empty());
        assert_eq!(extract("Jarvis, todo buy milk", "Jarvis"), vec!["todo buy milk"]);
    }

    #[test]
    fn cortana_is_heard_through_mishearings_and_mid_sentence_mentions_dont_split() {
        for heard in ["Cortana, add a todo to test", "Kortana add a todo to test", "Katana, add a todo to test", "Cortina: add a todo to test", "Cortanna add a todo to test"] {
            assert_eq!(extract(heard, "Cortana"), vec!["add a todo to test"], "{heard}");
        }
        // Short names need the exact word.
        assert!(extract("Max, todo test", "Jax").is_empty());
        // A new sentence starts a new command; a mention mid-thought doesn't.
        assert_eq!(extract("Cortana, todo order cables. Cortana, remind me at 3 PM to call Dana.", "Cortana"), vec!["todo order cables", "remind me at 3 PM to call Dana"]);
        assert_eq!(
            extract("Cortana, have Grok send me a test message. I need to make sure that the, uh, Cortana, the Grok integration is working", "Cortana"),
            vec!["have Grok send me a test message. I need to make sure that the, uh, Cortana, the Grok integration is working"]
        );
        assert!(mentions("We need new cables for the boardroom. Katana, get the action items from that.", "Cortana"));
        assert!(!mentions("We need new cables for the boardroom.", "Cortana"));
    }

    #[test]
    fn the_wake_agent_takes_what_the_rules_cant_place() {
        let now = at(10, 0);
        let agents = vec![(1, "Daily Planner".to_string()), (3, "Cortana".to_string())];
        let named = wake_agent("cortana", &agents);
        assert_eq!(named, Some((3, "Cortana".to_string())));
        assert_eq!(wake_agent("Command Center", &agents), None);
        let route = |t: &str| to_wake_agent(parse(t, &agents, now), t, named.as_ref());
        // Clear commands still run as they always have.
        assert_eq!(route("add a todo to renew the domain").kind, "todo");
        assert_eq!(route("remind me at 3 PM to call Dana").kind, "reminder");
        assert_eq!(route("Grok, what's new?").target, "provider:grok");
        // Guesses and app questions go to her, in the words said.
        let p = route("remind me to call Dana after lunch");
        assert_eq!((p.kind.as_str(), p.target.as_str(), p.title.as_str()), ("agent", "agent:3", "Remind me to call Dana after lunch"));
        assert_eq!(route("I need to get the quote over to Mike by Friday").target, "agent:3");
        assert_eq!(route("what's due today").target_name, "Cortana");
        // Without a wake agent nothing changes.
        assert_eq!(to_wake_agent(parse("call Bob", &agents, now), "call Bob", None).kind, "todo");
    }

    #[test]
    fn a_mention_later_on_asks_for_action_items_from_the_whole_recording() {
        let r = action_items_request("We  need to   fish the cable. Cortana, grab the action items.", "Cortana");
        assert!(r.starts_with("Cortana, Master Chief named you") && r.contains("add_todo") && r.ends_with("“We need to fish the cable. Cortana, grab the action items.”"), "{r}");
        let long = "word ".repeat(3000);
        assert!(action_items_request(&long, "Cortana").contains("(the start of it)"));
    }

    #[test]
    fn parses_todos() {
        let now = at(10, 0);
        let p = parse("add a todo to renew the domain", &[], now);
        assert_eq!((p.kind.as_str(), p.title.as_str()), ("todo", "Renew the domain"));
        assert_eq!(parse("To-do: order cables", &[], now).title, "Order cables");
        assert_eq!(parse("add patch the ESXi host to my to do list", &[], now).title, "Patch the ESXi host");
        let p = parse("add a todo to call Bob tomorrow", &[], now);
        assert_eq!((p.title.as_str(), local(&p.due_at).as_str()), ("Call Bob", "21 09:00"));
        assert!(parse("todo order cables", &[], now).due_at.is_none());
        // Anything unclear becomes a todo.
        let p = parse("pick up the new switch from the office", &[], now);
        assert_eq!((p.kind.as_str(), p.title.as_str()), ("todo", "Pick up the new switch from the office"));
    }

    #[test]
    fn parses_new_projects() {
        let now = at(10, 0);
        let p = |t: &str| {
            let p = parse(t, &[], now);
            (p.kind, p.title, p.target_name)
        };
        let want = |title: &str, parent: &str| ("project".to_string(), title.to_string(), parent.to_string());
        assert_eq!(p("create a new project called Website Redesign"), want("Website Redesign", ""));
        assert_eq!(p("Create a project named office move."), want("Office move", ""));
        assert_eq!(p("new project: firewall refresh"), want("Firewall refresh", ""));
        assert_eq!(p("start a project for the garage"), want("The garage", ""));
        // Pocket heard "start a project" as "startup project".
        assert_eq!(p("startup project for custom app migration"), want("Custom app migration", ""));
        assert_eq!(p("create a website redesign project"), want("Website redesign", ""));
        assert_eq!(p("create a sub-project called backups under the homelab project"), want("Backups", "homelab"));
        assert_eq!(p("make a new project called VLANs under Network"), want("VLANs", "Network"));
        assert!(parse("create a new project called Website Redesign", &[], now).sure);
        // A todo about a project is still a todo.
        assert_eq!(parse("add a todo to plan the new project", &[], now).kind, "todo");
        assert_eq!(parse("review the project budget", &[], now).kind, "todo");
        // "New project" alone names nothing.
        assert_eq!(parse("new project", &[], now).kind, "todo");
    }

    #[test]
    fn voice_projects_land_in_the_tree_once() {
        let c = db::mem();
        let home = add_project(&c, "Homelab", "").unwrap();
        assert_eq!(home, "Project added: Homelab");
        assert_eq!(add_project(&c, "homelab", "").unwrap(), "Project already exists: Homelab");
        assert_eq!(add_project(&c, "Backups", "the homelab project").unwrap(), "Project added under Homelab: Backups");
        assert!(add_project(&c, "Garage", "Nowhere").unwrap().contains("top level"));
        let ps = db::list_projects(&c).unwrap();
        assert_eq!(ps.len(), 3);
        let parent = ps.iter().find(|p| p.name == "Homelab").unwrap().id;
        assert_eq!(ps.iter().find(|p| p.name == "Backups").unwrap().parent_id, Some(parent));
        assert!(add_project(&c, " ", "").is_err());
    }

    #[test]
    fn parses_reminder_times() {
        let now = at(10, 0);
        let p = parse("remind me at 3 PM to call Dana", &[], now);
        assert_eq!((p.kind.as_str(), p.title.as_str()), ("reminder", "Call Dana"));
        assert_eq!(local(&p.due_at), "20 15:00");
        assert_eq!(local(&parse("remind me to call Dana at 3:30 p.m.", &[], now).due_at), "20 15:30");
        assert_eq!(local(&parse("remind me to check backups in 20 minutes", &[], now).due_at), "20 10:20");
        assert_eq!(local(&parse("remind me in an hour to stretch", &[], now).due_at), "20 11:00");
        assert_eq!(local(&parse("remind me in half an hour to stretch", &[], now).due_at), "20 10:30");
        assert_eq!(local(&parse("remind me tomorrow at 8 am to send the invoice", &[], now).due_at), "21 08:00");
        assert_eq!(local(&parse("remind me to send the invoice tomorrow", &[], now).due_at), "21 09:00");
        // "at 9" when it's already 10 means tomorrow morning.
        assert_eq!(local(&parse("remind me at 9 to check the VM", &[], now).due_at), "21 09:00");
        assert_eq!(parse("remind me to send the invoice tomorrow", &[], now).title, "Send the invoice");
        let p = parse("set a reminder to call the ISP", &[], now);
        assert_eq!((p.kind.as_str(), p.title.as_str(), p.due_at.is_none()), ("reminder", "Call the ISP", true));
    }

    #[test]
    fn previews_fit_on_one_line() {
        assert_eq!(preview("Hi  there\nJames", 50), "Hi there James");
        assert_eq!(preview("abcdef ghij", 7), "abcdef…");
        assert_eq!(preview("héllo wörld", 5), "héllo…");
    }

    #[test]
    fn routes_agent_requests() {
        let now = at(10, 0);
        let agents = vec![(1, "Daily Planner".to_string()), (2, "Bugfixer".to_string())];
        let p = parse("Cursor, fix the login bug", &agents, now);
        assert_eq!((p.kind.as_str(), p.target.as_str(), p.title.as_str()), ("agent", "provider:cursor", "Fix the login bug"));
        let p = parse("ask Daily Planner what's left for today", &agents, now);
        assert_eq!((p.target.as_str(), p.target_name.as_str(), p.title.as_str()), ("agent:1", "Daily Planner", "What's left for today"));
        assert_eq!(parse("tell bugfixer to update the readme", &agents, now).title, "Update the readme");
        // A name alone isn't a request.
        assert_eq!(parse("Grok.", &agents, now).kind, "todo");
        // Leading with a name wins over words that look like a reminder.
        let p = parse("Claude, remind me how DNS works", &agents, now);
        assert_eq!((p.kind.as_str(), p.target.as_str(), p.title.as_str()), ("agent", "provider:claude", "Remind me how DNS works"));
    }

    #[test]
    fn questions_about_the_app_go_to_local_ai() {
        let now = at(10, 0);
        let local = |t: &str| {
            let p = parse(t, &[], now);
            p.kind == "agent" && p.target == "provider:local" && p.target_name == "Local AI" && p.sure
        };
        for t in [
            "What's due today?",
            "Any UniFi alerts",
            "What todos do I have",
            "Mark the domain renewal done",
            "Can you snooze the Dana reminder until 4?",
            "Check my inbox",
            "Start a pomodoro",
            "Delete the todo about the old printer",
            "Is anything overdue",
            "Did Pocket hear anything this morning?",
        ] {
            assert!(local(t), "{t}");
        }
        // Things to do, plain questions and the usual commands stay as they were.
        for t in [
            "Call Bob about the invoice",
            "What's the tallest mountain in Colorado?",
            "add a todo to check the backups",
            "remind me at 3 PM to call Dana",
            "start a new project called Website Redesign",
            "Finish the project proposal",
        ] {
            assert!(!local(t), "{t}");
        }
        // The agent's name still wins.
        assert_eq!(parse("Claude, what's due today?", &[], now).target, "provider:claude");
        // Local AI gets the request as said.
        assert_eq!(parse("what's due today", &[], now).title, "What's due today");
    }

    #[test]
    fn a_name_can_open_the_recording() {
        let agents = vec![(1, "Daily Planner".to_string())];
        assert_eq!(name_led("Claude, what should I cook tonight?", &agents, &[]).as_deref(), Some("Claude, what should I cook tonight?"));
        assert_eq!(name_led("Hey Grok what's new on X", &agents, &[]).as_deref(), Some("Grok what's new on X"));
        assert_eq!(name_led("Daily Planner, what's left today", &agents, &[]).as_deref(), Some("Daily Planner, what's left today"));
        // Ordinary recordings, a bare name, and names that start sentences are left alone.
        assert!(name_led("So we talked about Claude and the budget.", &agents, &[]).is_none());
        assert!(name_led("Claude.", &agents, &[]).is_none());
        assert!(name_led("Local news said it would snow.", &agents, &[]).is_none());
        assert!(name_led("Daily standup notes", &agents, &[]).is_none());
        // Long dictation is kept for the AI.
        let long = format!("Claude, {}", "word ".repeat(300));
        assert!(name_led(&long, &agents, &[]).unwrap().len() > MAX_COMMAND_CHARS);
        // Your own trigger words open a recording too.
        let t = [Trigger { word: "Jeeves".into(), target: "provider:claude".into(), target_name: "Claude".into() }];
        assert_eq!(name_led("Jeeves, what's the weather", &agents, &t).as_deref(), Some("Jeeves, what's the weather"));
    }

    #[test]
    fn trigger_words_do_what_you_set() {
        let now = at(10, 0);
        let agents = vec![(1, "Daily Planner".to_string())];
        let t = |w: &str, target: &str, name: &str| Trigger { word: w.into(), target: target.into(), target_name: name.into() };
        let ts = [
            t("Jeeves", "provider:claude", "Claude"),
            t("Planner", "agent:1", "Daily Planner"),
            t("Note", "todo", "New todo"),
            t("Ping me", "reminder", "New reminder"),
            t("Big idea", "project", "New project"),
        ];
        let p = parse_with("Jeeves, explain VLANs", &agents, &ts, now);
        assert_eq!((p.kind.as_str(), p.target.as_str(), p.target_name.as_str(), p.title.as_str()), ("agent", "provider:claude", "Claude", "Explain VLANs"));
        assert_eq!(parse_with("planner what's left", &agents, &ts, now).target, "agent:1");
        let p = parse_with("Note, buy cable", &agents, &ts, now);
        assert_eq!((p.kind.as_str(), p.title.as_str()), ("todo", "Buy cable"));
        let p = parse_with("Ping me at 3 PM to call Dana", &agents, &ts, now);
        assert_eq!((p.kind.as_str(), p.title.as_str(), p.sure), ("reminder", "Call Dana", true));
        assert_eq!(parse_with("Big idea home lab rack", &agents, &ts, now).kind, "project");
        // Without a trigger, the rules are unchanged.
        assert_eq!(parse_with("todo buy milk", &agents, &ts, now), parse("todo buy milk", &agents, now));
        // A trigger alone does nothing.
        assert_eq!(parse_with("Jeeves.", &agents, &ts, now).kind, "todo");
    }

    #[test]
    fn auto_run_policy() {
        let p = |kind: &str, due: bool| Parsed {
            kind: kind.into(),
            title: "x".into(),
            due_at: due.then(|| "2026-10-20T15:00:00Z".into()),
            target: String::new(),
            target_name: String::new(),
            sure: true,
        };
        assert!(Auto::Tasks.runs(&p("todo", false), false));
        assert!(Auto::Tasks.runs(&p("reminder", true), false));
        assert!(!Auto::Tasks.runs(&p("reminder", false), false));
        // A question to a chat AI runs at once; Cursor's repository work waits.
        assert!(Auto::Tasks.runs(&p("agent", false), false));
        assert!(!Auto::Tasks.runs(&p("agent", false), true));
        assert!(Auto::All.runs(&p("agent", false), true));
        assert!(!Auto::None.runs(&p("agent", false), false));
        assert!(!Auto::None.runs(&p("todo", false), false));
    }

    #[test]
    fn rules_say_when_they_are_only_guessing() {
        let now = at(10, 0);
        assert!(parse("add a todo to renew the domain", &[], now).sure);
        assert!(parse("remind me at 3 PM to call Dana", &[], now).sure);
        assert!(!parse("remind me to call Dana after lunch", &[], now).sure);
        assert!(!parse("I need to get the Ubiquiti quote over to Mike before the end of the week", &[], now).sure);
    }

    #[test]
    fn checks_what_the_local_model_says() {
        let now = at(10, 0);
        let agents = vec![(1, "Daily Planner".to_string())];
        let v = serde_json::json!({ "kind": "reminder", "title": "call Dana", "remind_at": "2026-10-20T13:00", "agent": "" });
        let p = from_ai(&v, &agents, now).unwrap();
        assert_eq!((p.kind.as_str(), p.title.as_str(), local(&p.due_at).as_str(), p.sure), ("reminder", "Call Dana", "20 13:00", true));
        // A time in the past isn't trusted; the reminder waits for one.
        let v = serde_json::json!({ "kind": "reminder", "title": "x", "remind_at": "2026-10-19T13:00", "agent": "" });
        assert!(from_ai(&v, &agents, now).unwrap().due_at.is_none());
        let v = serde_json::json!({ "kind": "todo", "title": "Send the quote", "remind_at": "2026-10-21T17:00", "agent": "" });
        assert_eq!(local(&from_ai(&v, &agents, now).unwrap().due_at), "21 17:00");
        let v = serde_json::json!({ "kind": "agent", "title": "Plan my afternoon", "remind_at": "", "agent": "daily planner" });
        assert_eq!(from_ai(&v, &agents, now).unwrap().target, "agent:1");
        let v = serde_json::json!({ "kind": "agent", "title": "Fix the bug", "remind_at": "", "agent": "Local AI" });
        assert_eq!(from_ai(&v, &agents, now).unwrap().target, "provider:local");
        // An agent that doesn't exist becomes a todo; an empty title is no answer at all.
        let v = serde_json::json!({ "kind": "project", "title": "office move", "remind_at": "", "agent": "", "parent": "Work" });
        let p = from_ai(&v, &agents, now).unwrap();
        assert_eq!((p.kind.as_str(), p.title.as_str(), p.target_name.as_str()), ("project", "Office move", "Work"));
        let v = serde_json::json!({ "kind": "agent", "title": "Do it", "remind_at": "", "agent": "Jarvis" });
        assert_eq!(from_ai(&v, &agents, now).unwrap().kind, "todo");
        assert!(from_ai(&serde_json::json!({ "kind": "todo", "title": " " }), &agents, now).is_none());
    }

    #[test]
    fn undated_items_are_due_at_close_of_business() {
        let on = |d: u32, h: u32| {
            Local.from_local_datetime(&chrono::NaiveDate::from_ymd_opt(2026, 10, d).unwrap().and_hms_opt(h, 30, 0).unwrap()).unwrap()
        };
        let close = |t| business_close(t).format("%a %d %H:%M").to_string();
        // 2026-10-20 is a Tuesday.
        assert_eq!(close(on(20, 9)), "Tue 20 16:00");
        assert_eq!(close(on(20, 16)), "Wed 21 16:00");
        assert_eq!(close(on(23, 17)), "Mon 26 16:00");
        assert_eq!(close(on(24, 10)), "Mon 26 16:00");
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 2.
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn verifies_pocket_signatures() {
        let body = br#"{"event":"summary.completed"}"#;
        let ts = "1760000000000";
        let sig = hex(&hmac_sha256(b"whsec_test", format!("{ts}.{}", std::str::from_utf8(body).unwrap()).as_bytes()));
        let now = 1_760_000_000_000 + 1_000;
        assert!(verify("whsec_test", ts, &sig, body, now));
        assert!(verify("whsec_test", ts, &format!("sha256={}", sig.to_uppercase()), body, now));
        assert!(!verify("other", ts, &sig, body, now));
        assert!(!verify("whsec_test", ts, &sig, br#"{"event":"x"}"#, now));
        // Too old to trust.
        assert!(!verify("whsec_test", ts, &sig, body, now + WEBHOOK_MAX_AGE_MS));
    }

    #[test]
    fn reads_both_transcript_shapes() {
        let api = serde_json::json!({ "segments": [{ "text": "Command center," }, { "text": "todo test" }] });
        let hook = serde_json::json!([{ "text": "Command center," }, { "text": "todo test" }]);
        assert_eq!(transcript_text(&api), "Command center, todo test");
        assert_eq!(transcript_text(&hook), transcript_text(&api));
    }
}
