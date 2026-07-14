//! Cowork (Claude desktop app) transcript watcher.
//!
//! The Claude desktop app does not execute hooks (they are silently ignored
//! inside its sandboxed harness), so instead of receiving push events we tail
//! the session transcript JSONL files the desktop harness writes on the host
//! and translate them into the same signals the Claude Code hook emits.
//!
//! Detection heuristics:
//! - `user` line with real text            -> `thinking`
//! - `assistant` line containing tool_use  -> `working`
//! - `user` line with tool_result          -> `tool_done` (or `blocked` on error)
//! - `assistant` text line + quiet period  -> `done` (green pulse, expires server-side)
//! - pending tool_use with no output lines -> `permission` (likely approval wait)
//! - no new lines for a long time          -> `session_end`

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::RuntimeConfig;
use crate::error::Result;
use crate::model::RuntimeCommand;
use crate::runtime::ipc;

/// Substring that marks a transcript as belonging to a Cowork (desktop app)
/// session. Survives the path-munging Claude applies under ~/.claude/projects.
pub const COWORK_PATH_MARKER: &str = "local-agent-mode-sessions";

const DEFAULT_POLL_MILLIS: u64 = 500;
const DEFAULT_WINDOW_SECONDS: u64 = 3_600;
const DEFAULT_PERMISSION_WAIT_SECONDS: u64 = 45;
const DEFAULT_TURN_SETTLE_SECONDS: u64 = 10;
const DEFAULT_SESSION_STALE_SECONDS: u64 = 1_800;
const RESCAN_SECONDS: u64 = 5;
const EMIT_ON_ATTACH_WITHIN_SECONDS: u64 = 120;
const MAX_SCAN_DEPTH: usize = 10;

pub type Emission = (String, String);

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub roots: Vec<PathBuf>,
    pub all_sessions: bool,
    pub poll_millis: u64,
    pub window_seconds: u64,
    pub permission_wait_seconds: u64,
    pub turn_settle_seconds: u64,
    pub session_stale_seconds: u64,
    pub verbose: bool,
}

impl WatchOptions {
    pub fn from_env(env: &BTreeMap<String, String>) -> Self {
        let mut roots = Vec::new();
        if let Some(list) = env.get("SIGNAL_LIGHT_COWORK_ROOTS") {
            roots.extend(
                list.split(':')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from),
            );
        } else if let Some(home) = env
            .get("HOME")
            .map(String::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            roots.push(home.join(".claude").join("projects"));
            roots.push(
                home.join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("local-agent-mode-sessions"),
            );
        }
        Self {
            roots,
            all_sessions: env_flag(env, "SIGNAL_LIGHT_COWORK_ALL_SESSIONS"),
            poll_millis: env_u64(env, "SIGNAL_LIGHT_COWORK_POLL_MILLIS", DEFAULT_POLL_MILLIS),
            window_seconds: env_u64(
                env,
                "SIGNAL_LIGHT_COWORK_WINDOW_SECONDS",
                DEFAULT_WINDOW_SECONDS,
            ),
            permission_wait_seconds: env_u64(
                env,
                "SIGNAL_LIGHT_COWORK_PERMISSION_WAIT_SECONDS",
                DEFAULT_PERMISSION_WAIT_SECONDS,
            ),
            turn_settle_seconds: env_u64(
                env,
                "SIGNAL_LIGHT_COWORK_TURN_SETTLE_SECONDS",
                DEFAULT_TURN_SETTLE_SECONDS,
            ),
            session_stale_seconds: env_u64(
                env,
                "SIGNAL_LIGHT_COWORK_SESSION_STALE_SECONDS",
                DEFAULT_SESSION_STALE_SECONDS,
            ),
            verbose: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEvent {
    UserPrompt,
    ToolUse,
    ToolResult { failed: bool },
    AssistantText,
    Activity,
    Ignored,
}

/// Classify one JSONL transcript line into a coarse lifecycle event.
pub fn classify_line(line: &Value) -> LineEvent {
    let Some(kind) = line.get("type").and_then(Value::as_str) else {
        return LineEvent::Ignored;
    };
    match kind {
        "user" => {
            if line.get("isMeta").and_then(Value::as_bool).unwrap_or(false) {
                return LineEvent::Activity;
            }
            let content = line.pointer("/message/content");
            if let Some(items) = content.and_then(Value::as_array) {
                let mut saw_tool_result = false;
                let mut failed = false;
                let mut saw_text = false;
                for item in items {
                    match item.get("type").and_then(Value::as_str) {
                        Some("tool_result") => {
                            saw_tool_result = true;
                            if item
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                            {
                                failed = true;
                            }
                        }
                        Some("text") => {
                            if item
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(is_real_prompt_text)
                            {
                                saw_text = true;
                            }
                        }
                        _ => {}
                    }
                }
                if saw_tool_result {
                    return LineEvent::ToolResult { failed };
                }
                if saw_text {
                    return LineEvent::UserPrompt;
                }
                return LineEvent::Activity;
            }
            if content
                .and_then(Value::as_str)
                .is_some_and(is_real_prompt_text)
            {
                return LineEvent::UserPrompt;
            }
            LineEvent::Activity
        }
        "assistant" => {
            if let Some(items) = line.pointer("/message/content").and_then(Value::as_array) {
                if items
                    .iter()
                    .any(|item| item.get("type").and_then(Value::as_str) == Some("tool_use"))
                {
                    return LineEvent::ToolUse;
                }
                if items
                    .iter()
                    .any(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                {
                    return LineEvent::AssistantText;
                }
            }
            LineEvent::Activity
        }
        "summary" => LineEvent::Ignored,
        _ => LineEvent::Activity,
    }
}

fn is_real_prompt_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Skip harness meta payloads like <command-name>...</command-name> or
    // <local-command-stdout> blocks that are not real user prompts.
    !(trimmed.starts_with("<command-") || trimmed.starts_with("<local-command"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Thinking,
    Working,
    PermissionLikely,
    Blocked,
    TurnEnded,
}

#[derive(Debug, Clone)]
pub struct SessionTracker {
    pub phase: Phase,
    pub turn_open: bool,
    pub awaiting_tool_result: bool,
    pub last_line_at: f64,
    pub last_assistant_text_at: Option<f64>,
    pub emitted: Option<String>,
}

impl SessionTracker {
    pub fn new(now: f64) -> Self {
        Self {
            phase: Phase::Idle,
            turn_open: false,
            awaiting_tool_result: false,
            last_line_at: now,
            last_assistant_text_at: None,
            emitted: None,
        }
    }

    /// Feed one classified transcript event. Returns the signal this event
    /// maps to, if any (deduplication happens at the emission layer).
    pub fn on_event(&mut self, event: LineEvent, now: f64) -> Option<&'static str> {
        self.last_line_at = now;
        match event {
            LineEvent::UserPrompt => {
                self.turn_open = true;
                self.awaiting_tool_result = false;
                self.last_assistant_text_at = None;
                self.phase = Phase::Thinking;
                Some("thinking")
            }
            LineEvent::ToolUse => {
                self.turn_open = true;
                self.awaiting_tool_result = true;
                self.last_assistant_text_at = None;
                self.phase = Phase::Working;
                Some("working")
            }
            LineEvent::ToolResult { failed } => {
                self.turn_open = true;
                self.awaiting_tool_result = false;
                self.last_assistant_text_at = None;
                if failed {
                    self.phase = Phase::Blocked;
                    Some("blocked")
                } else {
                    self.phase = Phase::Working;
                    Some("tool_done")
                }
            }
            LineEvent::AssistantText => {
                self.turn_open = true;
                self.awaiting_tool_result = false;
                self.last_assistant_text_at = Some(now);
                if self.phase == Phase::Idle {
                    self.phase = Phase::Working;
                }
                None
            }
            LineEvent::Activity | LineEvent::Ignored => None,
        }
    }

    /// Time-based transitions: turn settle -> done, pending tool_use with
    /// no output -> permission.
    pub fn tick(&mut self, now: f64, opts: &WatchOptions) -> Option<&'static str> {
        if !self.turn_open {
            return None;
        }
        if self.awaiting_tool_result {
            if opts.permission_wait_seconds > 0
                && self.phase != Phase::PermissionLikely
                && now - self.last_line_at >= opts.permission_wait_seconds as f64
            {
                self.phase = Phase::PermissionLikely;
                return Some("permission");
            }
            return None;
        }
        if let Some(at) = self.last_assistant_text_at {
            if now - at >= opts.turn_settle_seconds as f64 {
                self.last_assistant_text_at = None;
                self.turn_open = false;
                self.phase = Phase::TurnEnded;
                // "done" (not turn_end): the session lingers as a green
                // breathing pulse and expires via the attention-stale timer,
                // matching the "finished = green for a minute" lamp language.
                return Some("done");
            }
        }
        None
    }

    /// Resolve pending time-based transitions without emitting anything. Used
    /// when attaching to a transcript that has been idle for a while, so stale
    /// history does not flash the lamp on watcher startup.
    pub fn presettle(&mut self) {
        if !self.turn_open {
            return;
        }
        if self.awaiting_tool_result {
            self.phase = Phase::PermissionLikely;
            return;
        }
        if self.last_assistant_text_at.take().is_some() {
            self.turn_open = false;
            self.phase = Phase::TurnEnded;
        }
    }

    /// Rebase timers to the transcript file's mtime after replaying backlog.
    pub fn rebase(&mut self, at: f64) {
        self.last_line_at = at;
        if self.last_assistant_text_at.is_some() {
            self.last_assistant_text_at = Some(at);
        }
    }

    /// Signal describing the current phase, emitted once when attaching to a
    /// freshly active transcript.
    pub fn attach_signal(&self) -> Option<&'static str> {
        match self.phase {
            Phase::Thinking => Some("thinking"),
            Phase::Working => {
                if self.last_assistant_text_at.is_some() {
                    None // let tick() decide between more work and turn_end
                } else {
                    Some("working")
                }
            }
            Phase::Blocked => Some("blocked"),
            Phase::PermissionLikely => Some("permission"),
            Phase::Idle | Phase::TurnEnded => None,
        }
    }
}

#[derive(Debug)]
struct WatchedFile {
    session_key: String,
    offset: u64,
    tracker: SessionTracker,
    dormant: bool,
    last_emit_at: f64,
}

/// Re-emit an unchanged signal when the transcript is still active, so the
/// server's staleness timers see a live session instead of expiring it.
const KEEPALIVE_SECONDS: u64 = 60;

pub struct WatcherCore {
    pub opts: WatchOptions,
    files: BTreeMap<PathBuf, WatchedFile>,
}

impl WatcherCore {
    pub fn new(opts: WatchOptions) -> Self {
        Self {
            opts,
            files: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Discover new transcript files and attach to them.
    pub fn scan(&mut self, now: f64) -> Vec<Emission> {
        let mut emissions = Vec::new();
        for path in scan_transcripts(&self.opts, now) {
            if self.files.contains_key(&path) {
                continue;
            }
            match self.attach(&path, now) {
                Ok(Some(emission)) => emissions.push(emission),
                Ok(None) => {}
                Err(error) => {
                    if self.opts.verbose {
                        eprintln!("cowork-watch: failed to attach {}: {error}", path.display());
                    }
                }
            }
        }
        emissions
    }

    fn attach(&mut self, path: &Path, now: f64) -> Result<Option<Emission>> {
        let metadata = fs::metadata(path)?;
        let mtime = system_time_to_unix(metadata.modified()?);
        let (lines, offset) = read_new_lines(path, 0)?;
        let mut tracker = SessionTracker::new(now);
        for line in &lines {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                let _ = tracker.on_event(classify_line(&value), now);
            }
        }
        tracker.rebase(mtime);
        let session_key = session_key_for(path);
        let fresh = now - mtime <= EMIT_ON_ATTACH_WITHIN_SECONDS as f64;
        let mut emission = None;
        if fresh {
            if let Some(signal) = tracker.attach_signal() {
                tracker.emitted = Some(signal.to_string());
                emission = Some((session_key.clone(), signal.to_string()));
            }
        } else {
            tracker.presettle();
        }
        self.files.insert(
            path.to_path_buf(),
            WatchedFile {
                session_key,
                offset,
                tracker,
                dormant: !fresh,
                last_emit_at: now,
            },
        );
        Ok(emission)
    }

    /// Read appended lines from every watched transcript and run time-based
    /// transitions. Returns deduplicated signal emissions.
    pub fn poll(&mut self, now: f64) -> Vec<Emission> {
        let opts = self.opts.clone();
        let mut emissions = Vec::new();
        for (path, watched) in self.files.iter_mut() {
            let Ok(metadata) = fs::metadata(path) else {
                if !watched.dormant {
                    push_session_end(&mut emissions, watched);
                    watched.dormant = true;
                }
                continue;
            };
            let len = metadata.len();
            if len < watched.offset {
                // Truncated or rewritten: rebuild state silently.
                watched.offset = 0;
                watched.tracker = SessionTracker::new(now);
            }
            if len > watched.offset {
                if let Ok((lines, new_offset)) = read_new_lines(path, watched.offset) {
                    watched.offset = new_offset;
                    watched.dormant = false;
                    for line in lines {
                        let Ok(value) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if let Some(signal) = watched.tracker.on_event(classify_line(&value), now)
                        {
                            push_dedup(&mut emissions, watched, signal, now);
                        }
                    }
                }
            }
            if watched.dormant {
                continue;
            }
            if let Some(signal) = watched.tracker.tick(now, &opts) {
                push_dedup(&mut emissions, watched, signal, now);
            }
            if now - watched.tracker.last_line_at >= opts.session_stale_seconds as f64 {
                push_session_end(&mut emissions, watched);
                watched.dormant = true;
            }
        }
        emissions
    }

    pub fn status_lines(&self, now: f64) -> Vec<String> {
        self.files
            .iter()
            .map(|(path, watched)| {
                format!(
                    "{} session={} phase={:?} emitted={} idle={}s{}",
                    path.display(),
                    watched.session_key,
                    watched.tracker.phase,
                    watched.tracker.emitted.as_deref().unwrap_or("-"),
                    (now - watched.tracker.last_line_at).max(0.0) as u64,
                    if watched.dormant { " (dormant)" } else { "" },
                )
            })
            .collect()
    }
}

fn push_dedup(emissions: &mut Vec<Emission>, watched: &mut WatchedFile, signal: &str, now: f64) {
    if watched.tracker.emitted.as_deref() == Some(signal)
        && now - watched.last_emit_at < KEEPALIVE_SECONDS as f64
    {
        return;
    }
    watched.tracker.emitted = Some(signal.to_string());
    watched.last_emit_at = now;
    emissions.push((watched.session_key.clone(), signal.to_string()));
}

fn push_session_end(emissions: &mut Vec<Emission>, watched: &mut WatchedFile) {
    let should_emit = watched
        .tracker
        .emitted
        .as_deref()
        .is_some_and(|signal| signal != "done" && signal != "session_end");
    if should_emit {
        watched.tracker.emitted = Some("session_end".to_string());
        emissions.push((watched.session_key.clone(), "session_end".to_string()));
    }
}

pub fn session_key_for(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    format!("cowork:{stem}")
}

pub fn is_cowork_transcript_path(path: &Path) -> bool {
    path.to_string_lossy().contains(COWORK_PATH_MARKER)
}

fn scan_transcripts(opts: &WatchOptions, now: f64) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in &opts.roots {
        walk(root, 0, opts, now, &mut found);
    }
    found.sort();
    found
}

fn walk(dir: &Path, depth: usize, opts: &WatchOptions, now: f64, out: &mut Vec<PathBuf>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk(&path, depth + 1, opts, now, out);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        // audit.jsonl is harness bookkeeping, not a conversation transcript.
        if path.file_stem().and_then(|value| value.to_str()) == Some("audit") {
            continue;
        }
        if !opts.all_sessions && !is_cowork_transcript_path(&path) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now - system_time_to_unix(modified) > opts.window_seconds as f64 {
            continue;
        }
        out.push(path);
    }
}

/// Read complete lines appended after `offset`. A trailing partial line is
/// left for the next poll; the returned offset points past the last complete
/// line that was consumed.
pub fn read_new_lines(path: &Path, offset: u64) -> std::io::Result<(Vec<String>, u64)> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len <= offset {
        return Ok((Vec::new(), offset.min(len)));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = Vec::new();
    file.take(len - offset).read_to_end(&mut buffer)?;
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut consumed = 0usize;
    for (index, byte) in buffer.iter().enumerate() {
        if *byte == b'\n' {
            lines.push(String::from_utf8_lossy(&buffer[start..index]).into_owned());
            start = index + 1;
            consumed = start;
        }
    }
    Ok((lines, offset + consumed as u64))
}

fn system_time_to_unix(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn unix_timestamp() -> f64 {
    system_time_to_unix(SystemTime::now())
}

fn env_flag(env: &BTreeMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn env_u64(env: &BTreeMap<String, String>, key: &str, default: u64) -> u64 {
    env.get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default)
}

/// Run the watcher until interrupted (or perform a single scan with `once`).
pub fn run(config: &RuntimeConfig, opts: WatchOptions, once: bool, dry_run: bool) -> Result<i32> {
    let mut core = WatcherCore::new(opts);
    let now = unix_timestamp();
    let mut pending = core.scan(now);

    if once {
        println!("Scanned roots:");
        for root in &core.opts.roots {
            println!(
                "- {}{}",
                root.display(),
                if root.is_dir() { "" } else { " (missing)" }
            );
        }
        println!(
            "Transcripts watched ({} session filter, window {}s):",
            if core.opts.all_sessions {
                "all"
            } else {
                "cowork-only"
            },
            core.opts.window_seconds,
        );
        let lines = core.status_lines(now);
        if lines.is_empty() {
            println!("(none found)");
            println!(
                "Hint: raise --window-seconds, pass --all-sessions, or point --root at the \
                 directory holding your Claude desktop transcripts."
            );
        }
        for line in lines {
            println!("{line}");
        }
        return Ok(0);
    }

    if core.opts.verbose {
        eprintln!(
            "cowork-watch: initial scan queued {} signal(s); poll {}ms",
            pending.len(),
            core.opts.poll_millis
        );
    }

    let mut last_rescan = Instant::now();
    loop {
        dispatch(config, &pending, dry_run, core.opts.verbose);
        pending.clear();
        thread::sleep(Duration::from_millis(core.opts.poll_millis.max(50)));
        let now = unix_timestamp();
        if last_rescan.elapsed() >= Duration::from_secs(RESCAN_SECONDS) {
            pending.extend(core.scan(now));
            last_rescan = Instant::now();
        }
        pending.extend(core.poll(now));
    }
}

fn dispatch(config: &RuntimeConfig, emissions: &[Emission], dry_run: bool, verbose: bool) {
    for (session_key, signal_name) in emissions {
        if dry_run {
            println!("{session_key} -> {signal_name}");
            continue;
        }
        if verbose {
            eprintln!("cowork-watch: {session_key} -> {signal_name}");
        }
        let result = ipc::request(
            config,
            &RuntimeCommand {
                action: "session_signal".to_string(),
                session_key: Some(session_key.clone()),
                signal_name: Some(signal_name.clone()),
                owner_pid: None,
                speed: Some(1.0),
                reply_to: None,
            },
            true,
        );
        if let Err(error) = result {
            eprintln!("cowork-watch: failed to send {signal_name} for {session_key}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn opts() -> WatchOptions {
        WatchOptions {
            roots: Vec::new(),
            all_sessions: false,
            poll_millis: DEFAULT_POLL_MILLIS,
            window_seconds: DEFAULT_WINDOW_SECONDS,
            permission_wait_seconds: DEFAULT_PERMISSION_WAIT_SECONDS,
            turn_settle_seconds: DEFAULT_TURN_SETTLE_SECONDS,
            session_stale_seconds: DEFAULT_SESSION_STALE_SECONDS,
            verbose: false,
        }
    }

    #[test]
    fn classifies_user_prompt() {
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "text", "text": "请帮我修复"}]}
        });
        assert_eq!(classify_line(&line), LineEvent::UserPrompt);
    }

    #[test]
    fn classifies_string_content_prompt() {
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": "fix the build"}
        });
        assert_eq!(classify_line(&line), LineEvent::UserPrompt);
    }

    #[test]
    fn meta_user_lines_are_activity_only() {
        let line = json!({
            "type": "user",
            "isMeta": true,
            "message": {"role": "user", "content": [{"type": "text", "text": "meta"}]}
        });
        assert_eq!(classify_line(&line), LineEvent::Activity);
    }

    #[test]
    fn command_wrapper_text_is_not_a_prompt() {
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "text", "text": "<command-name>/model</command-name>"}
            ]}
        });
        assert_eq!(classify_line(&line), LineEvent::Activity);
    }

    #[test]
    fn classifies_tool_use_and_results() {
        let tool_use = json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}
            ]}
        });
        assert_eq!(classify_line(&tool_use), LineEvent::ToolUse);

        let ok_result = json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "done"}
            ]}
        });
        assert_eq!(
            classify_line(&ok_result),
            LineEvent::ToolResult { failed: false }
        );

        let failed_result = json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "boom"}
            ]}
        });
        assert_eq!(
            classify_line(&failed_result),
            LineEvent::ToolResult { failed: true }
        );
    }

    #[test]
    fn classifies_assistant_text() {
        let line = json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "done!"}]}
        });
        assert_eq!(classify_line(&line), LineEvent::AssistantText);
    }

    #[test]
    fn tracker_follows_normal_turn_lifecycle() {
        let opts = opts();
        let mut tracker = SessionTracker::new(0.0);

        assert_eq!(tracker.on_event(LineEvent::UserPrompt, 1.0), Some("thinking"));
        assert_eq!(tracker.on_event(LineEvent::ToolUse, 2.0), Some("working"));
        assert_eq!(
            tracker.on_event(LineEvent::ToolResult { failed: false }, 3.0),
            Some("tool_done")
        );
        assert_eq!(tracker.on_event(LineEvent::AssistantText, 4.0), None);
        // Not yet settled.
        assert_eq!(tracker.tick(4.0 + 1.0, &opts), None);
        // Settled -> done (green pulse that later expires server-side).
        assert_eq!(
            tracker.tick(4.0 + opts.turn_settle_seconds as f64, &opts),
            Some("done")
        );
        assert_eq!(tracker.phase, Phase::TurnEnded);
        // Turn closed: no repeat.
        assert_eq!(tracker.tick(100.0, &opts), None);
    }

    #[test]
    fn tracker_flags_likely_permission_wait() {
        let opts = opts();
        let mut tracker = SessionTracker::new(0.0);
        tracker.on_event(LineEvent::UserPrompt, 1.0);
        tracker.on_event(LineEvent::ToolUse, 2.0);
        assert_eq!(tracker.tick(2.0 + 10.0, &opts), None);
        assert_eq!(
            tracker.tick(2.0 + opts.permission_wait_seconds as f64, &opts),
            Some("permission")
        );
        // Only once per pending tool call.
        assert_eq!(tracker.tick(500.0, &opts), None);
        // Result finally arrives -> back to working flow.
        assert_eq!(
            tracker.on_event(LineEvent::ToolResult { failed: false }, 600.0),
            Some("tool_done")
        );
    }

    #[test]
    fn tracker_maps_failed_tool_result_to_blocked() {
        let mut tracker = SessionTracker::new(0.0);
        tracker.on_event(LineEvent::UserPrompt, 1.0);
        tracker.on_event(LineEvent::ToolUse, 2.0);
        assert_eq!(
            tracker.on_event(LineEvent::ToolResult { failed: true }, 3.0),
            Some("blocked")
        );
        assert_eq!(tracker.phase, Phase::Blocked);
    }

    #[test]
    fn presettle_resolves_stale_transitions_silently() {
        let mut tracker = SessionTracker::new(0.0);
        tracker.on_event(LineEvent::UserPrompt, 1.0);
        tracker.on_event(LineEvent::AssistantText, 2.0);
        tracker.presettle();
        assert_eq!(tracker.phase, Phase::TurnEnded);
        assert!(!tracker.turn_open);

        let mut waiting = SessionTracker::new(0.0);
        waiting.on_event(LineEvent::UserPrompt, 1.0);
        waiting.on_event(LineEvent::ToolUse, 2.0);
        waiting.presettle();
        assert_eq!(waiting.phase, Phase::PermissionLikely);
    }

    #[test]
    fn cowork_path_marker_detection() {
        assert!(is_cowork_transcript_path(Path::new(
            "/Users/demo/.claude/projects/-Users-demo-Library-Application-Support-Claude-local-agent-mode-sessions-abc-outputs/uuid.jsonl"
        )));
        assert!(!is_cowork_transcript_path(Path::new(
            "/Users/demo/.claude/projects/-Users-demo-code-myapp/uuid.jsonl"
        )));
    }
}
