//! The `fabro judgment` verb (denkhaus/work#1858): one judgment client
//! for every Fabro surface over `fabro_llm::judgment` (ADR-0022).
//!
//! The request arrives as written — a `{state, questions}` JSON file or
//! stdin — and goes to the engine's endpoint and model (the `--model` and
//! `--endpoint` flags are the escape hatch). Every call prints exactly
//! one JSON record on stdout and appends exactly one `fabro-judgment-v1`
//! line to the judgment log, rendered by `fabro_llm::judgment::log_line`
//! — the one place the log schema lives.
//!
//! FAIL-OPEN BY CONTRACT: a judgment is advisory (ADR-0022), so every
//! error path — missing key, unreadable request, timeout, 4xx/5xx, a
//! body that does not decode, an unwritable log — still prints one record
//! with `degraded: true` and exits 0. A caller can never break because
//! of this verb.
//!
//! Secrets: the credential (`OPENROUTER_API_KEY`) comes from the process
//! environment only, the way every engine caller of the client receives
//! it (capability gate, ADR-0019: no new credential, no new scope). It is
//! never logged and never echoed.

#![expect(
    clippy::print_stdout,
    reason = "the outcome record is the verb's stdout contract"
)]

use std::time::{Duration, Instant};

use anyhow::Result;
use fabro_llm::judgment::{
    JudgmentClient, JudgmentEndpoint, JudgmentError, JudgmentLogRecord, JudgmentProvenance,
    log_line, questions_hash,
};
use fabro_static::EnvVars;
use lithos_llm::middleware::RetryPolicy;
use lithos_llm::types::ErrorKind;
use serde_json::{Value, json};
use tokio::fs::{OpenOptions, create_dir_all};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, stdin};

use crate::args::JudgmentArgs;

/// Error text is clipped to this many characters in the record and the
/// log line, as the nu scripts clipped theirs.
const ERROR_CLIP: usize = 300;

/// The reason the session stream records for a missing credential.
const SESSION_NO_KEY: &str = "OPENROUTER_API_KEY not set (fail-open: no judgment)";

/// The reason the run stream records for a missing credential (the
/// judgment hook's spelling; the sync battery pins it).
const RUN_NO_KEY: &str = "no_key";

pub(crate) async fn execute(args: &JudgmentArgs) -> Result<()> {
    let started = Instant::now();
    let provenance = run_provenance(args).unwrap_or(JudgmentProvenance::Session {
        skill:   args.skill.as_str(),
        phase:   args.phase.as_str(),
        subject: args.subject.as_str(),
    });
    let mut questions_digest = String::new();
    let outcome = judge(args, &mut questions_digest, &started).await;

    let model = outcome_record_model(args, &outcome);
    let answers = outcome.answers.as_ref();
    let latency_ms = latency_for_log(&provenance, &outcome, started.elapsed());
    let log_record = JudgmentLogRecord {
        provenance,
        model: args.model.as_str(),
        questions_hash: questions_digest.as_str(),
        answers,
        latency_ms,
        cost_usd: outcome.cost_usd,
        degraded_reason: outcome.error.as_deref(),
    };
    let line = log_line(&log_record);
    let mut outcome = outcome;
    if let Some(log_file) = args.log_file.as_deref().filter(|path| *path != "-") {
        if let Err(error) = append_log_line(std::path::Path::new(log_file), &line).await {
            // Loud fail-open: the judgment stands, the record says the
            // log did not take it.
            outcome.degrade(format!("log append failed: {error}"));
        }
    } else if args.log_file.is_none() {
        if let Some(canonical) = canonical_session_log() {
            if let Err(error) = append_log_line(&canonical, &line).await {
                outcome.degrade(format!("log append failed: {error}"));
            }
        }
    }

    let mut record = json!({
        "answers":    outcome.answers,
        "model":      model,
        "latency_ms": elapsed_ms(started),
        "cost_usd":   outcome.cost_usd,
        "status":     if outcome.error.is_none() { json!("ok") } else { Value::Null },
        "degraded":   outcome.error.is_some(),
    });
    if let Some(error) = outcome.error {
        record["error"] = json!(error);
    }
    println!("{record}");
    Ok(())
}

/// The provenance the log line records: the run shape when the hook
/// passes `--run-id`, the session shape otherwise.
fn run_provenance(args: &JudgmentArgs) -> Option<JudgmentProvenance<'_>> {
    let run_id = args.run_id.as_deref()?;
    Some(JudgmentProvenance::Run {
        run_id,
        node: args.node.as_deref().unwrap_or_default(),
        visit: args.visit,
    })
}

/// The call: every failure becomes a degraded [`Outcome`], never an
/// error out of the verb.
async fn judge(args: &JudgmentArgs, questions_digest: &mut String, started: &Instant) -> Outcome {
    let no_key = if args.run_id.is_some() {
        RUN_NO_KEY
    } else {
        SESSION_NO_KEY
    };
    // The process environment is the one door a local verb has to the
    // credential; every engine caller receives it from the server env the
    // same way (capability gate, ADR-0019).
    #[expect(
        clippy::disallowed_methods,
        reason = "process-local CLI verb reading its credential from the process env"
    )]
    let Some(key) = std::env::var(EnvVars::OPENROUTER_API_KEY)
        .ok()
        .filter(|key| !key.is_empty())
    else {
        return Outcome::degraded(no_key);
    };

    let text = match read_request(args).await {
        Ok(text) => text,
        Err(error) => return Outcome::degraded(error),
    };
    let request: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => return Outcome::degraded(format!("request not valid JSON: {error}")),
    };
    let Some(object) = request.as_object() else {
        return Outcome::degraded("request not a JSON object");
    };
    let state = object.get("state").filter(|value| !is_empty(value));
    let questions = object
        .get("questions")
        .filter(|value| value.as_object().is_some_and(|map| !map.is_empty()));
    let (Some(state), Some(questions)) = (state, questions) else {
        return Outcome::degraded("request must carry non-empty state and questions");
    };
    *questions_digest = questions_hash(questions);

    let http = match fabro_http::HttpClientBuilder::new()
        .timeout(Duration::from_secs(args.max_time))
        .build()
    {
        Ok(http) => http,
        Err(error) => return Outcome::degraded(format!("call failed: {error}")),
    };
    let client = JudgmentClient::new(
        http,
        JudgmentEndpoint {
            base_url: args.endpoint.clone(),
            model:    args.model.clone(),
        },
        // One attempt: a judgment is advisory and cheap to skip, and
        // the hook's engine timeout is the outer bound.
        RetryPolicy::exponential().max_attempts(1),
        None,
    );
    match client
        .judge_raw(&key, state.clone(), questions.clone())
        .await
    {
        Ok(response) => Outcome::answered(response, elapsed_ms(*started)),
        Err(error) => Outcome::degraded(call_error(&error)),
    }
}

/// The request text: the file `--request` names, else all of stdin.
///
/// # Errors
/// The rendered reason the request could not be read — a projection for
/// the degraded record, not a transport.
async fn read_request(args: &JudgmentArgs) -> Result<String, String> {
    if let Some(path) = &args.request {
        #[expect(
            clippy::disallowed_methods,
            reason = "one small request file read before the async call; a local CLI path"
        )]
        return std::fs::read_to_string(path)
            .map_err(|error| format!("request unreadable: {error}"));
    }
    let mut text = String::new();
    stdin()
        .read_to_string(&mut text)
        .await
        .map_err(|error| format!("stdin unreadable: {error}"))?;
    Ok(text)
}

/// Nushell's `is-empty` over a JSON value: null, an empty string, or an
/// empty collection — the check the nu scripts made.
fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// The fail-open reason for a failed call, in the nu scripts' spelling:
/// an HTTP status is the endpoint's answer, anything else is transport
/// or a body that would not decode.
fn call_error(error: &JudgmentError) -> String {
    let inner = error.as_llm_error();
    let reason = match (inner.status().is_some(), inner.kind()) {
        (true, _) | (_, ErrorKind::Authentication | ErrorKind::NotFound) => {
            format!("endpoint error: {}", endpoint_detail(inner.message()))
        }
        (_, ErrorKind::ResponseDecode) => format!("response not JSON: {}", inner.message()),
        _ => format!("call failed: {}", inner.message()),
    };
    reason.chars().take(ERROR_CLIP).collect()
}

/// What the endpoint said: its `error.message` when the body names one,
/// else the body — the nu scripts' reading of an error answer.
fn endpoint_detail(message: &str) -> String {
    serde_json::from_str::<Value>(message)
        .ok()
        .and_then(|body| {
            body.pointer("/error/message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| message.trim().to_owned())
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_micros() as f64 / 1000.0
}

/// The run stream records no latency for a degraded call (the hook's
/// shape); the session stream always records one, `0.0` for a call that
/// never left the process.
fn latency_for_log(
    provenance: &JudgmentProvenance<'_>,
    outcome: &Outcome,
    elapsed: Duration,
) -> Option<f64> {
    match provenance {
        JudgmentProvenance::Run { .. } if outcome.error.is_some() => None,
        JudgmentProvenance::Run { .. } => Some(elapsed.as_micros() as f64 / 1000.0),
        JudgmentProvenance::Session { .. } => Some(outcome.latency_ms),
    }
}

/// The record's `model`: the one the endpoint reports answering, else
/// the one asked for.
fn outcome_record_model(args: &JudgmentArgs, outcome: &Outcome) -> String {
    outcome
        .reported_model
        .clone()
        .unwrap_or_else(|| args.model.clone())
}

/// The canonical session log (ADR-0022 D11): one file per day under the
/// user's state directory. `None` when no home resolves: no logging,
/// never a broken call.
fn canonical_session_log() -> Option<std::path::PathBuf> {
    let home = dirs::home_dir()?;
    let today = chrono::Local::now().format("%Y-%m-%d");
    Some(
        home.join(".local")
            .join("state")
            .join("fabro-judgments")
            .join(format!("{today}.jsonl")),
    )
}

async fn append_log_line(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_dir_all(parent).await?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all(line.as_bytes()).await?;
    file.write_all(b"\n").await
}

/// One call's outcome: the answers when the endpoint answered, else the
/// fail-open reason.
struct Outcome {
    answers:        Option<Value>,
    reported_model: Option<String>,
    cost_usd:       Option<f64>,
    latency_ms:     f64,
    error:          Option<String>,
}

impl Outcome {
    fn degraded(reason: impl Into<String>) -> Self {
        let mut reason: String = reason.into();
        if reason.chars().count() > ERROR_CLIP {
            reason = reason.chars().take(ERROR_CLIP).collect();
        }
        Self {
            answers:        None,
            reported_model: None,
            cost_usd:       None,
            latency_ms:     0.0,
            error:          Some(reason),
        }
    }

    fn answered(mut response: Value, latency_ms: f64) -> Self {
        let empty_answers = response
            .get("answers")
            .is_none_or(|answers| matches!(answers, Value::Null) || is_empty(answers));
        if empty_answers {
            // A 200 without answers is the endpoint's error answer: its
            // message if it names one, else the body.
            let detail = response
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map_or_else(|| response.to_string(), ToOwned::to_owned);
            let mut outcome = Self::degraded(format!("endpoint error: {detail}"));
            outcome.latency_ms = latency_ms;
            return outcome;
        }
        let reported_model = response
            .get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let cost_usd = response.pointer("/usage/cost").and_then(Value::as_f64);
        let answers = response
            .as_object_mut()
            .and_then(|body| body.remove("answers"));
        Self {
            answers,
            reported_model,
            cost_usd,
            latency_ms,
            error: None,
        }
    }

    fn degrade(&mut self, reason: String) {
        self.error = Some(reason);
    }
}

#[cfg(test)]
mod tests {
    use lithos_llm::types::{Error as LlmError, ErrorKind};

    use super::{call_error, endpoint_detail, is_empty};

    #[test]
    fn is_empty_follows_the_nu_rule() {
        for empty in [
            serde_json::json!(null),
            serde_json::json!(""),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            assert!(is_empty(&empty), "{empty} is empty");
        }
        for not_empty in [
            serde_json::json!("x"),
            serde_json::json!(0),
            serde_json::json!(false),
            serde_json::json!([1]),
        ] {
            assert!(!is_empty(&not_empty), "{not_empty} is not empty");
        }
    }

    #[test]
    fn endpoint_detail_prefers_the_named_message() {
        assert_eq!(
            endpoint_detail(r#"{"error":{"message":"boom from upstream"}}"#),
            "boom from upstream"
        );
        assert_eq!(
            endpoint_detail(
                "  upstream exploded 
"
            ),
            "upstream exploded"
        );
    }

    #[test]
    fn call_error_names_the_endpoint_the_transport_and_the_body() {
        let endpoint = LlmError::new(ErrorKind::Server, "plain").with_status(500);
        assert_eq!(call_error(&endpoint.into()), "endpoint error: plain");
        let transport = LlmError::new(ErrorKind::Network, "socket closed");
        assert_eq!(call_error(&transport.into()), "call failed: socket closed");
        let body = LlmError::new(ErrorKind::ResponseDecode, "expected value");
        assert_eq!(
            call_error(&body.into()),
            "response not JSON: expected value"
        );
    }

    #[test]
    fn a_reason_is_clipped() {
        let error = LlmError::new(ErrorKind::Server, "x".repeat(1_000)).with_status(502);
        let reason = call_error(&error.into());
        assert_eq!(reason.chars().count(), super::ERROR_CLIP);
        assert!(reason.starts_with("endpoint error: xxx"));
    }
}
