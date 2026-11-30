//! Drives the real binary over stdin/stdout. No Discord access: voice endpoints are
//! local sockets that refuse or never answer, which exercises the failure paths.
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use serde_json::{json, Value};

struct Recorder {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
}

impl Recorder {
    fn spawn(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_discord-history-recorder"))
            .arg("--recordings-dir")
            .arg(dir)
            .env("RUST_LOG", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let _ = tx.send(serde_json::from_str(&line.unwrap()).unwrap());
            }
        });
        let stdin = child.stdin.take();
        let mut recorder = Self {
            child,
            stdin,
            lines,
        };
        let ready = recorder.next(5);
        assert_eq!(ready["event"], "ready");
        assert_eq!(ready["protocol"], 1);
        recorder
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{value}").unwrap();
        stdin.flush().unwrap();
    }

    fn raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    fn next(&mut self, seconds: u64) -> Value {
        self.lines
            .recv_timeout(Duration::from_secs(seconds))
            .expect("recorder output")
    }

    fn close(mut self) -> Vec<Value> {
        drop(self.stdin.take());
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}");
        self.lines.try_iter().collect()
    }
}

fn start(id: u64, endpoint: &str) -> Value {
    json!({
        "id": id, "op": "start", "guild_id": "1234567890123456789", "channel_id": "22",
        "user_id": "33", "session_id": "session", "endpoint": endpoint, "token": "token",
    })
}

fn manifest(dir: &Path, reply: &Value) -> Value {
    let id = reply["summary"]["id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            // Failed starts reply without a summary; there is one recording directory.
            let guild = dir.join("1234567890123456789");
            let entry = std::fs::read_dir(guild).unwrap().next().unwrap().unwrap();
            format!(
                "1234567890123456789/{}",
                entry.file_name().to_string_lossy()
            )
        });
    serde_json::from_slice(&std::fs::read(dir.join(id).join("manifest.json")).unwrap()).unwrap()
}

#[test]
fn version_reports_the_protocol() {
    let output = Command::new(env!("CARGO_BIN_EXE_discord-history-recorder"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    let version: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(version["protocol"], 1);
    let relative = Command::new(env!("CARGO_BIN_EXE_discord-history-recorder"))
        .args(["--recordings-dir", "relative"])
        .output()
        .unwrap();
    assert!(!relative.status.success());
}

#[test]
fn malformed_and_unknown_requests_fail_fast_without_echoing_input() {
    let dir = tempfile::tempdir().unwrap();
    let mut recorder = Recorder::spawn(dir.path());
    recorder.raw(r#"{"id": 4, "op": "start", "token": "secret-token"}"#);
    let reply = recorder.next(5);
    assert_eq!(reply["id"], 4);
    assert_eq!(reply["ok"], false);
    assert!(!reply.to_string().contains("secret-token"));
    recorder.raw("not json");
    assert_eq!(recorder.next(5)["id"], Value::Null);
    recorder.send(&json!({"id": 5, "op": "stop", "guild_id": "8"}));
    let reply = recorder.next(5);
    assert_eq!(reply["code"], "not_recording");
    assert_eq!(
        (reply["id"].as_u64(), reply["ok"].as_bool()),
        (Some(5), Some(false))
    );
    recorder.send(
        &json!({"id": 6, "op": "update", "guild_id": "8", "channel_id": "1",
        "user_id": "2", "session_id": "s", "endpoint": "e", "token": "t"}),
    );
    assert_eq!(recorder.next(5)["ok"], false);
    assert!(recorder.close().is_empty());
}

#[test]
fn an_unreachable_voice_server_fails_the_start_and_marks_the_recording_failed() {
    let dir = tempfile::tempdir().unwrap();
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = closed.local_addr().unwrap().to_string();
    drop(closed);
    let mut recorder = Recorder::spawn(dir.path());
    recorder.send(&start(1, &endpoint));
    // Songbird retries with backoff before giving up.
    let reply = recorder.next(40);
    assert_eq!(
        (reply["id"].as_u64(), reply["ok"].as_bool()),
        (Some(1), Some(false))
    );
    assert!(reply["error"]
        .as_str()
        .unwrap()
        .starts_with("could not join the voice channel"));
    let manifest = manifest(dir.path(), &reply);
    assert_eq!(manifest["status"], "failed");
    // The guild is free again for a new attempt.
    recorder.send(&json!({"id": 2, "op": "stop", "guild_id": "1234567890123456789"}));
    assert_eq!(recorder.next(5)["ok"], false);
    assert!(recorder.close().is_empty());
}

#[test]
fn stop_during_the_handshake_cancels_the_start_and_duplicates_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    // Accepts TCP but never completes TLS: the join stays pending.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = silent.local_addr().unwrap().to_string();
    let mut recorder = Recorder::spawn(dir.path());
    recorder.send(&start(1, &endpoint));
    recorder.send(&start(2, &endpoint));
    let duplicate = recorder.next(5);
    assert_eq!(
        (duplicate["id"].as_u64(), duplicate["ok"].as_bool()),
        (Some(2), Some(false))
    );
    // Credentials that arrive mid-handshake are accepted and deferred.
    let mut update = start(3, &endpoint);
    update["op"] = json!("update");
    update["token"] = json!("fresh");
    recorder.send(&update);
    assert_eq!(recorder.next(5)["ok"], true);
    recorder
        .send(&json!({"id": 4, "op": "stop", "guild_id": "1234567890123456789", "reason": "user"}));
    let cancelled = recorder.next(10);
    assert_eq!(
        (cancelled["id"].as_u64(), cancelled["ok"].as_bool()),
        (Some(1), Some(false))
    );
    let stopped = recorder.next(5);
    assert_eq!(
        (stopped["id"].as_u64(), stopped["ok"].as_bool()),
        (Some(4), Some(true))
    );
    assert_eq!(manifest(dir.path(), &stopped)["status"], "failed");
    assert!(recorder.close().is_empty());
}

#[test]
fn closing_stdin_finalises_pending_work_and_exits_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = silent.local_addr().unwrap().to_string();
    let mut recorder = Recorder::spawn(dir.path());
    recorder.send(&start(1, &endpoint));
    thread::sleep(Duration::from_millis(200));
    let output = recorder.close();
    assert_eq!(output.len(), 1, "{output:?}");
    assert_eq!(
        (output[0]["id"].as_u64(), output[0]["ok"].as_bool()),
        (Some(1), Some(false))
    );
    assert_eq!(manifest(dir.path(), &output[0])["status"], "failed");
}
