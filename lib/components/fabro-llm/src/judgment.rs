//! The judgment provider (ADR-0022 wave 3, fabro-b506): System One's
//! Decisions API as a first-class fabro-llm client.
//!
//! A judgment call is not a chat completion: it posts a `state` plus typed
//! questions (`choice` / `score` / `noul`) and receives typed answers with
//! probabilities and confidence, input-only billed. That wire contract has
//! its own endpoint (OpenRouter's System One surface today; the direct
//! TypeSafe API once its waitlist opens), so this module owns a small typed
//! client rather than bending the lithos completion pipeline. What it shares
//! with every other provider call is the retry policy: the loop drives
//! [`RetryPolicy::next_delay`] — the same whole-retry-decision the lithos
//! middleware uses — and reports each retry through the crate's
//! [`RetryListener`] path ([`crate::client`]).
//!
//! Secrets: the API key arrives as a parameter from server env per the
//! server-secrets strategy; this module never reads env itself, and the key
//! never enters a run sandbox or a prompt.
//!
//! The model catalog entry lives in `fork-catalog-overlay.toml`
//! (the openrouter `jev-latest` row, overridden in place); the
//! `kind = "judgment"` marker is
//! fabro-side metadata — lithos's catalog schema has no kind field — read by
//! [`is_judgment_model`].

use std::collections::BTreeMap;

use lithos_llm::catalog::CatalogModel;
use lithos_llm::middleware::{RetryPolicy, RetryStage};
use lithos_llm::types::{Error as LlmError, ErrorData, ErrorKind, RetryClassification};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::sleep;

use crate::client::{RetryListener, RetryNotice};

/// The System One endpoint Fabro points at today (operator repoint
/// 2026-09-24): OpenRouter maps bare System One model ids onto the
/// `typesafe/` namespace. Configurable through [`JudgmentEndpoint`] for the
/// direct TypeSafe API later.
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1/systemone";

/// The wire model id. The catalog entry is the fork overlay's override
/// of the `openrouter/jev-latest` row; the wire spelling OpenRouter
/// expects is the bare id.
///
/// This is the ONE default every Fabro surface asks with — the engine
/// callers and, since denkhaus/work#1858, the `fabro judgment` verb that
/// the session wrapper and the develop hook forward to (operator
/// decision 2026-11-30: consolidate on the engine's constants; the
/// verb's `--model` flag is the escape hatch for a pinned id).
pub const DEFAULT_MODEL: &str = "jev-latest";

/// The metadata namespace Fabro's own catalog markers live under.
const FABRO_METADATA_NAMESPACE: &str = "fabro";

/// The catalog marker value that names a judgment model.
const JUDGMENT_KIND: &str = "judgment";

/// Where the judgment call goes and which model answers.
#[derive(Clone, Debug)]
pub struct JudgmentEndpoint {
    /// The Decisions API endpoint (see [`DEFAULT_BASE_URL`]).
    pub base_url: String,
    /// The wire model id (see [`DEFAULT_MODEL`]).
    pub model:    String,
}

impl Default for JudgmentEndpoint {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            model:    DEFAULT_MODEL.to_string(),
        }
    }
}

/// One typed question, tagged by `type` on the wire.
///
/// `choice` carries its options as a criteria map (option id -> meaning);
/// `score` carries its rubric the same way; `noul` (no output labels)
/// answers without a fixed option set.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    Choice {
        instructions: String,
        criteria:     BTreeMap<String, String>,
    },
    Score {
        instructions: String,
        /// The rubric as a string array — the System One wire contract
        /// rejects a map here (probe 2026-09-30: zod `expected array` on
        /// `questions.*.criteria` for score questions).
        criteria:     Vec<String>,
    },
    Noul {
        instructions: String,
    },
}

/// One request body: the model, the evidence state, and the questions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JudgmentRequest {
    pub model:     String,
    pub state:     Value,
    pub questions: BTreeMap<String, Question>,
}

impl JudgmentRequest {
    /// Builds the request `client.judge` would send for `state` and
    /// `questions` under `model`.
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        state: Value,
        questions: BTreeMap<String, Question>,
    ) -> Self {
        Self {
            model: model.into(),
            state,
            questions,
        }
    }
}

/// The answer to one question: the selected option (or score), the
/// probability mass over the criteria, and the model's confidence.
///
/// Wire shape (probe-proven 2026-09-30 against OpenRouter's System One
/// surface): `{"type":"choice","choice":"approved","probabilities":{…},
/// "confidence":0.27}` — `score` answers carry the number in `score`
/// (probabilities keyed by rubric index, a `legend` maps them back),
/// `noul` answers carry a bare number in `noul`. The adapter below maps
/// all three onto [`AnswerValue`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "AnswerWire", into = "AnswerWire")]
pub struct Answer {
    pub answer:        AnswerValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence:    Option<f64>,
}

/// The selected value: an option id for `choice` questions, a number for
/// `score` and `noul` questions.
#[derive(Clone, Debug, PartialEq)]
pub enum AnswerValue {
    Choice(String),
    Score(f64),
    Noul(f64),
}

/// The wire form of one answer, System One's tagged shape.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct AnswerWire {
    #[serde(rename = "type")]
    kind:          String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    choice:        Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    score:         Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    noul:          Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probabilities: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confidence:    Option<f64>,
}

/// A wire answer whose `type` names no known question kind.
#[derive(Debug, thiserror::Error)]
#[error("unknown answer type `{kind}` (choice={choice:?} score={score:?}          noul={noul:?})")]
pub struct UnknownAnswerType {
    kind:   String,
    choice: Option<String>,
    score:  Option<f64>,
    noul:   Option<f64>,
}

impl TryFrom<AnswerWire> for Answer {
    type Error = UnknownAnswerType;

    fn try_from(wire: AnswerWire) -> Result<Self, Self::Error> {
        let answer = match wire.kind.as_str() {
            "choice" => wire.choice.clone().map(AnswerValue::Choice),
            "score" => wire.score.map(AnswerValue::Score),
            "noul" => wire.noul.map(AnswerValue::Noul),
            _ => None,
        };
        match answer {
            Some(answer) => Ok(Self {
                answer,
                probabilities: wire.probabilities,
                confidence: wire.confidence,
            }),
            None => Err(UnknownAnswerType {
                kind:   wire.kind,
                choice: wire.choice,
                score:  wire.score,
                noul:   wire.noul,
            }),
        }
    }
}

impl From<Answer> for AnswerWire {
    fn from(answer: Answer) -> Self {
        let (kind, choice, score, noul) = match answer.answer {
            AnswerValue::Choice(choice) => ("choice", Some(choice), None, None),
            AnswerValue::Score(score) => ("score", None, Some(score), None),
            AnswerValue::Noul(noul) => ("noul", None, None, Some(noul)),
        };
        Self {
            kind: kind.to_string(),
            choice,
            score,
            noul,
            probabilities: answer.probabilities,
            confidence: answer.confidence,
        }
    }
}

/// The usage block. OpenRouter's System One response reports
/// `usage.cost` (the direct TypeSafe surface called it `cost_usd`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JudgmentUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

/// The response body: answers keyed by question id, plus usage.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JudgmentResponse {
    pub answers: BTreeMap<String, Answer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage:   Option<JudgmentUsage>,
}

/// A judgment call failed. The inner error is a lithos
/// [`Error`](lithos_llm::types::Error) so retry classifications, status
/// codes, and messages match every other provider failure path.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct JudgmentError(#[from] LlmError);

impl JudgmentError {
    /// The provider-neutral failure, for callers that report or journal it.
    /// No `#[must_use]` here: `&LlmError` already carries it.
    pub fn as_llm_error(&self) -> &LlmError {
        &self.0
    }
}

/// The System One judgment client.
///
/// Holds an HTTP client, the endpoint/model pair, the retry policy (the
/// same [`RetryPolicy`] the lithos middleware runs, driven through
/// `next_delay` here because a judgment call owns its whole loop), and an
/// optional [`RetryListener`] that observes each retry.
pub struct JudgmentClient {
    http:     fabro_http::HttpClient,
    endpoint: JudgmentEndpoint,
    policy:   RetryPolicy,
    listener: Option<RetryListener>,
}

impl JudgmentClient {
    /// Builds a client for `endpoint` with `policy` and an optional retry
    /// listener.
    #[must_use]
    pub fn new(
        http: fabro_http::HttpClient,
        endpoint: JudgmentEndpoint,
        policy: RetryPolicy,
        listener: Option<RetryListener>,
    ) -> Self {
        Self {
            http,
            endpoint,
            policy,
            listener,
        }
    }

    /// Asks the judgment model: sends `state` plus `questions` to the
    /// configured endpoint and returns the typed answers.
    ///
    /// `api_key` comes from server env only (server-secrets strategy). The
    /// call retries on the policy's schedule — rate limits, server errors,
    /// and network faults — and reports each retry to the listener.
    ///
    /// # Errors
    /// [`JudgmentError`] when the endpoint rejects the request (after
    /// retries, for retryable failures) or the response body does not
    /// decode.
    pub async fn judge(
        &self,
        api_key: &str,
        state: Value,
        questions: BTreeMap<String, Question>,
    ) -> Result<JudgmentResponse, JudgmentError> {
        let request = JudgmentRequest::new(self.endpoint.model.clone(), state, questions);
        let body = serde_json::to_value(&request).map_err(|error| {
            LlmError::new(ErrorKind::InvalidRequest, error.to_string())
                .with_retry(RetryClassification::Never)
        })?;
        self.call(api_key, &body).await
    }

    /// Asks the judgment model with a request body as written by the
    /// caller: `{state, questions}` with the model added from the
    /// endpoint, and the answers handed back verbatim.
    ///
    /// The typed [`judge`](Self::judge) path is the engine's contract;
    /// this one serves the `fabro judgment` verb, which forwards a
    /// request file a session skill wrote — question kinds the typed
    /// [`Question`] enum does not model included — and must log the
    /// answers exactly as the endpoint returned them (the judgment log
    /// corpus is the evaluation corpus, ADR-0022).
    ///
    /// # Errors
    /// [`JudgmentError`] under the same conditions as
    /// [`judge`](Self::judge).
    pub async fn judge_raw(
        &self,
        api_key: &str,
        state: Value,
        questions: Value,
    ) -> Result<Value, JudgmentError> {
        let mut body = serde_json::Map::new();
        body.insert(
            "model".to_string(),
            Value::String(self.endpoint.model.clone()),
        );
        body.insert("state".to_string(), state);
        body.insert("questions".to_string(), questions);
        self.call(api_key, &Value::Object(body)).await
    }

    /// The retry loop around one exchange: `body` goes to the endpoint
    /// until it answers or the policy stops retrying, and the response
    /// body decodes as `T`.
    ///
    /// # Errors
    /// [`JudgmentError`] when the endpoint rejects the request (after
    /// retries, for retryable failures) or the response body does not
    /// decode as `T`.
    async fn call<T: DeserializeOwned>(
        &self,
        api_key: &str,
        body: &Value,
    ) -> Result<T, JudgmentError> {
        let mut attempt = 1_u32;
        loop {
            let error = match self.attempt(api_key, body).await {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            let Some(delay) = self.policy.next_delay(attempt, &error) else {
                return Err(error.into());
            };
            if let Some(listener) = &self.listener {
                listener.notify(RetryNotice {
                    error: ErrorData::from(&error),
                    attempt,
                    delay,
                    stage: RetryStage::Request,
                });
            }
            attempt += 1;
            sleep(delay).await;
        }
    }

    /// One HTTP attempt, mapping every failure onto a lithos error with a
    /// retry classification the policy can read.
    async fn attempt<T: DeserializeOwned>(
        &self,
        api_key: &str,
        body: &Value,
    ) -> Result<T, LlmError> {
        let response = self
            .http
            .post(&self.endpoint.base_url)
            .bearer_auth(api_key)
            .json(body)
            .send()
            .await
            .map_err(|error| {
                LlmError::new(ErrorKind::Network, error.to_string())
                    .with_retry(RetryClassification::Safe)
            })?;
        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let (kind, retry) = match code {
                401 | 403 => (ErrorKind::Authentication, RetryClassification::Never),
                404 => (ErrorKind::NotFound, RetryClassification::Never),
                429 => (ErrorKind::RateLimit, RetryClassification::Safe),
                500.. => (ErrorKind::Server, RetryClassification::Safe),
                _ => (ErrorKind::InvalidRequest, RetryClassification::Never),
            };
            let message = response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect::<String>();
            return Err(LlmError::new(kind, message)
                .with_status(code)
                .with_retry(retry));
        }
        let text = response.text().await.map_err(|error| {
            LlmError::new(ErrorKind::ResponseDecode, error.to_string())
                .with_retry(RetryClassification::Safe)
        })?;
        serde_json::from_str(&text).map_err(|error| {
            LlmError::new(ErrorKind::ResponseDecode, error.to_string())
                .with_retry(RetryClassification::Safe)
        })
    }
}

/// The log schema of the judgment streams (ADR-0022): the one
/// `fabro-judgment-v1` line every Fabro surface writes.
pub const LOG_SCHEMA: &str = "fabro-judgment-v1";

/// Which surface made a judgment call, as the log line records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgmentProvenance<'a> {
    /// A session instrument (the iterate and integrate skills): the
    /// skill, the phase inside it, and the judged object.
    Session {
        skill:   &'a str,
        phase:   &'a str,
        subject: &'a str,
    },
    /// A run's judgment hook: the run, the node that just completed, and
    /// the visit number of that node in the run.
    Run {
        run_id: &'a str,
        node:   &'a str,
        visit:  Option<u32>,
    },
}

/// One judgment call's outcome, as the log line records it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JudgmentLogRecord<'a> {
    /// The calling surface and its provenance fields.
    pub provenance:      JudgmentProvenance<'a>,
    /// The wire model id the call asked for.
    pub model:           &'a str,
    /// The SHA-256 of the questions as sent ([`questions_hash`]); empty
    /// when the request never parsed.
    pub questions_hash:  &'a str,
    /// The answers exactly as the endpoint returned them; `None` on a
    /// degraded call.
    pub answers:         Option<&'a Value>,
    /// The call's latency in milliseconds; `None` when the stream
    /// records no latency for a call that never left the process.
    pub latency_ms:      Option<f64>,
    /// The reported cost in USD; `None` when the endpoint reports none.
    pub cost_usd:        Option<f64>,
    /// The fail-open reason of a degraded call; `None` for a call that
    /// answered.
    pub degraded_reason: Option<&'a str>,
}

/// Renders one [`LOG_SCHEMA`] line for `record`.
///
/// Both streams carry the same judgment fields (`model`,
/// `questions_hash`, `answers`, `latency_ms`, `cost_usd`) and differ only
/// in provenance and in how they spell a degraded call — and that is the
/// shape the evaluation corpus under the session log and the run streams
/// already holds, so it does not move:
///
/// - a session line: `schema, ts, skill, phase, subject, model, questions_hash,
///   answers, latency_ms, cost_usd, degraded` (a bool) `, error` (null or the
///   reason);
/// - a run line: `schema, run_id, node, visit, ts, model, questions_hash,
///   answers, latency_ms, cost_usd, degraded` (null or the reason).
///
/// `ts` is the local wall-clock time in RFC 3339 with nanosecond
/// precision and the local offset.
#[must_use]
pub fn log_line(record: &JudgmentLogRecord<'_>) -> String {
    let mut line = serde_json::Map::new();
    line.insert("schema".to_string(), Value::String(LOG_SCHEMA.to_string()));
    let ts =
        Value::String(chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, false));
    match record.provenance {
        JudgmentProvenance::Session {
            skill,
            phase,
            subject,
        } => {
            line.insert("ts".to_string(), ts);
            line.insert("skill".to_string(), Value::String(skill.to_string()));
            line.insert("phase".to_string(), Value::String(phase.to_string()));
            line.insert("subject".to_string(), Value::String(subject.to_string()));
        }
        JudgmentProvenance::Run {
            run_id,
            node,
            visit,
        } => {
            line.insert("run_id".to_string(), Value::String(run_id.to_string()));
            line.insert("node".to_string(), Value::String(node.to_string()));
            line.insert("visit".to_string(), visit.map_or(Value::Null, Value::from));
            line.insert("ts".to_string(), ts);
        }
    }
    line.insert("model".to_string(), Value::String(record.model.to_string()));
    line.insert(
        "questions_hash".to_string(),
        Value::String(record.questions_hash.to_string()),
    );
    line.insert(
        "answers".to_string(),
        record.answers.cloned().unwrap_or(Value::Null),
    );
    line.insert(
        "latency_ms".to_string(),
        record.latency_ms.map_or(Value::Null, Value::from),
    );
    line.insert(
        "cost_usd".to_string(),
        record.cost_usd.map_or(Value::Null, Value::from),
    );
    match record.provenance {
        // The session stream spells a degraded call as a flag plus a
        // separate reason; the run stream as a nullable reason.
        JudgmentProvenance::Session { .. } => {
            line.insert(
                "degraded".to_string(),
                Value::Bool(record.degraded_reason.is_some()),
            );
            line.insert(
                "error".to_string(),
                record
                    .degraded_reason
                    .map_or(Value::Null, |reason| Value::String(reason.to_string())),
            );
        }
        JudgmentProvenance::Run { .. } => {
            line.insert(
                "degraded".to_string(),
                record
                    .degraded_reason
                    .map_or(Value::Null, |reason| Value::String(reason.to_string())),
            );
        }
    }
    Value::Object(line).to_string()
}

/// The SHA-256 hex digest of the questions object of a judgment request,
/// as the log lines' `questions_hash` field: taken over the compact JSON
/// rendering of the parsed object, in key order.
#[must_use]
pub fn questions_hash(questions: &Value) -> String {
    use sha2::Digest as _;

    let compact = questions.to_string();
    hex::encode(sha2::Sha256::digest(compact.as_bytes()))
}

/// Whether a catalog model is a judgment model — the fabro-side
/// `kind = "judgment"` marker under the `fabro` metadata namespace, which
/// lithos's kindless catalog schema cannot carry itself.
#[must_use]
pub fn is_judgment_model(model: &CatalogModel) -> bool {
    model
        .metadata()
        .get(FABRO_METADATA_NAMESPACE)
        .is_some_and(|namespace| {
            namespace.get("kind").and_then(Value::as_str) == Some(JUDGMENT_KIND)
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use fabro_test::test_http_client;
    use httpmock::{HttpMockResponse, MockServer};
    use lithos_llm::middleware::RetryPolicy;
    use lithos_llm::types::ErrorKind;
    use serde_json::json;
    use tokio::time::Duration;

    use super::{JudgmentRequest, is_judgment_model};
    use crate::client::{RetryListener, RetryNotice};
    use crate::judgment::{
        AnswerValue, JudgmentClient, JudgmentEndpoint, JudgmentResponse, Question,
    };

    /// The wire model id the hook and the provider agree on (operator
    /// repoint 2026-09-24): bare `jev-latest`, no alias drift.
    const WIRE_MODEL: &str = "jev-latest";

    fn verdict_question() -> (String, Question) {
        ("verdict_pre_screen".to_string(), Question::Choice {
            instructions: "Adjudicate the reviewed change.".to_string(),
            criteria:     BTreeMap::from([
                (
                    "approved".to_string(),
                    "The change satisfies its spec.".to_string(),
                ),
                (
                    "changes_requested".to_string(),
                    "The change has gaps.".to_string(),
                ),
            ]),
        })
    }

    #[test]
    fn request_round_trips_choice_score_noul() {
        let request = JudgmentRequest::new(
            WIRE_MODEL,
            json!({"run_id": "r1", "node": "reviewer"}),
            BTreeMap::from([
                verdict_question(),
                ("flakiness".to_string(), Question::Score {
                    instructions: "Score the failure's flakiness.".to_string(),
                    criteria:     vec!["deterministic: same tree, same result".to_string()],
                }),
                ("free_form".to_string(), Question::Noul {
                    instructions: "What changed?".to_string(),
                }),
            ]),
        );
        let wire = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(wire["model"], WIRE_MODEL);
        assert_eq!(wire["questions"]["verdict_pre_screen"]["type"], "choice");
        assert_eq!(wire["questions"]["flakiness"]["type"], "score");
        assert!(
            wire["questions"]["flakiness"]["criteria"].is_array(),
            "score criteria ride the wire as an array (probe 2026-09-30)"
        );
        assert_eq!(wire["questions"]["free_form"]["type"], "noul");
        let back: JudgmentRequest = serde_json::from_value(wire).expect("request round-trips");
        assert_eq!(back, request);
    }

    #[test]
    fn response_round_trips_probabilities_confidence_usage() {
        // The System One wire shape (probe 2026-09-30): tagged answers,
        // score carries a legend and index-keyed probabilities, noul a
        // bare number.
        let body = r#"{
            "answers": {
                "verdict_pre_screen": {
                    "type": "choice",
                    "choice": "approved",
                    "probabilities": {"approved": 0.91, "changes_requested": 0.09},
                    "confidence": 0.88
                },
                "flakiness": {
                    "type": "score",
                    "score": 0.4,
                    "legend": {"0": "deterministic: same tree, same result"},
                    "probabilities": {"0": 0.65, "1": 0.35},
                    "confidence": 0.7
                },
                "free_form": {
                    "type": "noul",
                    "noul": 0.25
                }
            },
            "usage": {"cost": 0.00003}
        }"#;
        let response: JudgmentResponse = serde_json::from_str(body).expect("response decodes");
        let verdict = &response.answers["verdict_pre_screen"];
        assert_eq!(verdict.answer, AnswerValue::Choice("approved".to_string()));
        assert_eq!(
            verdict
                .probabilities
                .as_ref()
                .and_then(|p| p.get("approved")),
            Some(&0.91)
        );
        assert_eq!(verdict.confidence, Some(0.88));
        assert_eq!(
            response.answers["flakiness"].answer,
            AnswerValue::Score(0.4)
        );
        assert_eq!(
            response.answers["free_form"].answer,
            AnswerValue::Noul(0.25)
        );
        assert_eq!(response.usage.as_ref().and_then(|u| u.cost), Some(0.00003));
        let wire = serde_json::to_value(&response).expect("response serializes");
        let back: JudgmentResponse = serde_json::from_value(wire).expect("response round-trips");
        assert_eq!(back, response);
    }

    /// Presence pin (fork feature, merge-upstream seam): the fork overlay
    /// registers the judgment model and its fabro-side kind marker, prices
    /// it input-only, and keeps the wire id bare.
    #[test]
    fn judgment_model_is_registered_input_only_and_marked() {
        let catalog = crate::build_catalog(&fabro_config::LlmLayer::default(), &|_| None)
            .expect("catalog builds");
        let model = catalog
            .model("openrouter", "jev-latest")
            .expect("the overlay override of the openrouter jev-latest row is in place");
        assert!(is_judgment_model(model), "kind=judgment marker present");
        assert_eq!(model.api_model(), WIRE_MODEL, "wire id stays bare");
        let pricing = model.pricing().expect("pricing present");
        assert_eq!(pricing.input_usd_micros_per_million, Some(42_000));
        assert_eq!(
            pricing.output_usd_micros_per_million,
            Some(0),
            "judgment billing is input-only: output priced zero through the              built-in row the override merges with"
        );
        let ordinary = catalog
            .model("openrouter", "glm-5.3")
            .expect("ordinary openrouter model exists");
        assert!(
            !is_judgment_model(ordinary),
            "ordinary models are not judgment models"
        );
    }

    /// Twin (scripted double, no live OpenRouter, no credentials): the
    /// happy path sends auth + typed body and decodes the answers.
    #[tokio::test]
    async fn judge_sends_state_and_questions_and_decodes_answers() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/systemone")
                    .header("Authorization", "Bearer test-key")
                    .body_includes("\"model\":\"jev-latest\"")
                    .body_includes("\"run_id\":\"r1\"")
                    .body_includes("\"verdict_pre_screen\":{\"type\":\"choice\"");
                then.status(200).json_body(json!({
                    "answers": {
                        "verdict_pre_screen": {
                            "type": "choice",
                            "choice": "approved",
                            "probabilities": {"approved": 0.9},
                            "confidence": 0.8
                        }
                    },
                    "usage": {"cost": 0.00003}
                }));
            })
            .await;
        let client = JudgmentClient::new(
            test_http_client(),
            JudgmentEndpoint {
                base_url: server.url("/systemone"),
                model:    WIRE_MODEL.to_string(),
            },
            fast_policy(),
            None,
        );
        let response = client
            .judge(
                "test-key",
                json!({"run_id": "r1"}),
                BTreeMap::from([verdict_question()]),
            )
            .await
            .expect("judgment succeeds");
        assert_eq!(
            response.answers["verdict_pre_screen"].answer,
            AnswerValue::Choice("approved".to_string())
        );
        mock.assert_async().await;
    }

    /// Twin: a 500 then 200 retries through the policy and reports each
    /// retry on the RetryListener path. One mock answers by call count —
    /// two path-matched mocks would both match every call, httpmock serves
    /// the first, and the 500 would never lift.
    #[tokio::test]
    async fn judge_retries_server_errors_and_notifies_listener() {
        let server = MockServer::start_async().await;
        let answered = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&answered);
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/");
                then.respond_with(move |_| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        HttpMockResponse::builder()
                            .status(500)
                            .body("upstream exploded")
                            .build()
                    } else {
                        HttpMockResponse::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(
                                r#"{"answers":{"flakiness":{"type":"score","score":0.9,"confidence":0.99}}}"#,
                            )
                            .build()
                    }
                });
            })
            .await;
        let notices = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&notices);
        let client = JudgmentClient::new(
            test_http_client(),
            JudgmentEndpoint {
                base_url: server.url("/"),
                model:    WIRE_MODEL.to_string(),
            },
            fast_policy(),
            Some(RetryListener::new(move |notice: RetryNotice| {
                sink.lock().expect("notice sink").push(notice);
            })),
        );
        let response = client
            .judge(
                "test-key",
                json!({}),
                BTreeMap::from([("flakiness".to_string(), Question::Score {
                    instructions: "Score flakiness.".to_string(),
                    criteria:     vec!["deterministic: same tree, same result".to_string()],
                })]),
            )
            .await
            .expect("judgment succeeds after retry");
        assert_eq!(
            response.answers["flakiness"].answer,
            AnswerValue::Score(0.9)
        );
        {
            let notices = notices.lock().expect("notices");
            assert_eq!(notices.len(), 1, "the 500 produced one retry notice");
            assert_eq!(notices[0].attempt, 1);
            assert_eq!(
                notices[0].error.kind,
                ErrorKind::Server,
                "the 500 maps to a server error"
            );
        }
        mock.assert_calls_async(2).await;
    }

    /// Twin: an auth failure never retries.
    #[tokio::test]
    async fn judge_does_not_retry_authentication_failures() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|_, then| {
                then.status(401).body("bad key");
            })
            .await;
        let client = JudgmentClient::new(
            test_http_client(),
            JudgmentEndpoint {
                base_url: server.url("/"),
                model:    WIRE_MODEL.to_string(),
            },
            fast_policy(),
            None,
        );
        let error = client
            .judge("wrong-key", json!({}), BTreeMap::from([verdict_question()]))
            .await
            .expect_err("auth fails");
        assert_eq!(error.as_llm_error().kind(), ErrorKind::Authentication);
        mock.assert_calls_async(1).await;
    }

    /// The session stream's line: key order, the provenance fields, a
    /// bool `degraded`, and the answers exactly as the endpoint returned
    /// them (the `legend` of a score answer included).
    #[test]
    fn log_line_renders_the_session_stream_shape() {
        let answers = json!({
            "risk": {"type": "score", "score": 0.4, "legend": {"0": "low"}},
            "verdict": {"type": "choice", "choice": "approved"}
        });
        let line = super::log_line(&super::JudgmentLogRecord {
            provenance:      super::JudgmentProvenance::Session {
                skill:   "integrate",
                phase:   "commit-triage",
                subject: "abc1234",
            },
            model:           super::DEFAULT_MODEL,
            questions_hash:  "hash",
            answers:         Some(&answers),
            latency_ms:      Some(7.5),
            cost_usd:        Some(0.000_03),
            degraded_reason: None,
        });
        let value: serde_json::Value = serde_json::from_str(&line).expect("the line is JSON");
        let keys = value
            .as_object()
            .expect("an object")
            .keys()
            .collect::<Vec<_>>();
        assert_eq!(keys, [
            "schema",
            "ts",
            "skill",
            "phase",
            "subject",
            "model",
            "questions_hash",
            "answers",
            "latency_ms",
            "cost_usd",
            "degraded",
            "error",
        ]);
        assert_eq!(value["schema"], super::LOG_SCHEMA);
        assert_eq!(value["skill"], "integrate");
        assert_eq!(value["phase"], "commit-triage");
        assert_eq!(value["subject"], "abc1234");
        assert_eq!(value["model"], super::DEFAULT_MODEL);
        assert_eq!(value["answers"], answers, "answers land verbatim");
        assert_eq!(value["latency_ms"], 7.5);
        assert_eq!(value["cost_usd"], 0.000_03);
        assert_eq!(value["degraded"], false);
        assert!(value["error"].is_null());
        let ts = value["ts"].as_str().expect("ts is a string");
        assert_eq!(&ts[10..11], "T", "RFC 3339 date-time: {ts}");
        assert_ne!(&ts[ts.len() - 1..], "Z", "the local offset, not Zulu: {ts}");
    }

    /// A degraded session call: null answers and cost, the flag, and the
    /// reason in `error`.
    #[test]
    fn log_line_renders_a_degraded_session_call() {
        let line = super::log_line(&super::JudgmentLogRecord {
            provenance:      super::JudgmentProvenance::Session {
                skill:   "",
                phase:   "",
                subject: "",
            },
            model:           super::DEFAULT_MODEL,
            questions_hash:  "",
            answers:         None,
            latency_ms:      Some(0.0),
            cost_usd:        None,
            degraded_reason: Some("no key"),
        });
        let value: serde_json::Value = serde_json::from_str(&line).expect("the line is JSON");
        assert_eq!(value["skill"], "");
        assert!(value["answers"].is_null());
        assert_eq!(value["latency_ms"], 0.0);
        assert!(value["cost_usd"].is_null());
        assert_eq!(value["degraded"], true);
        assert_eq!(value["error"], "no key");
    }

    /// The run stream's line: the hook's key order, `visit` as a number
    /// or null, and a nullable reason in `degraded`.
    #[test]
    fn log_line_renders_the_run_stream_shape() {
        let answers = json!({"verdict_pre_screen": {"type": "choice", "choice": "approved"}});
        let line = super::log_line(&super::JudgmentLogRecord {
            provenance:      super::JudgmentProvenance::Run {
                run_id: "twin-test",
                node:   "reviewer",
                visit:  Some(3),
            },
            model:           super::DEFAULT_MODEL,
            questions_hash:  "hash",
            answers:         Some(&answers),
            latency_ms:      Some(12.0),
            cost_usd:        None,
            degraded_reason: None,
        });
        let value: serde_json::Value = serde_json::from_str(&line).expect("the line is JSON");
        let keys = value
            .as_object()
            .expect("an object")
            .keys()
            .collect::<Vec<_>>();
        assert_eq!(keys, [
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
        ]);
        assert_eq!(value["run_id"], "twin-test");
        assert_eq!(value["node"], "reviewer");
        assert_eq!(value["visit"], 3);
        assert!(value["degraded"].is_null(), "an answered call: {value}");

        let degraded = super::log_line(&super::JudgmentLogRecord {
            provenance:      super::JudgmentProvenance::Run {
                run_id: "twin-test",
                node:   "reviewer",
                visit:  None,
            },
            model:           super::DEFAULT_MODEL,
            questions_hash:  "",
            answers:         None,
            latency_ms:      None,
            cost_usd:        None,
            degraded_reason: Some("no_key"),
        });
        let value: serde_json::Value = serde_json::from_str(&degraded).expect("the line is JSON");
        assert!(value["visit"].is_null());
        assert!(value["answers"].is_null());
        assert!(value["latency_ms"].is_null());
        assert_eq!(value["degraded"], "no_key");
    }

    /// The hash is the SHA-256 of the questions' compact JSON in key
    /// order — the digest the nu scripts recorded for the same object.
    #[test]
    fn questions_hash_digests_the_compact_questions_in_key_order() {
        let questions = json!({"b": {"type": "noul", "instructions": "x"}, "a": 1});
        assert_eq!(
            super::questions_hash(&questions),
            "af8bf417dafb9bc3e70f887fe620e96b62b5dfed48cce2a2d913d090f0c5f8b4"
        );
        let reordered = json!({"a": 1, "b": {"type": "noul", "instructions": "x"}});
        assert_ne!(
            super::questions_hash(&reordered),
            super::questions_hash(&questions),
            "key order is part of the digest, as the nu scripts recorded it"
        );
        assert_eq!(super::questions_hash(&questions).len(), 64);
    }

    /// The raw path forwards a request as written — a question kind the
    /// typed enum does not model — and hands the answers back verbatim.
    #[tokio::test]
    async fn judge_raw_forwards_the_request_as_written_and_returns_raw_answers() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/")
                    .header("Authorization", "Bearer test-key")
                    .body_includes("\"model\":\"jev-latest\"")
                    .body_includes("\"box\":{\"type\":\"box\"")
                    .body_includes("\"state\":{\"s\":1}");
                then.status(200).json_body(json!({
                    "answers": {
                        "box": {"type": "box", "box": [1, 2], "extra": "kept"}
                    },
                    "usage": {"cost": 0.00003}
                }));
            })
            .await;
        let client = JudgmentClient::new(
            test_http_client(),
            JudgmentEndpoint {
                base_url: server.url("/"),
                model:    WIRE_MODEL.to_string(),
            },
            fast_policy(),
            None,
        );
        let response = client
            .judge_raw("test-key", json!({"s": 1}), json!({"box": {"type": "box"}}))
            .await
            .expect("the raw judgment succeeds");
        assert_eq!(
            response,
            json!({
                "answers": {"box": {"type": "box", "box": [1, 2], "extra": "kept"}},
                "usage": {"cost": 0.00003}
            }),
            "the body comes back verbatim"
        );
        mock.assert_async().await;
    }

    /// A fast policy so twin retry tests do not sleep the real backoff.
    fn fast_policy() -> RetryPolicy {
        RetryPolicy::exponential()
            .max_attempts(3)
            .initial_delay(Duration::from_millis(1))
            .max_delay(Duration::from_millis(2))
    }
}
