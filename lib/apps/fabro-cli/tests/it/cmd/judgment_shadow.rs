//! fabro-8e13 step 4: the judgment-shadow hook script against a scripted
//! twin of the System One endpoint. Spawns the real nu script (the same
//! artifact the engine hook executes) with FABRO_HOOK_CONTEXT pointing at
//! a fixture and the endpoint override aimed at a local httpmock server,
//! then asserts the fabro-judgment-v1 line. Skips when nu is not on PATH
//! (the toolchain image carries the vendored nu).
//!
//! Since denkhaus/work#1858 the hook forwards to `fabro judgment` — the
//! one judgment client and the one log schema, both in Rust — and keeps
//! its own HTTP path only as the fallback for a CLI that predates the
//! verb. Both paths are pinned here against the same twin, and the verb
//! path is pinned to the verb's own line (the single source).

#![expect(
    clippy::disallowed_methods,
    reason = "spawns the nu hook scripts synchronously; test infrastructure, not a Tokio path"
)]

use std::path::PathBuf;
use std::process::Command;

use httpmock::MockServer;

fn nu_available() -> bool {
    Command::new("nu")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Runs the hook the way the engine does, with `fabro` on PATH resolving
/// to `binary_dir` (the verb under test, or a stand-in).
fn run_hook(
    binary_dir: &std::path::Path,
    endpoint: &str,
    context: &std::path::Path,
) -> std::process::Output {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .map(std::path::Path::to_path_buf)
        .expect("repo root");
    let path = std::env::join_paths(std::iter::once(binary_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let mut command = Command::new("nu");
    command
        .arg(".fabro/scripts/judgment-shadow.nu")
        .current_dir(&repo_root)
        .env("PATH", path)
        .env("FABRO_HOOK_CONTEXT", context)
        .env("JUDGMENT_SHADOW_ENDPOINT", endpoint)
        .env("OPENROUTER_API_KEY", "twin-key")
        .env_remove("FABRO_HOOK_ASSETS")
        .env_remove("FABRO_STORAGE_DIR")
        .env_remove("FABRO_BIN");
    command.output().expect("the script runs")
}

fn twin_server() -> MockServer {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("POST").path("/v1/systemone");
        then.status(200).json_body(serde_json::json!({
            "answers": {
                "verdict_pre_screen": {"type": "choice", "choice": "approved"},
                "residue:src/extra.rs": {"type": "choice", "choice": "harmless_churn"}
            },
            "usage": {"cost": 0.0012}
        }));
    });
    server
}

fn write_context(temp: &std::path::Path, run_id: &str) -> std::path::PathBuf {
    let context_path = temp.join("hook.json");
    std::fs::write(
        &context_path,
        format!(
            r#"{{"event":"stage_complete","node_id":"reviewer","run_id":"{run_id}","context_updates":{{"anomaly_files":["src/extra.rs"]}}}}"#
        ),
    )
    .expect("context fixture");
    context_path
}

fn assert_twin_line(stream: &std::path::Path, run_id: &str) {
    let line = std::fs::read_to_string(stream).expect("the judgment line");
    let entry: serde_json::Value = serde_json::from_str(line.trim()).expect("valid JSON line");
    assert_eq!(entry["schema"], "fabro-judgment-v1");
    assert_eq!(entry["run_id"], run_id);
    assert_eq!(entry["node"], "reviewer");
    assert!(
        entry["degraded"].is_null(),
        "a twin answer is not degraded: {entry}"
    );
    assert_eq!(
        entry["answers"]["verdict_pre_screen"]["choice"], "approved",
        "the twin's verdict answer lands verbatim: {entry}"
    );
    assert_eq!(
        entry["answers"]["residue:src/extra.rs"]["choice"], "harmless_churn",
        "the twin's residue answer lands verbatim: {entry}"
    );
    assert_eq!(
        entry["cost_usd"], 0.0012,
        "OpenRouter's usage.cost lands as cost_usd: {entry}"
    );
}

/// The hook's line carries the key order of the run stream: the one
/// `fabro_llm::judgment::log_line` renders.
const RUN_LINE_KEYS: [&str; 11] = [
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
];

fn line_keys(stream: &std::path::Path) -> Vec<String> {
    let line = std::fs::read_to_string(stream).expect("the judgment line");
    let entry: serde_json::Value = serde_json::from_str(line.trim()).expect("valid JSON line");
    entry
        .as_object()
        .expect("an object")
        .keys()
        .cloned()
        .collect()
}

#[test]
fn judgment_shadow_forwards_to_the_verb_and_records_the_twin() {
    if !nu_available() {
        return;
    }
    let server = twin_server();
    let temp = std::env::temp_dir().join(format!("judgment-shadow-verb-{}", std::process::id()));
    std::fs::create_dir_all(&temp).expect("temp dir");
    let run_id = "twin-test";
    let context_path = write_context(&temp, run_id);

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .map(std::path::Path::to_path_buf)
        .expect("repo root");
    let stream = repo_root.join(format!(".fabro/judgments/{run_id}.jsonl"));
    let _ = std::fs::remove_file(&stream);

    let binary_dir = PathBuf::from(env!("CARGO_BIN_EXE_fabro"))
        .parent()
        .expect("the binary's directory")
        .to_path_buf();
    let output = run_hook(&binary_dir, &server.url("/v1/systemone"), &context_path);
    assert!(
        output.status.success(),
        "script failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("judgment-shadow: reviewer recorded"),
        "the status line still prints: {stdout}"
    );
    assert_twin_line(&stream, run_id);
    assert_eq!(
        line_keys(&stream),
        RUN_LINE_KEYS,
        "the verb's log line, key for key"
    );
    let stdout = stdout.to_string();
    assert!(!stdout.contains("twin-key"), "the credential never prints");

    let _ = std::fs::remove_file(&stream);
    let _ = std::fs::remove_file(&context_path);
    let _ = std::fs::remove_dir(&temp);
    let _ = std::fs::remove_dir(repo_root.join(".fabro/judgments"));
}

/// A CLI without the verb (the pinned one in a toolchain image that
/// predates it): the hook keeps today's behaviour through its own HTTP
/// path and writes the same line.
#[test]
fn judgment_shadow_falls_back_to_its_own_call_without_the_verb() {
    if !nu_available() {
        return;
    }
    let server = twin_server();
    let temp = std::env::temp_dir().join(format!("judgment-shadow-legacy-{}", std::process::id()));
    std::fs::create_dir_all(&temp).expect("temp dir");
    let run_id = "legacy-test";
    let context_path = write_context(&temp, run_id);

    // A stand-in `fabro` that knows no `judgment` verb.
    let stand_in = temp.join("bin");
    std::fs::create_dir_all(&stand_in).expect("stand-in dir");
    let fake = stand_in.join("fabro");
    std::fs::write(&fake, "#!/bin/sh\nexit 1\n").expect("stand-in fabro");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))
            .expect("stand-in is executable");
    }

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .map(std::path::Path::to_path_buf)
        .expect("repo root");
    let stream = repo_root.join(format!(".fabro/judgments/{run_id}.jsonl"));
    let _ = std::fs::remove_file(&stream);

    let output = run_hook(&stand_in, &server.url("/v1/systemone"), &context_path);
    assert!(
        output.status.success(),
        "script failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_twin_line(&stream, run_id);
    assert_eq!(
        line_keys(&stream),
        RUN_LINE_KEYS,
        "the fallback writes the stream's shape too"
    );

    let _ = std::fs::remove_file(&stream);
    let _ = std::fs::remove_dir_all(&temp);
    let _ = std::fs::remove_dir(repo_root.join(".fabro/judgments"));
}
