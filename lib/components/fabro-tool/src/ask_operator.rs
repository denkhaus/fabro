//! `fabro_ask_operator`: ask one fine-detail question to the OPERATOR of
//! this run (denkhaus/work#1974) — the agent-to-operator question door.
//!
//! `fabro_ask` asks the analyst of ANOTHER run (agent-to-agent,
//! ADR-0011); this tool is the missing operator direction. A stage agent
//! calls it at a fine-detail fork — two plausible renderings diverge in
//! feel and the item body or copy does not decide — and the formulated
//! question surfaces on the run's question surface (the exact interview
//! shape the board's dock renders for human gates). The operator answers
//! through the board, and the answer returns as the tool result into the
//! running agent's context: the agent continues mid-thought, no lap
//! restart, no context loss, no park.
//!
//! # Policy frame (the item's grill decisions)
//!
//! - **Question-worthiness bar** (work#1913 tension): ask when two plausible
//!   choices diverge in feel; proceed when the item body or copy decides. The
//!   door serves runs whose claimed work item is flagged interactive — the
//!   gating is item-side (label or marker), a declaration, never an engine-side
//!   workflow name (ADR-0052).
//! - **Budget**: at most [`OPERATOR_ASK_BUDGET_PER_RUN`] questions per run —
//!   the operator-bottleneck guard under parallel laps. The door counts and
//!   refuses beyond it.
//! - **Timeout fallback** (the critical one): a silent board must not starve
//!   the run. After [`DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS`] (or the caller's
//!   bounded override) the tool RETURNS — never fails — with status `timeout`
//!   and guidance to proceed with best judgment and record the assumption
//!   ("assumed X because Y — overridable") in the run journal and the PR
//!   description. The park fallback is explicitly rejected: it reintroduces the
//!   freeze problem (work#1958's slot-leak class).
//!
//! # ADR-0019 shape
//!
//! The contact is engine-mediated: the question travels through the
//! run's question surface, the operator answers through the board door,
//! and no forge write happens. The backend seam ([`FabroToolBackend::
//! ask_operator`]) carries the wait; the tool applies the timeout as
//! its own final guard so a door that hangs cannot hang the agent.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use tokio::time::timeout;

use super::ask::MAX_QUESTION_CHARS;
use super::common::{FabroToolBackend, ToolError, ToolResult};

/// The most questions one run may ask its operator (the budget).
pub const OPERATOR_ASK_BUDGET_PER_RUN: usize = 2;

/// The wait before the tool proceeds on its own judgment, in seconds
/// (10 minutes — the item's operator-bottleneck guard).
pub const DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS: u64 = 600;

/// The most seconds a caller may bound the wait with.
pub const MAX_OPERATOR_ASK_TIMEOUT_SECONDS: u64 = 3600;

/// The most options one question may carry.
pub const MAX_OPERATOR_OPTIONS: usize = 6;

/// The most characters the fork's `context` may carry.
pub const MAX_OPERATOR_CONTEXT_CHARS: usize = 2000;

/// The most characters one option key / label / description may carry.
pub const MAX_OPERATOR_OPTION_KEY_CHARS: usize = 64;
pub const MAX_OPERATOR_OPTION_LABEL_CHARS: usize = 128;
pub const MAX_OPERATOR_OPTION_DESCRIPTION_CHARS: usize = 256;

/// One choice of an operator question.
#[derive(Debug, Clone, serde::Deserialize, JsonSchema)]
pub struct FabroAskOperatorOption {
    /// The option's stable key — the answer names it.
    pub key:         String,
    /// The option's human-readable label.
    pub label:       String,
    /// Optional one-line detail behind the option.
    #[serde(default)]
    pub description: Option<String>,
}

/// `fabro_ask_operator` parameters.
#[derive(Debug, serde::Deserialize, JsonSchema)]
pub struct FabroAskOperatorParams {
    /// The question for the operator (required).
    pub question:        String,
    /// 2 to [`MAX_OPERATOR_OPTIONS`] choices; without them the question
    /// is freeform.
    #[serde(default)]
    pub options:         Vec<FabroAskOperatorOption>,
    /// The fork's background the operator needs to decide.
    #[serde(default)]
    pub context:         Option<String>,
    /// The wait bound in seconds (default
    /// [`DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS`]); on timeout the tool
    /// returns, never fails.
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// One validated choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedOperatorOption {
    pub key:         String,
    pub label:       String,
    pub description: Option<String>,
}

/// A validated `fabro_ask_operator` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedAskOperator {
    pub question:        String,
    pub options:         Vec<ValidatedOperatorOption>,
    pub context:         Option<String>,
    pub timeout_seconds: u64,
}

impl TryFrom<FabroAskOperatorParams> for ValidatedAskOperator {
    type Error = ToolError;

    fn try_from(params: FabroAskOperatorParams) -> Result<Self, Self::Error> {
        let question = params.question.trim();
        if question.is_empty() {
            return Err(ToolError::message("question is required"));
        }
        if question.chars().count() > MAX_QUESTION_CHARS {
            return Err(ToolError::message(format!(
                "question must be at most {MAX_QUESTION_CHARS} characters"
            )));
        }
        let options = validate_options(params.options)?;
        let context = match params.context {
            Some(context) => {
                let trimmed = context.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::message(
                        "context must carry text when given; drop it instead of passing a blank",
                    ));
                }
                if trimmed.chars().count() > MAX_OPERATOR_CONTEXT_CHARS {
                    return Err(ToolError::message(format!(
                        "context must be at most {MAX_OPERATOR_CONTEXT_CHARS} characters"
                    )));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let timeout_seconds = match params.timeout_seconds {
            None => DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS,
            Some(seconds) => {
                if seconds == 0 || seconds > MAX_OPERATOR_ASK_TIMEOUT_SECONDS {
                    return Err(ToolError::message(format!(
                        "timeout_seconds must be 1 to {MAX_OPERATOR_ASK_TIMEOUT_SECONDS}"
                    )));
                }
                seconds
            }
        };
        Ok(Self {
            question: question.to_string(),
            options,
            context,
            timeout_seconds,
        })
    }
}

fn validate_options(
    options: Vec<FabroAskOperatorOption>,
) -> ToolResult<Vec<ValidatedOperatorOption>> {
    // No options: freeform. Options present: a real choice, so two is the
    // floor — a single option is not a question.
    if !options.is_empty() && options.len() < 2 {
        return Err(ToolError::message(
            "options must carry at least 2 items when given; drop them for a freeform question",
        ));
    }
    if options.len() > MAX_OPERATOR_OPTIONS {
        return Err(ToolError::message(format!(
            "options must contain no more than {MAX_OPERATOR_OPTIONS} item(s)"
        )));
    }
    let mut keys = Vec::with_capacity(options.len());
    let mut validated = Vec::with_capacity(options.len());
    for option in options {
        let key = option.key.trim();
        if key.is_empty() {
            return Err(ToolError::message("option key is required"));
        }
        if key.chars().count() > MAX_OPERATOR_OPTION_KEY_CHARS {
            return Err(ToolError::message(format!(
                "option key must be at most {MAX_OPERATOR_OPTION_KEY_CHARS} characters"
            )));
        }
        let label = option.label.trim();
        if label.is_empty() {
            return Err(ToolError::message("option label is required"));
        }
        if label.chars().count() > MAX_OPERATOR_OPTION_LABEL_CHARS {
            return Err(ToolError::message(format!(
                "option label must be at most {MAX_OPERATOR_OPTION_LABEL_CHARS} characters"
            )));
        }
        let description = match option.description {
            Some(description) => {
                let trimmed = description.trim();
                if trimmed.is_empty() {
                    return Err(ToolError::message(
                        "option description must carry text when given",
                    ));
                }
                if trimmed.chars().count() > MAX_OPERATOR_OPTION_DESCRIPTION_CHARS {
                    return Err(ToolError::message(format!(
                        "option description must be at most {MAX_OPERATOR_OPTION_DESCRIPTION_CHARS} characters"
                    )));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        keys.push(key.to_string());
        validated.push(ValidatedOperatorOption {
            key: key.to_string(),
            label: label.to_string(),
            description,
        });
    }
    let mut distinct = keys.clone();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() != keys.len() {
        return Err(ToolError::message("option keys must be distinct"));
    }
    Ok(validated)
}

/// What became of an operator question.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AskOperatorStatus {
    /// The operator answered; the answer is the tool result.
    Answered,
    /// The wait ended without an answer; proceed with best judgment and
    /// record the assumption.
    Timeout,
}

/// The answered half, as the backend door returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorAnswer {
    /// The question's id on the run's question surface.
    pub question_id: String,
    /// The answer as the operator gave it: the chosen key(s) or the text.
    pub answer:      String,
    /// Who answered, as the door renders the principal.
    pub actor:       Option<String>,
}

/// What a backend door reports for one operator question
/// (denkhaus/work#2054): the door owns the primary timeout — it must
/// close the question on the run's surface when the wait ends — so it
/// reports the timeout itself instead of failing, and the tool maps the
/// outcome onto its result. The tool's own [`tokio::time::timeout`]
/// stays as the hang guard for a door that never reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorAskOutcome {
    /// The operator answered; the answer is the tool result.
    Answered(OperatorAnswer),
    /// The wait ended without an answer: the door closed the question on
    /// the surface; proceed with best judgment and record the assumption.
    TimedOut {
        question_id:     String,
        timeout_seconds: u64,
    },
}

/// The `fabro_ask_operator` tool result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AskOperatorResult {
    pub status:      AskOperatorStatus,
    /// The question's id when it is known (an answer names it; a
    /// tool-side timeout may never learn it).
    pub question_id: Option<String>,
    /// The operator's answer (`status = answered` only).
    pub answer:      Option<String>,
    /// Who answered (`status = answered` only).
    pub actor:       Option<String>,
    /// The proceed instruction (`status = timeout` only): the
    /// assumption-recording contract.
    pub guidance:    Option<String>,
}

impl AskOperatorResult {
    fn answered(answer: OperatorAnswer) -> Self {
        Self {
            status:      AskOperatorStatus::Answered,
            question_id: Some(answer.question_id),
            answer:      Some(answer.answer),
            actor:       answer.actor,
            guidance:    None,
        }
    }

    fn timed_out(question_id: Option<String>, timeout_seconds: u64) -> Self {
        Self {
            status: AskOperatorStatus::Timeout,
            question_id,
            answer: None,
            actor: None,
            guidance: Some(format!(
                "no operator answer within {timeout_seconds}s; proceed with your best judgment \
                 and record the assumption (\"assumed X because Y — overridable\") in the run \
                 journal and the PR description"
            )),
        }
    }
}

/// Ask this run's operator one question and wait for the answer.
///
/// The backend door carries the wait (the operator answers through the
/// board) and owns the primary timeout — it closes the question on the
/// run's surface when the wait ends. This function keeps a timeout of
/// its own as the final hang guard ([`DOOR_GRACE_SECONDS`] beyond the
/// door's bound), so a door that never reports cannot hang the agent —
/// the fallback is a RETURN, never a failure (the item's
/// park-rejection).
pub async fn ask_operator(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedAskOperator,
) -> ToolResult<AskOperatorResult> {
    let timeout_seconds = params.timeout_seconds;
    let wait = backend.ask_operator(&params);
    resolve_operator_wait(wait, timeout_seconds).await
}

/// The grace the tool's hang guard grants beyond the door's own timeout
/// bound, so a door that honors its bound is never cut short here.
const DOOR_GRACE_SECONDS: u64 = 5;

/// Resolve one operator-question wait. Split from [`ask_operator`] so the
/// timeout contract is unit-testable without a backend.
async fn resolve_operator_wait<F>(wait: F, timeout_seconds: u64) -> ToolResult<AskOperatorResult>
where
    F: Future<Output = anyhow::Result<OperatorAskOutcome>>,
{
    // The door owns the primary timeout (it must close the question on
    // the surface); this guard only catches a door that hangs past it.
    let guard = Duration::from_secs(timeout_seconds + DOOR_GRACE_SECONDS);
    match timeout(guard, wait).await {
        Ok(Ok(OperatorAskOutcome::Answered(answer))) => Ok(AskOperatorResult::answered(answer)),
        Ok(Ok(OperatorAskOutcome::TimedOut {
            question_id,
            timeout_seconds: door_timeout,
        })) => Ok(AskOperatorResult::timed_out(
            Some(question_id),
            door_timeout,
        )),
        Ok(Err(err)) => Err(ToolError::from_anyhow(&err)),
        Err(_hang) => Ok(AskOperatorResult::timed_out(None, timeout_seconds)),
    }
}

pub fn ask_operator_text(result: &AskOperatorResult) -> String {
    match result.status {
        AskOperatorStatus::Answered => format!(
            "operator answered: {}",
            result.answer.as_deref().unwrap_or_default()
        ),
        AskOperatorStatus::Timeout => "operator did not answer in time; proceed with best \
             judgment and record the assumption"
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use super::*;

    fn option(key: &str, label: &str) -> FabroAskOperatorOption {
        FabroAskOperatorOption {
            key:         key.to_string(),
            label:       label.to_string(),
            description: None,
        }
    }

    fn params(question: &str) -> FabroAskOperatorParams {
        FabroAskOperatorParams {
            question:        question.to_string(),
            options:         Vec::new(),
            context:         None,
            timeout_seconds: None,
        }
    }

    #[test]
    fn validate_rejects_a_blank_question_and_caps_its_length() {
        let err = ValidatedAskOperator::try_from(params("   ")).unwrap_err();
        assert!(err.as_str().contains("question"), "{}", err.as_str());

        let long = "x".repeat(MAX_QUESTION_CHARS + 1);
        let err = ValidatedAskOperator::try_from(params(&long)).unwrap_err();
        assert!(err.as_str().contains("8000"), "{}", err.as_str());
    }

    #[test]
    fn validate_trims_and_defaults_the_timeout() {
        let validated = ValidatedAskOperator::try_from(params("  which layout?  ")).unwrap();
        assert_eq!(validated.question, "which layout?");
        assert_eq!(
            validated.timeout_seconds,
            DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS
        );
        assert!(validated.options.is_empty());
    }

    #[test]
    fn a_freeform_question_needs_no_options_and_a_choice_needs_two() {
        let mut with_one = params("which?");
        with_one.options = vec![option("a", "A")];
        let err = ValidatedAskOperator::try_from(with_one).unwrap_err();
        assert!(err.as_str().contains("2 items"), "{}", err.as_str());

        let mut with_two = params("which?");
        with_two.options = vec![option("a", "Option A"), option("b", "Option B")];
        let validated = ValidatedAskOperator::try_from(with_two).unwrap();
        assert_eq!(validated.options.len(), 2);
    }

    #[test]
    fn options_are_capped_keys_must_be_distinct_and_fields_are_bounded() {
        let mut many = params("which?");
        many.options = (0..=MAX_OPERATOR_OPTIONS)
            .map(|index| option(&index.to_string(), "label"))
            .collect();
        let err = ValidatedAskOperator::try_from(many).unwrap_err();
        assert!(err.as_str().contains("no more than"), "{}", err.as_str());

        let mut duplicate_keys = params("which?");
        duplicate_keys.options = vec![option("a", "A"), option("a", "B")];
        let err = ValidatedAskOperator::try_from(duplicate_keys).unwrap_err();
        assert!(err.as_str().contains("distinct"), "{}", err.as_str());

        let mut long_key = params("which?");
        long_key.options = vec![
            option(&"k".repeat(MAX_OPERATOR_OPTION_KEY_CHARS + 1), "A"),
            option("b", "B"),
        ];
        let err = ValidatedAskOperator::try_from(long_key).unwrap_err();
        assert!(err.as_str().contains("key"), "{}", err.as_str());

        let mut long_label = params("which?");
        long_label.options = vec![
            option("a", &"l".repeat(MAX_OPERATOR_OPTION_LABEL_CHARS + 1)),
            option("b", "B"),
        ];
        let err = ValidatedAskOperator::try_from(long_label).unwrap_err();
        assert!(err.as_str().contains("label"), "{}", err.as_str());
    }

    #[test]
    fn context_is_trimmed_capped_and_blank_is_refused() {
        let mut with_context = params("which?");
        with_context.context = Some("  the fork's background  ".to_string());
        let validated = ValidatedAskOperator::try_from(with_context).unwrap();
        assert_eq!(validated.context.as_deref(), Some("the fork's background"));

        let mut blank = params("which?");
        blank.context = Some("   ".to_string());
        let err = ValidatedAskOperator::try_from(blank).unwrap_err();
        assert!(err.as_str().contains("context"), "{}", err.as_str());

        let mut long = params("which?");
        long.context = Some("c".repeat(MAX_OPERATOR_CONTEXT_CHARS + 1));
        let err = ValidatedAskOperator::try_from(long).unwrap_err();
        assert!(err.as_str().contains("context"), "{}", err.as_str());
    }

    #[test]
    fn timeout_seconds_is_bounded() {
        let mut zero = params("which?");
        zero.timeout_seconds = Some(0);
        let err = ValidatedAskOperator::try_from(zero).unwrap_err();
        assert!(err.as_str().contains("timeout_seconds"), "{}", err.as_str());

        let mut over = params("which?");
        over.timeout_seconds = Some(MAX_OPERATOR_ASK_TIMEOUT_SECONDS + 1);
        let err = ValidatedAskOperator::try_from(over).unwrap_err();
        assert!(err.as_str().contains("timeout_seconds"), "{}", err.as_str());

        let mut valid = params("which?");
        valid.timeout_seconds = Some(MAX_OPERATOR_ASK_TIMEOUT_SECONDS);
        let validated = ValidatedAskOperator::try_from(valid).unwrap();
        assert_eq!(validated.timeout_seconds, MAX_OPERATOR_ASK_TIMEOUT_SECONDS);
    }

    #[tokio::test]
    async fn an_answered_wait_returns_the_answer_as_the_tool_result() {
        let answer = OperatorAnswer {
            question_id: "ask~1".to_string(),
            answer:      "compact cards".to_string(),
            actor:       Some("operator".to_string()),
        };
        let result = resolve_operator_wait(
            ready(Ok(OperatorAskOutcome::Answered(answer))),
            DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS,
        )
        .await
        .unwrap();
        assert_eq!(result.status, AskOperatorStatus::Answered);
        assert_eq!(result.question_id.as_deref(), Some("ask~1"));
        assert_eq!(result.answer.as_deref(), Some("compact cards"));
        assert_eq!(result.actor.as_deref(), Some("operator"));
        assert!(result.guidance.is_none());
        assert_eq!(
            ask_operator_text(&result),
            "operator answered: compact cards"
        );
    }

    #[tokio::test]
    async fn a_door_timeout_returns_proceed_guidance_with_the_question_id_not_a_failure() {
        let result: ToolResult<AskOperatorResult> = resolve_operator_wait(
            ready(Ok(OperatorAskOutcome::TimedOut {
                question_id:     "ask~1".to_string(),
                timeout_seconds: 600,
            })),
            DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS,
        )
        .await;
        let result = result.unwrap();
        assert_eq!(result.status, AskOperatorStatus::Timeout);
        assert_eq!(result.question_id.as_deref(), Some("ask~1"));
        assert!(result.answer.is_none());
        let guidance = result.guidance.expect("the timeout carries guidance");
        assert!(
            guidance.contains("best judgment")
                && guidance.contains("assumed X because Y — overridable")
                && guidance.contains("journal"),
            "the guidance names the assumption-recording contract: {guidance}"
        );
    }

    #[tokio::test]
    async fn a_failed_door_is_an_error_not_a_fallback() {
        let result = resolve_operator_wait(
            ready(Err(anyhow::anyhow!("the question door refused"))),
            DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS,
        )
        .await
        .unwrap_err();
        assert!(result.as_str().contains("refused"), "{}", result.as_str());
    }

    #[test]
    fn status_uses_snake_case_wire_names() {
        assert_eq!(AskOperatorStatus::Answered.to_string(), "answered");
        assert_eq!(AskOperatorStatus::Timeout.to_string(), "timeout");
        assert_eq!(
            serde_json::to_value(AskOperatorStatus::Timeout).unwrap(),
            serde_json::json!("timeout")
        );
    }
}
