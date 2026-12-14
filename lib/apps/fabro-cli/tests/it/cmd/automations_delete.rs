use fabro_test::test_context;
use httpmock::MockServer;

const REVISION_1: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn automation_json(id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "revision": REVISION_1,
        "name": name,
        "description": "Keeps the loop moving",
        "environment_id": "toolchain",
        "last_error": null,
        "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
        "workflow": "conductor",
        "on_overlap": "skip",
        "triggers": [
            { "id": "manual", "type": "api", "enabled": true },
            {
                "id": "every-30",
                "type": "schedule",
                "enabled": true,
                "expression": "*/30 * * * *"
            }
        ]
    })
}

fn error_json(status: &str, title: &str, detail: &str, code: &str) -> String {
    serde_json::json!({
        "errors": [{
            "status": status,
            "title": title,
            "detail": detail,
            "code": code
        }]
    })
    .to_string()
}

#[test]
fn delete_sends_if_match_and_prints_what_was_removed() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(automation_json("conductor-fabro", "Conductor").to_string());
    });
    let delete = server.mock(|when, then| {
        when.method("DELETE")
            .path("/api/v1/automations/conductor-fabro")
            .header("if-match", REVISION_1);
        then.status(204);
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "delete", "conductor-fabro"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Deleted automation conductor-fabro (name Conductor, revision 1111111111"),
        "delete should print what was removed: {stderr}"
    );
    delete.assert();
}

#[test]
fn delete_resolves_a_name_through_the_listing() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [automation_json("conductor-fabro", "Loop Conductor")],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    let delete = server.mock(|when, then| {
        when.method("DELETE")
            .path("/api/v1/automations/conductor-fabro")
            .header("if-match", REVISION_1);
        then.status(204);
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "delete", "Loop Conductor"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Deleted automation conductor-fabro"),
        "delete should print what was removed: {stderr}"
    );
    delete.assert();
}

#[test]
fn delete_renders_the_server_revision_conflict_refusal() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(automation_json("conductor-fabro", "Conductor").to_string());
    });
    server.mock(|when, then| {
        when.method("DELETE")
            .path("/api/v1/automations/conductor-fabro")
            .header("if-match", REVISION_1);
        then.status(409)
            .header("Content-Type", "application/json")
            .body(error_json(
                "409",
                "Conflict",
                "automation revision mismatch: server is at a newer revision",
                "automation_revision_mismatch",
            ));
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "delete", "conductor-fabro"])
        .output()
        .expect("command should run");

    assert!(
        !output.status.success(),
        "a 409 refusal must fail the command"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("automation revision mismatch: server is at a newer revision"),
        "the server's refusal text should render verbosely: {stderr}"
    );
}

#[test]
fn delete_falls_back_from_an_unknown_id_to_the_name_door() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro");
        then.status(404)
            .header("Content-Type", "application/json")
            .body(error_json(
                "404",
                "Not Found",
                "automation not found: conductor-fabro",
                "not_found",
            ));
    });
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [automation_json("other-row", "conductor-fabro")],
                    "meta": { "total": 1 }
                })
                .to_string(),
            );
    });
    let delete = server.mock(|when, then| {
        when.method("DELETE")
            .path("/api/v1/automations/other-row")
            .header("if-match", REVISION_1);
        then.status(204);
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "delete", "conductor-fabro"])
        .output()
        .expect("command should run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Deleted automation other-row"),
        "the name match should drive the delete: {stderr}"
    );
    delete.assert();
}

#[test]
fn delete_reports_an_unknown_id_or_name_with_the_server_404_text() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET")
            .path("/api/v1/automations/conductor-fabro");
        then.status(404)
            .header("Content-Type", "application/json")
            .body(error_json(
                "404",
                "Not Found",
                "automation not found: conductor-fabro",
                "not_found",
            ));
    });
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(serde_json::json!({ "data": [], "meta": { "total": 0 } }).to_string());
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "delete", "conductor-fabro"])
        .output()
        .expect("command should run");

    assert!(
        !output.status.success(),
        "an unknown id-or-name token must fail the command"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no automation with id or name 'conductor-fabro'"),
        "the miss should name the token: {stderr}"
    );
    assert!(
        stderr.contains("automation not found: conductor-fabro"),
        "the server's 404 refusal text should render verbosely: {stderr}"
    );
}

#[test]
fn delete_refuses_an_ambiguous_name_instead_of_guessing() {
    let context = test_context!();
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method("GET").path("/api/v1/automations");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(
                serde_json::json!({
                    "data": [
                        automation_json("row-a", "Twin"),
                        automation_json("row-b", "Twin"),
                    ],
                    "meta": { "total": 2 }
                })
                .to_string(),
            );
    });
    context.set_http_target(&server.base_url());

    let output = context
        .command()
        .args(["automations", "delete", "Twin"])
        .output()
        .expect("command should run");

    assert!(
        !output.status.success(),
        "an ambiguous name must fail the command"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("automation name 'Twin' is ambiguous: matches row-a, row-b"),
        "the refusal should name both candidates: {stderr}"
    );
}
