use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use signal_light_native::cowork_watch::{WatchOptions, WatcherCore, COWORK_PATH_MARKER};

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn options() -> WatchOptions {
    WatchOptions {
        roots: Vec::new(),
        all_sessions: false,
        poll_millis: 100,
        window_seconds: 3_600,
        permission_wait_seconds: 45,
        turn_settle_seconds: 10,
        session_stale_seconds: 1_800,
        verbose: false,
    }
}

fn append(path: &Path, line: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn cowork_transcript(dir: &Path, session: &str) -> PathBuf {
    let session_dir = dir.join(COWORK_PATH_MARKER).join("project");
    fs::create_dir_all(&session_dir).unwrap();
    session_dir.join(format!("{session}.jsonl"))
}

const PROMPT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"build the report"}]}}"#;
const TOOL_USE: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}"#;
const TOOL_RESULT_OK: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#;
const TOOL_RESULT_ERR: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"boom"}]}}"#;
const ASSISTANT_TEXT: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"all done"}]}}"#;

#[test]
fn attaching_to_fresh_prompt_emits_thinking() {
    let tempdir = tempfile::tempdir().unwrap();
    let transcript = cowork_transcript(tempdir.path(), "sess-a");
    append(&transcript, PROMPT);

    let mut opts = options();
    opts.roots = vec![tempdir.path().to_path_buf()];
    let mut core = WatcherCore::new(opts);

    let emissions = core.scan(now());
    assert_eq!(
        emissions,
        vec![("cowork:sess-a".to_string(), "thinking".to_string())]
    );
}

#[test]
fn full_turn_lifecycle_produces_expected_signals() {
    let tempdir = tempfile::tempdir().unwrap();
    let transcript = cowork_transcript(tempdir.path(), "sess-b");
    append(&transcript, PROMPT);

    let mut opts = options();
    opts.roots = vec![tempdir.path().to_path_buf()];
    let settle = opts.turn_settle_seconds as f64;
    let mut core = WatcherCore::new(opts);

    let base = now();
    assert_eq!(
        core.scan(base),
        vec![("cowork:sess-b".to_string(), "thinking".to_string())]
    );

    append(&transcript, TOOL_USE);
    assert_eq!(
        core.poll(base + 1.0),
        vec![("cowork:sess-b".to_string(), "working".to_string())]
    );

    append(&transcript, TOOL_RESULT_OK);
    assert_eq!(
        core.poll(base + 2.0),
        vec![("cowork:sess-b".to_string(), "tool_done".to_string())]
    );

    append(&transcript, ASSISTANT_TEXT);
    // Assistant text alone does not emit until the turn settles.
    assert_eq!(core.poll(base + 3.0), Vec::<(String, String)>::new());
    assert_eq!(
        core.poll(base + 3.0 + settle),
        vec![("cowork:sess-b".to_string(), "done".to_string())]
    );
}

#[test]
fn failed_tool_result_emits_blocked() {
    let tempdir = tempfile::tempdir().unwrap();
    let transcript = cowork_transcript(tempdir.path(), "sess-c");
    append(&transcript, PROMPT);

    let mut opts = options();
    opts.roots = vec![tempdir.path().to_path_buf()];
    let mut core = WatcherCore::new(opts);

    let base = now();
    core.scan(base);
    append(&transcript, TOOL_USE);
    core.poll(base + 1.0);
    append(&transcript, TOOL_RESULT_ERR);
    assert_eq!(
        core.poll(base + 2.0),
        vec![("cowork:sess-c".to_string(), "blocked".to_string())]
    );
}

#[test]
fn silent_pending_tool_use_escalates_to_permission() {
    let tempdir = tempfile::tempdir().unwrap();
    let transcript = cowork_transcript(tempdir.path(), "sess-d");
    append(&transcript, PROMPT);

    let mut opts = options();
    opts.roots = vec![tempdir.path().to_path_buf()];
    let wait = opts.permission_wait_seconds as f64;
    let mut core = WatcherCore::new(opts);

    let base = now();
    core.scan(base);
    append(&transcript, TOOL_USE);
    assert_eq!(
        core.poll(base + 1.0),
        vec![("cowork:sess-d".to_string(), "working".to_string())]
    );
    // Quiet but under the threshold: still working.
    assert_eq!(
        core.poll(base + 1.0 + wait / 2.0),
        Vec::<(String, String)>::new()
    );
    assert_eq!(
        core.poll(base + 1.0 + wait),
        vec![("cowork:sess-d".to_string(), "permission".to_string())]
    );
}

#[test]
fn non_cowork_transcripts_are_skipped_unless_all_sessions() {
    let tempdir = tempfile::tempdir().unwrap();
    let other_dir = tempdir.path().join("some-project");
    fs::create_dir_all(&other_dir).unwrap();
    let transcript = other_dir.join("sess-e.jsonl");
    append(&transcript, PROMPT);

    let mut opts = options();
    opts.roots = vec![tempdir.path().to_path_buf()];
    let mut core = WatcherCore::new(opts.clone());
    assert_eq!(core.scan(now()), Vec::<(String, String)>::new());
    assert!(core.is_empty());

    opts.all_sessions = true;
    let mut core = WatcherCore::new(opts);
    assert_eq!(
        core.scan(now()),
        vec![("cowork:sess-e".to_string(), "thinking".to_string())]
    );
}

#[test]
fn stale_session_emits_session_end_once() {
    let tempdir = tempfile::tempdir().unwrap();
    let transcript = cowork_transcript(tempdir.path(), "sess-f");
    append(&transcript, PROMPT);

    let mut opts = options();
    opts.roots = vec![tempdir.path().to_path_buf()];
    let stale = opts.session_stale_seconds as f64;
    let mut core = WatcherCore::new(opts);

    let base = now();
    core.scan(base);
    assert_eq!(
        core.poll(base + stale),
        vec![("cowork:sess-f".to_string(), "session_end".to_string())]
    );
    // Dormant afterwards: no repeats.
    assert_eq!(
        core.poll(base + stale + 100.0),
        Vec::<(String, String)>::new()
    );
}
