//! The server as an agent meets it: a process on the other end of a pipe.
//!
//! Every other test here calls the tools as Rust functions, which proves what
//! they compute and nothing about whether an agent can reach them. The
//! handshake, the tool listing and the call framing all live in the protocol
//! layer, so a version bump that changed any of them would leave those tests
//! green and every client unable to connect.

#![allow(missing_docs)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixture_vault")
}

/// A running server, and the two ends of the pipe to it.
struct Server {
    child: Child,
    /// Taken when the test wants the server to see end of input.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Server {
    fn start(root: &Path) -> Self {
        Self::start_with(root, &[])
    }

    fn start_with(root: &Path, env: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vissue-mcp"))
            .envs(env.iter().copied())
            .env("VISSUE_ROOT", root)
            .env("VISSUE_PREFIX", "Software")
            .env("VISSUE_AGENT", "mcp-stdio-test")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn vissue-mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 0,
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write(&msg);
    }

    fn write(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin is still open");
        writeln!(stdin, "{msg}").expect("write");
        stdin.flush().expect("flush");
    }

    /// Let the server see end of input, and report how it exited.
    fn close_and_wait(&mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        self.child.wait().expect("wait")
    }

    /// Send a request and return its id.
    fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// The next message on the pipe.
    fn read(&mut self) -> Value {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read");
        assert!(read > 0, "the server closed the pipe");
        serde_json::from_str(&line).unwrap_or_else(|err| panic!("not JSON: {err}: {line:?}"))
    }

    /// Send a request and read until the reply carrying its id.
    ///
    /// Anything else on the pipe is a notification the server chose to send,
    /// which is not what this call is waiting for.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        loop {
            let value = self.read();
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
        }
    }

    fn handshake(&mut self) -> Value {
        self.handshake_at("2024-11-05")
    }

    fn handshake_at(&mut self, protocol_version: &str) -> Value {
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": "vissue-stdio-test", "version": "0"},
            }),
        );
        self.notify("notifications/initialized", json!({}));
        init
    }

    /// The text of a tool result, which is where every tool answers.
    fn call_text(&mut self, name: &str, arguments: Value) -> Result<String, Value> {
        let reply = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        if let Some(err) = reply.get("error") {
            return Err(err.clone());
        }
        let result = &reply["result"];
        if result["isError"].as_bool().unwrap_or(false) {
            return Err(result.clone());
        }
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        Ok(text)
    }
}

/// The memory the server allocated, in KiB, swapped out or not.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn held_kib(server: &Server) -> usize {
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.child.id())).unwrap();
    ["RssAnon:", "VmSwap:"]
        .iter()
        .filter_map(|key| status.lines().find_map(|line| line.strip_prefix(key)))
        .filter_map(|value| value.split_whitespace().next()?.parse::<usize>().ok())
        .sum()
}

/// Once no call has come for the quiet window, the memory a burst of calls
/// took is gone from the process. A server told to keep it still has it, so
/// the release is the server's doing and not the allocator's.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn a_quiet_server_gives_back_what_a_burst_took() {
    const ISSUES: usize = 3_000;
    const BODY_KIB: usize = 10;
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("Software/bulk");
    std::fs::create_dir_all(&project).unwrap();
    let body =
        "Sixty-three characters of prose about a piece of work, a line.\n".repeat(16 * BODY_KIB);
    let mut board = String::from("#+TITLE: bulk issues\n#+VISSUE: 1\n#+CATEGORY: bulk\n");
    for n in 0..ISSUES {
        board.push_str(&format!(
            "\n* TODO [#C] Issue {n}\n:PROPERTIES:\n:ID:         bulk-{n:04}\n:CREATED:    [2026-10-04 Sun]\n:END:\n\n{body}"
        ));
    }
    std::fs::write(project.join("issues.org"), board).unwrap();

    let [mut quick, mut keeping] = ["1", "0"].map(|window| {
        let mut server = Server::start_with(dir.path(), &[("VISSUE_MCP_IDLE_DROP", window)]);
        server.handshake();
        server
    });
    let started = held_kib(&quick);
    for server in [&mut quick, &mut keeping] {
        let mut waiting: Vec<i64> = [
            "vissue_graph",
            "vissue_roadmap",
            "vissue_cycles",
            "vissue_check",
            "vissue_hygiene",
            "vissue_claims",
            "vissue_ready",
            "vissue_count",
        ]
        .map(|tool| server.send("tools/call", json!({"name": tool, "arguments": {}})))
        .into();
        while !waiting.is_empty() {
            let reply = server.read();
            assert!(reply.get("error").is_none(), "{reply}");
            waiting.retain(|id| reply["id"].as_i64() != Some(*id));
        }
    }

    let text = ISSUES * BODY_KIB;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while held_kib(&quick) > started + text / 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "{started} KiB at the start and {} KiB after the quiet window",
            held_kib(&quick)
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(
        held_kib(&keeping) > started + text / 2,
        "{} KiB in the server that keeps its memory",
        held_kib(&keeping)
    );
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_server_completes_a_handshake_and_names_itself() {
    let mut server = Server::start(&fixture_root());
    let init = server.handshake();
    assert!(init.get("error").is_none(), "{init}");

    let info = &init["result"]["serverInfo"];
    assert_eq!(info["name"], "vissue", "{init}");
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"), "{init}");
    assert!(
        init["result"]["capabilities"].get("tools").is_some(),
        "a server with no tools capability offers an agent nothing: {init}"
    );
}

#[test]
fn every_tool_is_listed_with_a_schema_an_agent_can_fill_in() {
    let mut server = Server::start(&fixture_root());
    server.handshake();

    let listed = server.request("tools/list", json!({}));
    let tools = listed["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools array: {listed}"));
    assert!(tools.len() > 20, "only {} tools listed", tools.len());

    for tool in tools {
        let name = tool["name"].as_str().unwrap_or_default();
        assert!(name.starts_with("vissue_"), "odd tool name: {name}");
        assert!(
            tool["description"].as_str().is_some_and(|d| !d.is_empty()),
            "{name} has no description for an agent to read"
        );
        // Without a schema an agent cannot know what to pass.
        assert_eq!(
            tool["inputSchema"]["type"], "object",
            "{name} has no object input schema: {tool}"
        );
    }

    // What the binary lists is what the crate implements.
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server.rs"))
            .expect("server.rs");
    let implemented = source
        .lines()
        .filter_map(|l| l.trim().strip_prefix("async fn "))
        .filter_map(|rest| rest.split('(').next())
        .filter(|n| n.starts_with("vissue_"))
        .count();
    assert_eq!(
        tools.len(),
        implemented,
        "the wire lists {} tools, the crate defines {implemented}",
        tools.len()
    );
}

#[test]
fn a_read_tool_answers_over_the_pipe() {
    let mut server = Server::start(&fixture_root());
    server.handshake();

    let ready = server.call_text("vissue_ready", json!({})).expect("ready");
    assert!(!ready.trim().is_empty(), "ready answered nothing");

    let shown = server
        .call_text("vissue_show", json!({"issue_id": "atlas-2c3d"}))
        .expect("show");
    let detail: Value = serde_json::from_str(&shown).expect("show returns JSON");
    assert_eq!(detail["id"], "atlas-2c3d", "{detail}");
    assert!(
        detail["body"].as_str().is_some_and(|b| !b.is_empty()),
        "the detail an agent receives carries no body: {detail}"
    );

    // The whole heading, for handing the issue over as a specification.
    let org = server
        .call_text("vissue_org", json!({"issue_id": "atlas-2c3d"}))
        .expect("org");
    assert!(org.starts_with("* "), "{org}");
    assert!(org.contains(":ID:"), "{org}");
}

/// The list and ready rows are a JSON array. Before protocol 2026-07-28 a
/// client accepts only an object as `structuredContent` or `outputSchema`
/// (SEP-2106, modelcontextprotocol/rust-sdk#933), so on those versions the
/// rows have to arrive as the one text block.
#[test]
fn rows_reach_a_client_on_every_protocol_version() {
    for requested in ["2025-06-18", "2026-07-28"] {
        let mut server = Server::start(&fixture_root());
        let init = server.handshake_at(requested);
        let negotiated = init["result"]["protocolVersion"]
            .as_str()
            .unwrap_or_else(|| panic!("no protocol version: {init}"))
            .to_string();
        let legacy = negotiated.as_str() < "2026-07-28";

        let listed = server.request("tools/list", json!({}));
        for tool in listed["result"]["tools"].as_array().expect("tools") {
            if let Some(schema) = tool.get("outputSchema") {
                assert!(
                    !legacy || schema["type"] == "object",
                    "{negotiated}: a non-object output schema: {tool}"
                );
            }
        }

        for (name, rows_expected) in [("vissue_list", None), ("vissue_ready", Some(3))] {
            let reply = server.request("tools/call", json!({"name": name, "arguments": {}}));
            assert!(reply.get("error").is_none(), "{negotiated} {name}: {reply}");
            let result = &reply["result"];
            assert!(
                !result["isError"].as_bool().unwrap_or(false),
                "{negotiated} {name}: {result}"
            );
            let blocks = result["content"].as_array().expect("content");
            assert_eq!(blocks.len(), 1, "{negotiated} {name}: {result}");
            let rows: Value = serde_json::from_str(blocks[0]["text"].as_str().unwrap_or_default())
                .unwrap_or_else(|err| panic!("{negotiated} {name}: {err}: {result}"));
            let array = rows
                .as_array()
                .unwrap_or_else(|| panic!("{negotiated} {name}: not rows: {rows}"));
            assert!(!array.is_empty(), "{negotiated} {name}: no rows");
            assert!(
                array.iter().all(|row| row["id"].is_string()),
                "{negotiated} {name}: {rows}"
            );
            if let Some(n) = rows_expected {
                assert_eq!(array.len(), n, "{negotiated} {name}: {rows}");
            }
            if let Some(structured) = result.get("structuredContent") {
                assert!(
                    !legacy || structured.is_object(),
                    "{negotiated} {name}: non-object structuredContent: {result}"
                );
                assert_eq!(structured, &rows, "{negotiated} {name}: {result}");
            }
        }
    }
}

/// The tool result is what the caller is shown. This server's stderr is
/// discarded, so a warning that lived only there would never arrive.
#[test]
fn vissue_org_puts_a_credential_warning_in_the_tool_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("Software")).expect("projects dir");
    let mut server = Server::start(dir.path());
    server.handshake();

    let carrier = concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----");
    let made = server
        .call_text(
            "vissue_create",
            json!({
                "project": "atlas",
                "title": "Carries a key by mistake",
                "body": carrier,
            }),
        )
        .expect("create");
    let id = made.split_whitespace().next().expect("an id").to_string();

    let org = server
        .call_text("vissue_org", json!({"issue_id": id}))
        .expect("org");
    let label = org.lines().next().unwrap_or_default();
    assert!(label.starts_with("[warn]"), "{org}");
    assert!(label.contains("secret material"), "{label}");
    assert!(label.contains("returned as stored"), "{label}");
    assert!(
        !label.contains("PRIVATE"),
        "the label repeated the material: {label}"
    );
    assert!(org.contains(carrier), "the heading was withheld: {org}");
    assert!(org.contains("* TODO"), "{org}");
}

/// `vissue_show` sends a reader to this resource for the body. The org
/// item stays the heading. The label is the next content item, because
/// this server's stderr is discarded.
#[test]
fn the_issue_resource_keeps_org_bytes_and_adds_a_warning_item() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("Software")).expect("projects dir");
    let mut server = Server::start(dir.path());
    server.handshake();

    let plain = server
        .call_text(
            "vissue_create",
            json!({"project": "atlas", "title": "Ordinary heading", "body": "Scope: nothing secret."}),
        )
        .expect("create");
    let plain_id = plain.split_whitespace().next().expect("an id").to_string();
    let plain_read = server.request(
        "resources/read",
        json!({"uri": format!("vissue://issue/{plain_id}")}),
    );
    assert!(plain_read.get("error").is_none(), "{plain_read}");
    let plain_contents = plain_read["result"]["contents"]
        .as_array()
        .expect("contents");
    assert_eq!(plain_contents.len(), 1, "{plain_read}");
    assert_eq!(plain_contents[0]["mimeType"], "text/x-org");
    assert!(
        plain_contents[0]["text"]
            .as_str()
            .unwrap_or_default()
            .starts_with("* "),
        "{plain_read}"
    );

    let carrier = concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----");
    let made = server
        .call_text(
            "vissue_create",
            json!({
                "project": "atlas",
                "title": "Carries a key by mistake",
                "body": carrier,
            }),
        )
        .expect("create");
    let id = made.split_whitespace().next().expect("an id").to_string();
    let read = server.request(
        "resources/read",
        json!({"uri": format!("vissue://issue/{id}")}),
    );
    assert!(read.get("error").is_none(), "{read}");
    let contents = read["result"]["contents"].as_array().expect("contents");
    assert_eq!(contents.len(), 2, "{read}");
    let org = contents[0]["text"].as_str().unwrap_or_default();
    assert_eq!(contents[0]["mimeType"], "text/x-org");
    assert!(org.starts_with("* TODO"), "{org}");
    assert!(org.contains(carrier), "the heading was withheld: {org}");
    assert!(
        !org.contains("[warn]"),
        "the org bytes include the label: {org}"
    );
    let label = contents[1]["text"].as_str().unwrap_or_default();
    assert_eq!(contents[1]["mimeType"], "text/plain");
    assert!(label.starts_with("[warn]"), "{label}");
    assert!(label.contains("secret material"), "{label}");
    assert!(label.contains("returned as stored"), "{label}");
    assert!(
        !label.contains("PRIVATE"),
        "the label repeated the material: {label}"
    );
}

#[test]
fn a_write_tool_changes_the_tracker_over_the_pipe() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("Software")).expect("projects dir");
    let mut server = Server::start(dir.path());
    server.handshake();

    let made = server
        .call_text(
            "vissue_create",
            json!({"project": "atlas", "title": "Made over stdio"}),
        )
        .expect("create");
    let id = made.split_whitespace().next().expect("an id").to_string();
    assert!(id.starts_with("atlas-"), "{made}");

    // A report with markdown in it, as an agent writes back.
    server
        .call_text(
            "vissue_append",
            json!({"issue_id": id, "text": "## Done\n\n* took the pipe\n"}),
        )
        .expect("append");

    let org = server
        .call_text("vissue_org", json!({"issue_id": id}))
        .expect("org");
    assert!(org.contains("took the pipe"), "{org}");

    // Markdown in a body leaves the tracker readable.
    let check = server.call_text("vissue_check", json!({})).expect("check");
    assert!(check.contains("0 error(s)"), "{check}");
}

/// The whole handoff over the pipe an agent actually speaks: one unit of work
/// names what it produced, and the next one's working set carries the
/// accession to whoever picks it up.
#[test]
fn the_working_set_reaches_an_agent_over_the_pipe() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("Software")).expect("projects dir");
    let mut server = Server::start(dir.path());
    server.handshake();

    let id_of = |made: String| made.split_whitespace().next().expect("an id").to_string();
    let first = id_of(
        server
            .call_text(
                "vissue_create",
                json!({"project": "keys", "title": "Catalog the actions"}),
            )
            .expect("create"),
    );
    let second = id_of(
        server
            .call_text(
                "vissue_create",
                json!({"project": "keys", "title": "Write the schema"}),
            )
            .expect("create"),
    );
    server
        .call_text("vissue_update", json!({"issue_id": second, "block": first}))
        .expect("block");

    server
        .call_text(
            "vissue_deed",
            json!({"issue_id": first, "add": ["deed-file-catalog"]}),
        )
        .expect("deed");

    let recalled = server
        .call_text("vissue_recall", json!({"issue_id": second}))
        .expect("recall");
    assert!(
        recalled.contains(&first),
        "the input is missing: {recalled}"
    );
    assert!(
        recalled.contains("deed-file-catalog"),
        "the input's product is the point: {recalled}"
    );

    // And the refusal an agent needs to see rather than a citation that
    // resolves to nothing.
    let refused = server.call_text(
        "vissue_deed",
        json!({"issue_id": second, "add": ["/tmp/note.md"]}),
    );
    assert!(refused.is_err(), "{refused:?}");
}

#[test]
fn failures_come_back_as_errors_rather_than_a_dropped_pipe() {
    let mut server = Server::start(&fixture_root());
    server.handshake();

    let unknown_id = server
        .call_text("vissue_show", json!({"issue_id": "atlas-zzzz"}))
        .expect_err("an unknown id is an error");
    assert!(
        format!("{unknown_id}").contains("atlas-zzzz"),
        "{unknown_id}"
    );

    let unknown_tool = server.call_text("vissue_nope", json!({}));
    assert!(unknown_tool.is_err(), "an unknown tool answered anyway");

    // Bad arguments are refused without taking the server down.
    let bad_args = server.call_text("vissue_show", json!({}));
    assert!(bad_args.is_err(), "a call with no id was accepted");

    // Still serving after all three.
    let ready = server.call_text("vissue_ready", json!({})).expect("ready");
    assert!(!ready.trim().is_empty());
}

#[test]
fn closing_the_pipe_ends_the_server() {
    let mut server = Server::start(&fixture_root());
    server.handshake();
    server.call_text("vissue_ready", json!({})).expect("ready");

    // An agent that goes away leaves the server nothing to read. It should
    // exit rather than sit on a dead pipe holding the tracker open.
    let status = server.close_and_wait();
    assert!(status.success(), "exited with {status}");
}

#[test]
fn schedule_and_bottlenecks_answer_over_the_pipe() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("Software")).expect("projects dir");
    let mut server = Server::start(dir.path());
    server.handshake();

    let id_of = |made: String| made.split_whitespace().next().expect("an id").to_string();
    let first = id_of(
        server
            .call_text(
                "vissue_create",
                json!({
                    "project": "atlas",
                    "title": "Core parser",
                    "files": ["crates/core/src/**"],
                    "effort": "2h",
                }),
            )
            .expect("create first"),
    );
    let second = id_of(
        server
            .call_text(
                "vissue_create",
                json!({
                    "project": "atlas",
                    "title": "CLI driver",
                    "files": ["crates/cli/src/main.rs"],
                    "effort": "3h",
                }),
            )
            .expect("create second"),
    );
    server
        .call_text(
            "vissue_update",
            json!({
                "issue_id": second,
                "block": first,
                "effort": "4h",
            }),
        )
        .expect("update second");

    let sched_raw = server
        .call_text(
            "vissue_schedule",
            json!({
                "project": "atlas",
                "workers": 2,
                "unscoped": "warn",
            }),
        )
        .expect("schedule");
    let sched: Value = serde_json::from_str(&sched_raw).expect("schedule json");
    assert_eq!(sched["total_work"], 6, "{sched}");
    assert_eq!(sched["makespan"], 6, "{sched}");
    assert_eq!(sched["critical_path"], json!([first, second]), "{sched}");

    let bottle_raw = server
        .call_text("vissue_bottlenecks", json!({"project": "atlas"}))
        .expect("bottlenecks");
    let bottle: Value = serde_json::from_str(&bottle_raw).expect("bottlenecks json");
    assert_eq!(bottle["open_issues"], 2, "{bottle}");
    assert_eq!(bottle["open_edges"], 1, "{bottle}");
}
