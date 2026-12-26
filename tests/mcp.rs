mod common;

#[cfg(unix)]
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::sleep;
use std::time::{Duration, Instant};

use common::TestRepo;
use serde_json::{Value, json};

/// A minimal MCP client that speaks raw JSON-RPC, so that the wire format is
/// tested too.
struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    id: u64,
}

impl Client {
    fn start(repo: &TestRepo, name: &str) -> Self {
        let mut child = repo
            .command(&["serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        let mut client = Self {
            stdin: child.stdin.take(),
            child,
            lines,
            id: 0,
        };
        let answer = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": name, "version": "1.0"}
            }),
        );
        assert_eq!(answer["result"]["serverInfo"]["name"], "baton");
        client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn begin(&mut self, method: &str, params: Value) -> u64 {
        self.id += 1;
        let id = self.id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin(method, params);
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(30)).unwrap();
            // Fails if anything but protocol messages reaches stdout.
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return message;
            }
        }
    }

    /// Returns the text of the answer, and whether the tool reported an error.
    fn call(&mut self, tool: &str, arguments: Value) -> (String, bool) {
        let params = json!({"name": tool, "arguments": arguments});
        let answer = self.request("tools/call", params);
        if let Some(error) = answer.get("error") {
            return (error.to_string(), true);
        }
        let result = &answer["result"];
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        (text, result["isError"] == true)
    }

    fn ok(&mut self, tool: &str, arguments: Value) -> String {
        let (text, is_error) = self.call(tool, arguments);
        assert!(!is_error, "{tool}: {text}");
        text
    }

    fn stop(mut self) {
        drop(self.stdin.take());
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "did not exit");
            sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn all_five_tools_work_and_a_second_agent_can_continue() {
    let repo = TestRepo::with_check("grep -q two a.txt", 60);
    let mut first = Client::start(&repo, "agent-one");

    let list = first.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "baton_changes",
            "baton_recall",
            "baton_record",
            "baton_status",
            "baton_verify"
        ]
    );

    let verified = first.ok("baton_verify", json!({"checks": ["test"]}));
    assert!(verified.contains("test: passed (observed"), "{verified}");
    repo.write("a.txt", "one\n");
    let verified = first.ok("baton_verify", json!({}));
    assert!(verified.contains("test: FAILED"), "{verified}");
    assert!(verified.contains("changed since: a.txt"), "{verified}");
    first.ok(
        "baton_record",
        json!({"kind": "decision", "text": "Use SQLite", "reason": "must work offline"}),
    );
    first.ok(
        "baton_record",
        json!({"kind": "next_step", "text": "Restore line two", "files": ["a.txt"]}),
    );
    let saved = first.ok(
        "baton_record",
        json!({"kind": "handoff", "text": "Stopping here"}),
    );
    assert_eq!(saved, "Saved handoff #3\n");

    // A second server runs at the same time, as another agent would start it.
    let mut second = Client::start(&repo, "agent-two");
    let status = second.ok("baton_status", json!({}));
    for part in [
        "GOAL      demo",
        "test  FAILED (observed, current code)",
        "CHANGED   a.txt +0 -1",
        "DECIDED   #1 Use SQLite: must work offline (claimed)",
        "NEXT      #2 Restore line two (claimed)",
        "HANDOFF   #3 Stopping here (claimed)",
    ] {
        assert!(status.contains(part), "{part}\n{status}");
    }
    let recalled = second.ok("baton_recall", json!({"query": "sqlite"}));
    assert!(recalled.contains("claimed by agent-one 1.0"), "{recalled}");
    let diff = second.ok("baton_changes", json!({"path": "a.txt"}));
    assert!(diff.contains("\n-two\n"), "{diff}");
    repo.write("a.txt", "one\ntwo\n");
    let changes = second.ok("baton_changes", json!({"since": "last_handoff"}));
    assert!(changes.contains("a.txt"), "{changes}");
    second.ok(
        "baton_record",
        json!({"kind": "handoff", "text": "Fixed", "resolves": 2}),
    );
    let status = first.ok("baton_status", json!({}));
    assert!(!status.contains("NEXT"), "{status}");
    first.stop();
    second.stop();
}

#[test]
fn bad_input_gives_useful_errors_and_no_command_can_be_passed() {
    let repo = TestRepo::with_check("true", 60);
    let mut client = Client::start(&repo, "agent");
    for (tool, arguments, message) in [
        (
            "baton_verify",
            json!({"checks": ["nope"]}),
            "Configured checks: test",
        ),
        (
            "baton_verify",
            json!({"command": "touch pwned"}),
            "unknown field",
        ),
        (
            "baton_changes",
            json!({"path": "../../etc/passwd"}),
            "leaves the repo",
        ),
        ("baton_changes", json!({"since": "nope"}), "is not a commit"),
        (
            "baton_record",
            json!({"kind": "decision", "text": "x"}),
            "needs a reason",
        ),
        (
            "baton_record",
            json!({"kind": "rumour", "text": "x"}),
            "unknown variant",
        ),
    ] {
        let (text, is_error) = client.call(tool, arguments);
        assert!(is_error, "{tool}: {text}");
        assert!(text.contains(message), "{tool}: {text}");
    }
    repo.set_check("touch pwned", 60);
    let (text, is_error) = client.call("baton_verify", json!({}));
    assert!(is_error && text.contains("baton trust"), "{text}");
    assert!(!repo.path().join("pwned").exists());
    client.stop();
}

#[test]
fn the_watcher_notices_an_edit_that_was_undone() {
    // The folder is new, so the watcher has to pick it up while running.
    let script = "cp sub/f.txt keep.ignored; echo x >> sub/f.txt; sleep 0.3; \
                  cat keep.ignored > sub/f.txt; echo y > note.ignored; sleep 0.3";
    let repo = TestRepo::with_check(script, 60);
    let mut client = Client::start(&repo, "agent");
    repo.write("sub/f.txt", "original\n");
    sleep(Duration::from_secs(1));
    let text = client.ok("baton_verify", json!({}));
    let note = "edited and restored during the run: sub/f.txt\n";
    assert!(text.contains(note), "{text}");
    client.stop();
}

#[cfg(unix)]
#[test]
fn closing_the_connection_or_cancelling_stops_the_check() {
    for cancel in [true, false] {
        let repo = TestRepo::with_check("echo $$ > pid.ignored; exec sleep 300", 600);
        let mut client = Client::start(&repo, "agent");
        let id = client.begin(
            "tools/call",
            json!({"name": "baton_verify", "arguments": {}}),
        );
        let start = Instant::now();
        let pid = loop {
            let text = fs::read_to_string(repo.path().join("pid.ignored")).unwrap_or_default();
            if text.ends_with('\n') {
                break text.trim().to_string();
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            sleep(Duration::from_millis(20));
        };
        if cancel {
            client.send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": id}
            }));
        } else {
            drop(client.stdin.take());
        }
        let stat = format!("/proc/{pid}/stat");
        let start = Instant::now();
        while fs::read_to_string(&stat).is_ok_and(|text| !text.contains(") Z")) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "cancel: {cancel}"
            );
            sleep(Duration::from_millis(20));
        }
        client.stop();
    }
}

#[test]
fn serving_a_folder_without_git_explains_the_problem() {
    let repo = TestRepo::new();
    let plain = tempfile::TempDir::new().unwrap();
    let folder = plain.path().to_str().unwrap();
    let output = repo.baton(&["serve", "--repo", folder], "");
    assert!(!output.status.success() && output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("not inside a Git repository"), "{error}");
}
