//! The stage observation recorder (`fabro_observation_record`,
//! ADR-0038).
//!
//! Every agent stage can record what it observed while working — the
//! durable painpoints and notes that later close the loop from a run
//! back into the tracker. The genus is the OBSERVATION; a painpoint (a
//! friction worth acting on) and a note (context worth keeping) are its
//! two categories. The tool is available to every stage of every run —
//! conductor, revisor, and claimless runs included — because the record
//! carries its run context natively and needs no anchor convention.
//!
//! The tool call is also the PRESENCE CONTRACT (user decision,
//! ADR-0038): a node that declares `x.observations="required"` must call
//! this tool at least once; recording a note that says "nothing durable
//! to record" is the explicit empty entry. The engine validates the
//! presence at stage completion, beside the output schema.
//!
//! Only a workflow stage session can record: the entry belongs to its
//! stage (`execution`, `firing`), and surfaces without a stage (Ask
//! Fabro, `fabro exec`) are refused with a teaching error instead of
//! writing an unattributed record.

use std::fmt::Write as _;
use std::sync::Arc;

use fabro_api::types::{GlobalObservationList, ObservationManageResponse, RunObservation};
use fabro_store::platform_records::{MAX_OBSERVATION_TEXT_CHARS, StagePosition};
use fabro_types::ObservationCategory;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::common::{FabroToolBackend, ToolError, ToolResult};

/// How long one observation entry may be. Entries are one durable
/// thought, not transcripts; the refusal names the limit and the actual
/// length so one trim is enough (the denkhaus/work#1075 ergonomics).
/// The cap itself lives at the record type (`fabro-store`) — the raw
/// append endpoint enforces the same bound (rust-security F2).
pub const MAX_OBSERVATION_CHARS: usize = MAX_OBSERVATION_TEXT_CHARS;

/// The category as the tool's schema offers it to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FabroObservationCategory {
    /// A friction worth acting on: something that slowed this stage down
    /// or will slow the next one.
    Painpoint,
    /// Context worth keeping without an action demand — including the
    /// explicit "nothing durable to record" empty entry.
    Note,
    /// Follow-on work deliberately postponed ("nachgezogene Arbeiten"):
    /// a demand to be tracked, NOT run friction — deferred is not a
    /// painpoint (denkhaus/work#1775).
    Deferred,
}

impl From<FabroObservationCategory> for ObservationCategory {
    fn from(category: FabroObservationCategory) -> Self {
        match category {
            FabroObservationCategory::Painpoint => Self::Painpoint,
            FabroObservationCategory::Note => Self::Note,
            FabroObservationCategory::Deferred => Self::Deferred,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroObservationRecordParams {
    /// Whether this entry is a painpoint (friction worth acting on), a
    /// note (context worth keeping), or a deferred (a follow-on work
    /// demand deliberately postponed — not run friction).
    pub category: FabroObservationCategory,
    /// The entry as the stage observed it: one durable thought, trimmed
    /// and non-blank. When there is nothing durable, record a note that
    /// says so — the call itself is the presence contract.
    pub text:     String,
}

/// A validated observation entry: its category and a normalized text.
#[derive(Debug)]
pub struct ValidatedObservation {
    pub category: ObservationCategory,
    pub text:     String,
}

impl TryFrom<FabroObservationRecordParams> for ValidatedObservation {
    type Error = ToolError;

    fn try_from(params: FabroObservationRecordParams) -> Result<Self, Self::Error> {
        let text = params.text.trim();
        if text.is_empty() {
            return Err(ToolError::message(
                "observation text must not be blank; record a note saying \"nothing durable to \
                 record\" when there is nothing — the call itself satisfies the presence contract",
            ));
        }
        let char_count = text.chars().count();
        if char_count > MAX_OBSERVATION_CHARS {
            return Err(ToolError::message(format!(
                "observation text exceeds the {MAX_OBSERVATION_CHARS}-character limit: \
                 {char_count} characters"
            )));
        }
        Ok(Self {
            category: params.category.into(),
            text:     text.to_string(),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct ObservationRecordResult {
    /// The run the observation was recorded for.
    pub run_id:   String,
    /// The record's per-run `seq`: the entry's identity, what the
    /// work-item link seam references.
    pub seq:      u64,
    /// The category as stored.
    pub category: ObservationCategory,
}

/// Record one observation for `run_id` from the stage `position`
/// identifies. The backend appends the `observation.recorded` platform
/// record and returns its `seq`.
pub async fn record_observation(
    backend: Arc<dyn FabroToolBackend>,
    run_id: fabro_types::RunId,
    position: StagePosition,
    validated: ValidatedObservation,
) -> ToolResult<ObservationRecordResult> {
    let seq = backend
        .record_observation(&run_id, position, validated.category, &validated.text)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    Ok(ObservationRecordResult {
        run_id: run_id.to_string(),
        seq,
        category: validated.category,
    })
}

pub fn record_observation_text(result: &ObservationRecordResult) -> String {
    format!("{} recorded at seq {}", result.category, result.seq)
}

/// `fabro_observation_list` (ADR-0039 stage D part 2): the read twin of
/// `fabro observation list` — a run's facts, so a packet's summary can
/// be verified against the records themselves.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroObservationListParams {
    /// The run whose observation records to read: a FULL run id (the
    /// CLI facade's own validation). A foreign run's facts are readable
    /// by design — the adjudicator verifies other runs' packets.
    pub run: String,
}

/// The observation read: the run it was read for and its records in
/// `seq` order.
#[derive(Debug, Serialize)]
pub struct ObservationListResult {
    /// The run whose facts these are.
    pub run_id:       String,
    /// The records in the server's `seq` order.
    pub observations: Vec<RunObservation>,
}

/// The target parse: a FULL run id, the rule `fabro observation list`
/// enforces on its `--run-id` — door symmetry means the tool twin
/// refuses the same argv the facade refuses.
fn parse_target_run(run: &str) -> ToolResult<fabro_types::RunId> {
    let trimmed = run.trim();
    trimmed
        .parse()
        .map_err(|err| ToolError::message(format!("{trimmed} is not a run id: {err}")))
}

/// Read one run's observation records through the backend. The target
/// must be a run id — a selector would resolve to a run the caller may
/// not have meant, and the queue's packets name ids anyway.
pub async fn list_observations(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroObservationListParams,
) -> ToolResult<ObservationListResult> {
    let run_id = parse_target_run(&params.run)?;
    let observations = backend
        .list_run_observations(&run_id)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    Ok(ObservationListResult {
        run_id: run_id.to_string(),
        observations,
    })
}

/// The list rendering: count and run, then one line per record with its
/// seq, category and fact head — the full text rides the JSON payload.
pub fn list_observations_text(result: &ObservationListResult) -> String {
    if result.observations.is_empty() {
        return format!(
            "no observation records on run {} — nothing its stages recorded",
            result.run_id
        );
    }
    let mut listed = format!(
        "{} observation record(s) on run {}:",
        result.observations.len(),
        result.run_id
    );
    for observation in &result.observations {
        let head = super::common::first_line_capped(&observation.text, 120);
        let _ = write!(
            listed,
            "\nseq {} ({}): {head}",
            observation.seq, observation.category
        );
    }
    listed
}

/// `fabro_observation_manage` (ADR-0044): the triager's decision door.
/// One triage decision on one observation record, keyed to its (run,
/// seq) identity — the keyed row the feed's derivation reads beside the
/// links (a decision note on the caller's own run has no address
/// connection to the target; ADR-0044 rejected the textmatch).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroObservationManageParams {
    /// The run that recorded the observation: a FULL run id.
    #[serde(rename = "runId")]
    pub run_id:   String,
    /// The record's per-run seq — its identity beside the run id.
    pub seq:      u64,
    /// The triage action. `no_filing`: no work item is warranted.
    /// `link_existing`: an already-filed item carries the finding — the
    /// link is written, never a second item. `filing_blocked`: the
    /// filing write FAILED (rate limited, 4xx) — the record parks for
    /// the park TTL and then returns to the untriaged feed (work#1585).
    pub action:   FabroObservationManageAction,
    /// Why — the durable rationale the operator and the next pass
    /// read.
    pub reason:   String,
    /// The work item's project id. Required with `link_existing`;
    /// ignored otherwise.
    pub project:  Option<String>,
    /// The already-filed item's provider-stable key. Required with
    /// `link_existing`.
    #[serde(rename = "itemKey")]
    pub item_key: Option<String>,
}

/// The action as the tool's schema offers it to the model. The wire
/// vocabulary is snake_case (the OpenAPI enum) — `strum::Display`
/// owns the variant→string map (the repo's strum rule), so
/// `to_string()` yields `no_filing` / `link_existing` directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, Deserialize, JsonSchema)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum FabroObservationManageAction {
    /// No work item is warranted; the record derives `reviewed`.
    NoFiling,
    /// An already-filed item carries the finding; the link is written
    /// (dedupe at the link, ADR-0038 decision 5).
    LinkExisting,
    /// A FAILED filing write parks the record (work#1585): the record
    /// derives `filing_blocked` for the park's bounded TTL, then
    /// re-derives `untriaged` and returns to the feed. The decision
    /// writes alone — never a link.
    FilingBlocked,
}

/// Record one triage decision through the backend. The target run must
/// be a run id — the same rule every observation surface enforces.
pub async fn manage_observation(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroObservationManageParams,
) -> ToolResult<ObservationManageResponse> {
    let run_id = parse_target_run(&params.run_id)?;
    let reason = params.reason.trim();
    if reason.is_empty() {
        return Err(ToolError::message(
            "the decision reason must not be blank — a decision without a rationale teaches \
             nothing",
        ));
    }
    if params.action == FabroObservationManageAction::LinkExisting
        && (params.project.as_deref().unwrap_or("").trim().is_empty()
            || params.item_key.as_deref().unwrap_or("").trim().is_empty())
    {
        return Err(ToolError::message(
            "link_existing needs the item half beside the observation half — pass project and \
             itemKey",
        ));
    }
    backend
        .observation_manage(
            &run_id,
            params.seq,
            &params.action.to_string(),
            reason,
            params.project.as_deref().map(str::trim),
            params.item_key.as_deref().map(str::trim),
        )
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

/// The manage rendering: the decision, the record, the reason.
pub fn manage_observation_text(result: &ObservationManageResponse) -> String {
    format!(
        "{} decided on {} seq {}: {} — {}",
        result.action, result.run_id, result.seq, result.reason, result.decided_at
    )
}

/// `fabro_observation_feed` (ADR-0044): the global observations feed —
/// the triager's worklist read, door-symmetric with
/// `fabro observation feed`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroObservationFeedParams {
    /// The record category; absent lists all.
    pub category: Option<FabroObservationCategory>,
    /// The observation's state; absent lists all. The triager's
    /// worklist is `untriaged` — a note is born `none` and never
    /// serves into it (work#2000).
    pub triage:   Option<String>,
    /// Exact run id; narrows the feed to one run.
    pub run:      Option<String>,
    /// Case-insensitive text containment over the record body.
    pub q:        Option<String>,
    /// Sort key: `recorded` (oldest first) or `-recorded` (newest
    /// first, the default).
    pub sort:     Option<String>,
    /// Maximum items to return (1-100); also the page size.
    pub limit:    Option<u32>,
    /// 1-based results page (default 1).
    pub page:     Option<u32>,
}

/// The feed page size's default and ceiling; a larger request is clamped.
pub(crate) const DEFAULT_FEED_LIMIT: u32 = 25;
pub(crate) const MAX_FEED_LIMIT: u32 = 100;

/// Read the global feed through the backend.
pub async fn observation_feed(
    backend: Arc<dyn FabroToolBackend>,
    params: FabroObservationFeedParams,
) -> ToolResult<GlobalObservationList> {
    let category = params
        .category
        .map(|category| ObservationCategory::from(category).to_string());
    backend
        .observation_feed(
            category.as_deref(),
            params.triage.as_deref(),
            params.run.as_deref(),
            params.q.as_deref(),
            params.sort.as_deref(),
            params
                .limit
                .unwrap_or(DEFAULT_FEED_LIMIT)
                .clamp(1, MAX_FEED_LIMIT),
            params.page.unwrap_or(1).max(1),
        )
        .await
        .map_err(|err| ToolError::from_anyhow(&err))
}

/// The feed rendering: count and total, then one line per record with
/// its run, seq, state and fact head — the full text rides the
/// JSON payload.
pub fn observation_feed_text(result: &GlobalObservationList) -> String {
    if result.observations.is_empty() {
        return "the observation feed page is empty".to_string();
    }
    let mut listed = format!(
        "{} observation record(s) on this page ({} total):",
        result.observations.len(),
        result.total
    );
    for observation in &result.observations {
        let head = super::common::first_line_capped(&observation.text, 120);
        let _ = write!(
            listed,
            "\n{} seq {} [{}]: {head}",
            observation.run_id, observation.seq, observation.state
        );
    }
    listed
}

#[cfg(test)]
mod tests {
    use fabro_api::types::{GlobalObservationState, ObservationTriageDecision};

    use super::*;

    fn params(category: FabroObservationCategory, text: &str) -> FabroObservationRecordParams {
        FabroObservationRecordParams {
            category,
            text: text.to_string(),
        }
    }

    #[test]
    fn a_painpoint_entry_validates_and_trims() {
        let validated = ValidatedObservation::try_from(params(
            FabroObservationCategory::Painpoint,
            "  the \
             gate refused every push because a run PR stayed open  ",
        ))
        .expect("a normal painpoint validates");
        assert_eq!(validated.category, ObservationCategory::Painpoint);
        assert_eq!(
            validated.text,
            "the gate refused every push because a run PR stayed open"
        );
    }

    #[test]
    fn a_note_entry_keeps_its_category() {
        let validated = ValidatedObservation::try_from(params(
            FabroObservationCategory::Note,
            "nothing \
             durable to record",
        ))
        .expect("the explicit empty entry validates");
        assert_eq!(validated.category, ObservationCategory::Note);
    }

    #[test]
    fn a_deferred_entry_keeps_its_category() {
        let validated = ValidatedObservation::try_from(params(
            FabroObservationCategory::Deferred,
            "deferred: \
             bump the toolchain image after the release",
        ))
        .expect("a postponed follow-up validates");
        assert_eq!(
            validated.category,
            ObservationCategory::Deferred,
            "the third category rides the record untouched (work#1775)"
        );
    }

    #[test]
    fn a_blank_entry_is_refused_with_the_empty_entry_teaching() {
        let error = ValidatedObservation::try_from(params(FabroObservationCategory::Note, "  "))
            .expect_err("a blank entry must fail");
        let message = error.to_string();
        assert!(
            message.contains("nothing durable"),
            "the refusal teaches the explicit empty entry: {message}"
        );
    }

    #[test]
    fn an_over_long_entry_is_refused_with_limit_and_length() {
        let long = "x".repeat(2147);
        let error = ValidatedObservation::try_from(params(FabroObservationCategory::Note, &long))
            .expect_err("an over-long entry must fail");
        let message = error.to_string();
        assert!(
            message.contains("2000-character limit"),
            "the refusal names the limit: {message}"
        );
        assert!(
            message.contains("2147 characters"),
            "the refusal names the actual length: {message}"
        );
    }

    #[test]
    fn the_text_renderer_names_category_and_seq() {
        let result = ObservationRecordResult {
            run_id:   "01M55K4RBQWR3D98VSR9X1P552".to_string(),
            seq:      7,
            category: ObservationCategory::Painpoint,
        };
        assert_eq!(
            record_observation_text(&result),
            "painpoint recorded at seq 7"
        );
    }

    #[test]
    fn the_list_read_refuses_anything_but_a_run_id() {
        let refused =
            parse_target_run("  not-a-run-id  ").expect_err("a selector must not pass as a run id");
        assert!(
            refused.to_string().contains("is not a run id"),
            "the refusal names the CLI facade's own rule: {refused}"
        );

        let accepted = parse_target_run("  01M5844J1FDD00000000000000  ").expect("a run id parses");
        assert_eq!(accepted.to_string(), "01M5844J1FDD00000000000000");
    }

    #[test]
    fn the_list_renderer_names_count_run_and_fact_heads() {
        let listed = list_observations_text(&ObservationListResult {
            run_id:       "01M5844J1FDD".to_string(),
            observations: vec![RunObservation {
                seq:               1,
                category:          ObservationCategory::Painpoint,
                text:              "gate.refused_push\nevery push failed".to_string(),
                execution:         None,
                firing:            None,
                stage:             None,
                linked_work_items: Vec::new(),
                recorded_at:       None,
                state:             GlobalObservationState::Untriaged,
                triage:            ObservationTriageDecision {
                    decision:   None,
                    reason:     None,
                    decided_at: None,
                    by_run:     None,
                },
            }],
        });
        assert_eq!(
            listed.lines().next(),
            Some("1 observation record(s) on run 01M5844J1FDD:"),
            "the head names count and run: {listed}"
        );
        assert!(
            listed.contains("seq 1 (painpoint): gate.refused_push"),
            "one line per record with its seq, category and fact head: {listed}"
        );

        let empty = list_observations_text(&ObservationListResult {
            run_id:       "01M5844J1FDD".to_string(),
            observations: Vec::new(),
        });
        assert!(
            empty.contains("nothing its stages recorded"),
            "the empty arm says the run recorded nothing: {empty}"
        );
    }
}
