//! The `fabro judgment` verb (denkhaus/work#1858): one judgment client
//! over `fabro_llm::judgment`, the log schema in Rust, and fail-open on
//! every path. Pins the verb's log line and stdout record against the
//! golden lines the nu session tool produced for the same inputs
//! (`fixtures/judgment`), and the thin nu wrapper's forwarding to the
//! verb. The wrapper tests spawn nu and skip when it is not on PATH (the
//! toolchain image carries the vendored nu).

#![expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "spawns the CLI and the nu scripts synchronously; test infrastructure, not a Tokio path"
)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use fabro_test::{fabro_snapshot, test_context};
use httpmock::MockServer;
use serde_json::{Value, json};

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/it/cmd/fixtures/judgment"
);

fn fixture(name: &str) -> String {
    std::fs::read_to_string(Path::new(FIXTURES).join(name))
        .unwrap_or_else(|error| panic!("fixture {name}: {error}"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .map(Path::to_path_buf)
        .expect("repo root")
}

/// The directory of the `fabro` binary under test, for a PATH that makes
/// `fabro` resolve to it inside the nu wrappers.
fn binary_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fabro"))
        .parent()
        .expect("the binary's directory")
        .to_path_buf()
}

/// A PATH with `directory` in front, so `fabro` (or a stand-in) resolves
/// there inside a nu wrapper.
fn path_with(directory: PathBuf) -> std::ffi::OsString {
    std::env::join_paths(std::iter::once(directory).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .expect("PATH")
}

/// A throwaway home directory: the canonical session log lands under
/// it, never under the developer's.
struct Scratch {
    dir: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("scratch dir"),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// The verb under test. It needs no server: a plain process with a
/// scratch home, no credential and no upgrade check, so the test does
/// not depend on the session-seeding harness.
fn verb(scratch: &Scratch) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fabro"));
    command
        .arg("judgment")
        .env("HOME", scratch.dir.path())
        .env("FABRO_NO_UPGRADE_CHECK", "true")
        .env("FABRO_TELEMETRY", "off")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("XDG_STATE_HOME")
        .current_dir(scratch.dir.path());
    command
}

/// The stub answers the golden lines were captured against: a choice, a
/// noul and a score answer, and `usage.cost`.
fn stub_answers() -> Value {
    json!({
        "answers": {
            "verdict_pre_screen": {
                "type": "choice",
                "choice": "changes_requested",
                "probabilities": {"approved": 0.2, "changes_requested": 0.8},
                "confidence": 0.77
            },
            "appetite": {"type": "noul", "noul": 0.25},
            "risk": {
                "type": "score",
                "score": 0.4,
                "legend": {"0": "low"},
                "probabilities": {"0": 0.65, "1": 0.35},
                "confidence": 0.7
            }
        },
        "usage": {"cost": 0.00003},
        "model": "typesafe/jev-1.13"
    })
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text.trim()).expect("one JSON value")
}

/// Both sides without the wall-clock fields, compared field by field AND
/// in key order: the corpus is read as JSON lines, and the nu scripts
/// wrote their keys in a fixed order.
fn assert_same_shape(actual: &Value, expected: &Value) {
    // Key order first, on the untouched objects (serde_json's `remove`
    // swaps the last key into the freed slot).
    assert_eq!(
        actual
            .as_object()
            .expect("object")
            .keys()
            .collect::<Vec<_>>(),
        expected
            .as_object()
            .expect("object")
            .keys()
            .collect::<Vec<_>>(),
        "key order"
    );
    let strip = |value: &Value| {
        value
            .as_object()
            .expect("object")
            .iter()
            .filter(|(key, _)| key.as_str() != "ts" && key.as_str() != "latency_ms")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<serde_json::Map<String, Value>>()
    };
    assert_eq!(Value::Object(strip(actual)), Value::Object(strip(expected)));
}

fn ts_is_local_rfc3339(line: &Value) {
    let ts = line["ts"].as_str().expect("ts is a string");
    chrono::DateTime::parse_from_rfc3339(ts).expect("ts is RFC 3339");
    assert!(
        ts.contains('+') || ts[19..].contains('-'),
        "the local offset, not Zulu: {ts}"
    );
}

fn log_line(path: &Path) -> Value {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let mut lines = text.lines();
    let line = parse(lines.next().expect("one log line"));
    assert!(
        lines.next().is_none(),
        "exactly one line in {}",
        path.display()
    );
    line
}

fn stdout_record(output: &std::process::Output) -> Value {
    parse(&String::from_utf8_lossy(&output.stdout))
}

#[test]
fn help() {
    let context = test_context!();
    let mut cmd = context.command();
    cmd.args(["judgment", "--help"]);
    fabro_snapshot!(context.filters(), cmd, @r#"
    success: true
    exit_code: 0
    ----- stdout -----
    Ask the judgment model over a request (advisory, fail-open)

    Usage: fabro judgment [OPTIONS]

    Options:
          --json                Output as JSON [env: FABRO_JSON=]
          --request <PATH>      JSON file with {state, questions}; omit to read stdin
          --debug               Enable DEBUG-level logging (default is INFO) [env: FABRO_DEBUG=]
          --model <MODEL>       Wire model id; defaults to the engine's judgment model [default: jev-latest]
          --endpoint <URL>      Judgment endpoint (ops seam: proxies, scripted twins); defaults to the engine's endpoint [default: https://openrouter.ai/api/v1/systemone]
          --no-upgrade-check    Disable automatic upgrade check [env: FABRO_NO_UPGRADE_CHECK=true]
          --log-file <PATH>     Where the log line is appended; omit for the canonical session log, "-" to log nowhere
          --quiet               Suppress non-essential output [env: FABRO_QUIET=]
          --skill <SKILL>       Provenance: the calling skill (integrate, iterate, ...) [default: ""]
          --verbose             Enable verbose output [env: FABRO_VERBOSE=]
          --phase <PHASE>       Provenance: the phase inside the skill [default: ""]
          --subject <SUBJECT>   Provenance: the judged object (commit sha, file, seed id) [default: ""]
          --run-id <RUN_ID>     Provenance: the run whose hook asks (switches to the run log shape)
          --node <NODE>         Provenance: the node that just completed (needs --run-id)
          --visit <VISIT>       Provenance: the visit number of that node in the run (needs --run-id)
          --max-time <SECONDS>  Outbound call budget in seconds [default: 30]
      -h, --help                Print help
    ----- stderr -----
    "#);
}

/// The pin against the nu session tool: the same request, the same stub
/// answers, the same line and record (wall clock aside).
#[test]
fn ok_line_and_record_match_the_nu_session_tool() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("POST")
            .path("/")
            .header("Authorization", "Bearer twin-key")
            .body_includes("\"model\":\"typesafe/jev-1.13\"")
            .body_includes("\"state\":\"Commit abc1234: a résumé of the change\\nwith two lines\"")
            .body_includes("\"verdict_pre_screen\":{\"type\":\"choice\"");
        then.status(200).json_body(stub_answers());
    });
    let scratch = Scratch::new();
    let log_file = scratch.path("judgments.jsonl");
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--endpoint",
            &server.url("/"),
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
            "--model",
            "typesafe/jev-1.13",
            "--skill",
            "integrate",
            "--phase",
            "commit-triage",
            "--subject",
            "abc1234",
        ])
        .env("OPENROUTER_API_KEY", "twin-key")
        .output()
        .expect("the verb runs");
    assert!(
        output.status.success(),
        "verb failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The request lands on the wire as written, with the model flag and
    // the credential — which never appears in the output.
    mock.assert_calls(1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("twin-key"),
        "the credential never prints: {stdout}"
    );

    let line = log_line(&log_file);
    assert_same_shape(&line, &parse(&fixture("nu-session-ok.line")));
    ts_is_local_rfc3339(&line);
    assert!(
        line["latency_ms"]
            .as_f64()
            .is_some_and(|latency| latency >= 0.0),
        "a measured latency: {line}"
    );
    assert_same_shape(
        &stdout_record(&output),
        &parse(&fixture("nu-session-ok.record")),
    );
}

/// A degraded call is still one line and one record, exit 0: the
/// endpoint-error shape the nu tool produced.
#[test]
fn endpoint_error_line_and_record_match_the_nu_session_tool() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("POST").path("/");
        then.status(500)
            .json_body(json!({"error": {"message": "boom from upstream"}}));
    });
    let scratch = Scratch::new();
    let log_file = scratch.path("judgments.jsonl");
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--endpoint",
            &server.url("/"),
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
            "--model",
            "typesafe/jev-1.13",
            "--skill",
            "iterate",
            "--phase",
            "x",
        ])
        .env("OPENROUTER_API_KEY", "twin-key")
        .output()
        .expect("the verb runs");
    assert_eq!(
        output.status.code(),
        Some(0),
        "fail-open: a degraded call exits 0\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut line = log_line(&log_file);
    let mut expected = parse(&fixture("nu-session-endpoint-error.line"));
    // The nu tool logged an empty hash on this path (its failure closure
    // captured the field before the request parsed); the verb records the
    // real digest — the one the ok line carries.
    let real_hash = parse(&fixture("nu-session-ok.line"))["questions_hash"].clone();
    assert_eq!(line["questions_hash"], real_hash);
    line["questions_hash"] = Value::String(String::new());
    expected["questions_hash"] = Value::String(String::new());
    assert_same_shape(&line, &expected);
    assert_same_shape(
        &stdout_record(&output),
        &parse(&fixture("nu-session-endpoint-error.record")),
    );
}

/// Missing credential: the cheapest fail-open path, no call made.
#[test]
fn missing_key_line_and_record_match_the_nu_session_tool() {
    let scratch = Scratch::new();
    let log_file = scratch.path("judgments.jsonl");
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
            "--model",
            "typesafe/jev-1.13",
            "--endpoint",
            "http://127.0.0.1:1/never-reached",
        ])
        .env_remove("OPENROUTER_API_KEY")
        .output()
        .expect("the verb runs");
    assert_eq!(output.status.code(), Some(0), "fail-open");
    let line = log_line(&log_file);
    assert_same_shape(&line, &parse(&fixture("nu-session-no-key.line")));
    assert_eq!(line["latency_ms"], 0.0);
    assert_same_shape(
        &stdout_record(&output),
        &parse(&fixture("nu-session-no-key.record")),
    );
}

/// The nu session tool crashed (exit 1, no record) on a 5xx with a
/// non-JSON body; the verb keeps the fail-open contract there.
#[test]
fn server_error_with_a_plain_text_body_degrades_without_failing() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("POST").path("/");
        then.status(500).body("upstream exploded");
    });
    let scratch = Scratch::new();
    let log_file = scratch.path("judgments.jsonl");
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--endpoint",
            &server.url("/"),
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
        ])
        .env("OPENROUTER_API_KEY", "twin-key")
        .output()
        .expect("the verb runs");
    assert_eq!(output.status.code(), Some(0), "fail-open");
    let line = log_line(&log_file);
    assert_eq!(line["degraded"], true);
    assert_eq!(line["error"], "endpoint error: upstream exploded");
    assert_eq!(
        line["model"],
        fabro_llm::DEFAULT_MODEL,
        "the engine default without a flag"
    );
    assert!(line["answers"].is_null());
    let record = stdout_record(&output);
    assert_eq!(record["degraded"], true);
    assert_eq!(record["status"], Value::Null);
    assert_eq!(record["error"], "endpoint error: upstream exploded");
}

/// A request that cannot become a call degrades before any HTTP: stdin,
/// an unreadable file, invalid JSON, a non-object, and an empty state.
#[test]
fn unreadable_requests_degrade_before_any_call() {
    let scratch = Scratch::new();
    let dir = scratch.dir.path();
    std::fs::write(dir.join("bare.json"), "not json at all").expect("fixture");
    std::fs::write(dir.join("array.json"), "[1, 2]").expect("fixture");
    std::fs::write(dir.join("empty.json"), r#"{"state": "", "questions": {}}"#).expect("fixture");

    let log_file = dir.join("stdin.jsonl");
    let mut command = verb(&scratch);
    command
        .args([
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
            "--endpoint",
            "http://127.0.0.1:1/never-reached",
        ])
        .env("OPENROUTER_API_KEY", "twin-key");
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the verb spawns");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"not json at all")
        .expect("stdin writes");
    let output = child.wait_with_output().expect("the verb runs");
    assert_eq!(output.status.code(), Some(0), "fail-open on stdin");
    let record = stdout_record(&output);
    assert_eq!(record["degraded"], true, "stdin request: {record}");
    assert!(
        record["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("request not valid JSON")),
        "{record}"
    );
    assert_eq!(log_line(&log_file)["error"], record["error"]);

    for (file, error) in [
        ("missing.json", "request unreadable"),
        ("bare.json", "request not valid JSON"),
        ("array.json", "request not a JSON object"),
        (
            "empty.json",
            "request must carry non-empty state and questions",
        ),
    ] {
        let log_file = dir.join(format!("{file}.jsonl"));
        let output = verb(&scratch)
            .args([
                "--request",
                &dir.join(file).display().to_string(),
                "--log-file",
                log_file.to_str().expect("utf-8 path"),
                "--endpoint",
                "http://127.0.0.1:1/never-reached",
            ])
            .env("OPENROUTER_API_KEY", "twin-key")
            .output()
            .expect("the verb runs");
        assert_eq!(output.status.code(), Some(0), "fail-open on {file}");
        let record = stdout_record(&output);
        assert!(
            record["error"]
                .as_str()
                .is_some_and(|e| e.starts_with(error)),
            "{file}: {record}"
        );
        let line = log_line(&log_file);
        assert_eq!(line["degraded"], true, "{file}");
        assert_eq!(line["error"], record["error"], "{file}");
        assert_eq!(line["latency_ms"], 0.0, "{file}");
    }
}

/// Without --log-file the line lands in the canonical session log, one
/// file per day, under the local date.
#[test]
fn default_log_file_is_the_canonical_session_log() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("POST").path("/");
        then.status(200).json_body(stub_answers());
    });
    let scratch = Scratch::new();
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--endpoint",
            &server.url("/"),
        ])
        .env("OPENROUTER_API_KEY", "twin-key")
        .output()
        .expect("the verb runs");
    assert!(output.status.success());
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let canonical = scratch
        .dir
        .path()
        .join(".local/state/fabro-judgments")
        .join(format!("{today}.jsonl"));
    let line = log_line(&canonical);
    assert_eq!(line["skill"], "");
    assert_eq!(line["subject"], "", "empty provenance: {line}");
}

/// --log-file - logs nowhere: the record still prints.
#[test]
fn dash_log_file_logs_nowhere() {
    let scratch = Scratch::new();
    let output = verb(&scratch)
        .args([
            "--log-file",
            "-",
            "--endpoint",
            "http://127.0.0.1:1/never-reached",
        ])
        .output()
        .expect("the verb runs");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout_record(&output)["degraded"], true);
    let canonical = scratch.path(".local/state/fabro-judgments");
    assert!(
        !canonical.exists(),
        "no canonical log written under the dash: {}",
        canonical.display()
    );
}

/// The run provenance (--run-id) switches to the judgment hook's line:
/// its key order, `visit` as a number, and a nullable reason in
/// `degraded` — `no_key` for a missing credential, as the hook recorded
/// it.
#[test]
fn run_provenance_renders_the_hook_line() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("POST").path("/");
        then.status(200).json_body(stub_answers());
    });
    let scratch = Scratch::new();
    let dir = scratch.dir.path();

    let log_file = dir.join("run-a.jsonl");
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--endpoint",
            &server.url("/"),
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
            "--run-id",
            "twin-test",
            "--node",
            "reviewer",
            "--visit",
            "2",
        ])
        .env("OPENROUTER_API_KEY", "twin-key")
        .output()
        .expect("the verb runs");
    assert!(output.status.success());
    let line = log_line(&log_file);
    assert_eq!(
        line.as_object().expect("object").keys().collect::<Vec<_>>(),
        [
            "schema",
            "run_id",
            "node",
            "visit",
            "ts",
            "model",
            "questions_hash",
            "answers",
            "latency_ms",
            "cost_usd",
            "degraded",
        ]
    );
    assert_eq!(line["schema"], "fabro-judgment-v1");
    assert_eq!(line["run_id"], "twin-test");
    assert_eq!(line["node"], "reviewer");
    assert_eq!(line["visit"], 2);
    assert_eq!(line["model"], fabro_llm::DEFAULT_MODEL);
    assert_eq!(line["cost_usd"], 0.00003);
    assert_eq!(
        line["answers"],
        stub_answers()["answers"],
        "verbatim, legend included"
    );
    assert!(line["degraded"].is_null(), "an answered call: {line}");
    ts_is_local_rfc3339(&line);
    assert!(
        line["latency_ms"]
            .as_f64()
            .is_some_and(|latency| latency >= 0.0),
        "a measured latency: {line}"
    );

    let log_file = dir.join("run-b.jsonl");
    let output = verb(&scratch)
        .args([
            "--request",
            &format!("{FIXTURES}/request.json"),
            "--log-file",
            log_file.to_str().expect("utf-8 path"),
            "--run-id",
            "twin-test",
            "--node",
            "reviewer",
            "--endpoint",
            "http://127.0.0.1:1/never-reached",
        ])
        .env_remove("OPENROUTER_API_KEY")
        .output()
        .expect("the verb runs");
    assert_eq!(output.status.code(), Some(0));
    let line = log_line(&log_file);
    assert!(line["visit"].is_null(), "no visit given: {line}");
    assert!(
        line["latency_ms"].is_null(),
        "a call that never left the process: {line}"
    );
    assert!(line["answers"].is_null());
    assert_eq!(line["degraded"], "no_key");
    let record = stdout_record(&output);
    assert_eq!(record["degraded"], true);
    assert_eq!(record["error"], "no_key");
}

fn nu_available() -> bool {
    Command::new("nu")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// The nu session wrapper keeps today's argument shape and forwards to
/// the verb: same request, same flags, the same line.
#[test]
fn nu_wrapper_forwards_to_the_verb() {
    if !nu_available() {
        return;
    }
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("POST")
            .path("/")
            .header("Authorization", "Bearer twin-key");
        then.status(200).json_body(stub_answers());
    });
    let scratch = Scratch::new();
    let log_file = scratch.path("wrapped.jsonl");
    let mut command = Command::new("nu");
    command
        .arg(repo_root().join(".fabro/scripts/judgment.nu"))
        .arg("--request")
        .arg(Path::new(FIXTURES).join("request.json"))
        .arg("--endpoint")
        .arg(server.url("/"))
        .arg("--log-file")
        .arg(&log_file)
        .arg("--skill")
        .arg("integrate")
        .arg("--phase")
        .arg("commit-triage")
        .arg("--subject")
        .arg("abc1234")
        .env("OPENROUTER_API_KEY", "twin-key")
        .env_remove("FABRO_BIN")
        .env("PATH", path_with(binary_dir()));
    let output = command.output().expect("the wrapper runs");
    assert!(
        output.status.success(),
        "wrapper failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "no noise on stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    mock.assert_calls(1);
    let line = log_line(&log_file);
    let mut expected = parse(&fixture("nu-session-ok.line"));
    // The wrapper carries no model of its own: the engine default decides.
    assert_eq!(line["model"], fabro_llm::DEFAULT_MODEL);
    expected["model"] = json!(fabro_llm::DEFAULT_MODEL);
    assert_same_shape(&line, &expected);
    let record = stdout_record(&output);
    // The record names the model the endpoint reports answering.
    assert_eq!(record["model"], "typesafe/jev-1.13");
    assert_eq!(record["degraded"], false);
    assert_eq!(record["status"], "ok");
    assert_eq!(record["answers"], stub_answers()["answers"]);
}

/// The wrapper's --model flag is the escape hatch and rides through.
#[test]
fn nu_wrapper_forwards_the_model_flag() {
    if !nu_available() {
        return;
    }
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method("POST")
            .path("/")
            .body_includes("\"model\":\"typesafe/jev-1.13\"");
        then.status(200).json_body(stub_answers());
    });
    let scratch = Scratch::new();
    let mut command = Command::new("nu");
    command
        .arg(repo_root().join(".fabro/scripts/judgment.nu"))
        .arg("--request")
        .arg(Path::new(FIXTURES).join("request.json"))
        .arg("--endpoint")
        .arg(server.url("/"))
        .arg("--log-file")
        .arg(scratch.path("pinned.jsonl"))
        .arg("--model")
        .arg("typesafe/jev-1.13")
        .env("OPENROUTER_API_KEY", "twin-key")
        .env_remove("FABRO_BIN")
        .env("PATH", path_with(binary_dir()));
    let output = command.output().expect("the wrapper runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    mock.assert_calls(1);
    assert_eq!(
        log_line(&scratch.path("pinned.jsonl"))["model"],
        "typesafe/jev-1.13"
    );
}
