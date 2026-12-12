//! The description pins: every run tool's description states each hard
//! limit its validation enforces, by the bound itself.
//!
//! A tool description is the contract the model reads in every workflow
//! that holds the tool; a limit that lives only in a refusal costs one
//! call per run, and one that lives only in a prompt is enforced by
//! refusal instead of by instruction. The catalog is the authority, so
//! this net iterates it the way the dispatcher completeness net does: a
//! catalog entry without a pin row fails, a row naming no catalog entry
//! fails, and every fragment is formatted from the constant the
//! validation compares against — prose and refusal cannot drift apart.

use fabro_store::platform_records::MAX_OBSERVATION_TEXT_CHARS;
use fabro_store::session_transcript::{DEFAULT_MAX_TOKENS, MAX_MAX_TOKENS};
use fabro_types::verdict_grammar::VERDICT_SETTLED_WIRE_CODE;
use fabro_types::{
    MAX_PAIR_MESSAGE_BYTES, MAX_RUN_TITLE_CHARS, MAX_WORKFLOW_VERSION_BYTES,
    MAX_WORKFLOW_VERSION_FILE_BYTES, MAX_WORKFLOW_VERSION_FILES, OrchestrationVerdict,
    RUN_FILE_READ_MAX_BYTES, RunStatusKind,
};
use fabro_work::{AcceptanceState, LABEL_DOOR_LABEL, RUN_BRANCH_PREFIX};

use crate::ask::MAX_QUESTION_CHARS;
use crate::ask_operator::{
    DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS, MAX_OPERATOR_ASK_TIMEOUT_SECONDS,
    MAX_OPERATOR_CONTEXT_CHARS, MAX_OPERATOR_OPTION_DESCRIPTION_CHARS,
    MAX_OPERATOR_OPTION_KEY_CHARS, MAX_OPERATOR_OPTION_LABEL_CHARS, MAX_OPERATOR_OPTIONS,
    OPERATOR_ASK_BUDGET_PER_RUN,
};
use crate::blob::{DEFAULT_PAGE_LINES, MAX_PAGE_LINES, PAGE_MAX_BYTES};
use crate::create::MAX_CREATE_RUNS;
use crate::events::{DEFAULT_EVENTS_FIRST, MAX_EVENTS_FIRST};
use crate::gather::{
    DEFAULT_GATHER_POLL_INTERVAL_SECONDS, DEFAULT_GATHER_TIMEOUT_SECONDS, MAX_GATHER_RUNS,
    MAX_GATHER_TIMEOUT_SECONDS, MIN_GATHER_POLL_INTERVAL_SECONDS,
};
use crate::observation::{DEFAULT_FEED_LIMIT, MAX_FEED_LIMIT};
use crate::run_files::RUN_FILES_MAX_DEPTH;
use crate::run_pull_request::{
    DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS, MAX_PULL_REQUEST_CREATE_TIMEOUT_MS,
};
use crate::search::{MAX_SEARCH_FIRST, MAX_SEARCH_RUN_IDS};
use crate::session_read::MIN_MAX_TOKENS;
use crate::session_search::{DEFAULT_SESSION_SEARCH_LIMIT, MAX_SESSION_SEARCH_LIMIT};
use crate::wait::MAX_WAIT_TIMEOUT_MS;
use crate::work::{DEFAULT_WORK_LIST_LIMIT, MAX_WORK_LIST_LIMIT, WORK_ITEM_PRIORITY_MAX};
use crate::{
    FABRO_ASK_OPERATOR_TOOL_NAME, FABRO_ASK_TOOL_NAME, FABRO_BLOB_TOOL_NAME,
    FABRO_OBSERVATION_FEED_TOOL_NAME, FABRO_OBSERVATION_LIST_TOOL_NAME,
    FABRO_OBSERVATION_MANAGE_TOOL_NAME, FABRO_OBSERVATION_RECORD_TOOL_NAME,
    FABRO_PR_PUSH_RESOLUTION_TOOL_NAME, FABRO_RUN_CREATE_TOOL_NAME, FABRO_RUN_DIFFS_TOOL_NAME,
    FABRO_RUN_EVENTS_TOOL_NAME, FABRO_RUN_FILE_TOOL_NAME, FABRO_RUN_FILES_TOOL_NAME,
    FABRO_RUN_GATHER_TOOL_NAME, FABRO_RUN_GET_TOOL_NAME, FABRO_RUN_INTERACT_TOOL_NAME,
    FABRO_RUN_MARK_TOOL_NAME, FABRO_RUN_MERGE_TOOL_NAME, FABRO_RUN_PAIR_TOOL_NAME,
    FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME, FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME,
    FABRO_RUN_QUEUE_TOOL_NAME, FABRO_RUN_SEARCH_TOOL_NAME, FABRO_RUN_SET_TITLE_TOOL_NAME,
    FABRO_RUN_WAIT_TOOL_NAME, FABRO_SESSION_READ_TOOL_NAME, FABRO_SESSION_SEARCH_TOOL_NAME,
    FABRO_WORK_CLOSE_TOOL_NAME, FABRO_WORK_COMMENT_CREATE_TOOL_NAME, FABRO_WORK_COMMENTS_TOOL_NAME,
    FABRO_WORK_CREATE_TOOL_NAME, FABRO_WORK_LIST_TOOL_NAME, FABRO_WORK_NEXT_TOOL_NAME,
    FABRO_WORK_RADIUS_TOOL_NAME, FABRO_WORK_RELANE_TOOL_NAME, FABRO_WORK_RELEASE_TOOL_NAME,
    FABRO_WORK_SHOW_TOOL_NAME, FABRO_WORK_UPDATE_TOOL_NAME,
    FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME,
};

/// One row: the tool name, then `(what is limited, the fragment the
/// description must carry)`. Fragments are matched with the description's
/// backticks removed — markup is not content.
type Pins = Vec<(&'static str, Vec<(&'static str, String)>)>;

fn pins() -> Pins {
    vec![
        (FABRO_WORKFLOW_VERSION_CREATE_TOOL_NAME, vec![
            ("file count", MAX_WORKFLOW_VERSION_FILES.to_string()),
            (
                "file bytes",
                format!("{} KiB", MAX_WORKFLOW_VERSION_FILE_BYTES / 1024),
            ),
            (
                "total bytes",
                format!("{} MiB", MAX_WORKFLOW_VERSION_BYTES / (1024 * 1024)),
            ),
            ("exclusive source", "exactly one of".to_string()),
            (
                "entrypoint",
                "entrypoint must be one of the files".to_string(),
            ),
        ]),
        (FABRO_RUN_CREATE_TOOL_NAME, vec![
            ("runs per call", format!("1 to {MAX_CREATE_RUNS}")),
            ("explicit target", "explicit target".to_string()),
            ("title chars", MAX_RUN_TITLE_CHARS.to_string()),
        ]),
        (FABRO_RUN_SEARCH_TOOL_NAME, vec![
            ("page", format!("at most {MAX_SEARCH_FIRST}")),
            ("selectors", format!("1 to {MAX_SEARCH_RUN_IDS}")),
            ("date format", "RFC3339".to_string()),
            (
                "in_flight set",
                RunStatusKind::IN_FLIGHT_KINDS
                    .iter()
                    .map(RunStatusKind::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            ("repository", "exact owner/repository match".to_string()),
            ("pull_request_state", "open, merged, or closed".to_string()),
            (
                "server-side",
                "apply server-side, before pagination".to_string(),
            ),
        ]),
        (FABRO_RUN_GET_TOOL_NAME, vec![(
            "run_id",
            "run_id is required".to_string(),
        )]),
        (FABRO_RUN_INTERACT_TOOL_NAME, vec![
            ("approval", "approve and deny are refused".to_string()),
            ("message", "message is required".to_string()),
            ("link_parent", "parent_id is required".to_string()),
            ("answer", "answer is required".to_string()),
            (
                "deny reason",
                "reason is accepted for action deny only".to_string(),
            ),
        ]),
        (FABRO_RUN_GATHER_TOOL_NAME, vec![
            ("runs per call", format!("1 to {MAX_GATHER_RUNS}")),
            ("timeout", format!("at most {MAX_GATHER_TIMEOUT_SECONDS}")),
            (
                "poll interval",
                format!("at least {MIN_GATHER_POLL_INTERVAL_SECONDS}"),
            ),
            (
                "default timeout",
                format!("default {DEFAULT_GATHER_TIMEOUT_SECONDS}"),
            ),
            (
                "default poll interval",
                format!("default {DEFAULT_GATHER_POLL_INTERVAL_SECONDS}"),
            ),
        ]),
        (FABRO_RUN_PAIR_TOOL_NAME, vec![
            ("message bytes", MAX_PAIR_MESSAGE_BYTES.to_string()),
            ("start", "stage_id is required".to_string()),
            ("pair actions", "pair_id is required".to_string()),
        ]),
        (FABRO_RUN_EVENTS_TOOL_NAME, vec![
            ("page", format!("at most {MAX_EVENTS_FIRST}")),
            ("default page", format!("default {DEFAULT_EVENTS_FIRST}")),
            ("direction", "asc or desc".to_string()),
            ("details", "event_ids is required".to_string()),
            ("search", "query is required".to_string()),
        ]),
        (FABRO_RUN_SET_TITLE_TOOL_NAME, vec![
            ("chars", format!("at most {MAX_RUN_TITLE_CHARS} characters")),
            ("line", "single line".to_string()),
            ("blank", "blank title is refused".to_string()),
        ]),
        (FABRO_RUN_MARK_TOOL_NAME, vec![
            ("fields", "merge or closable".to_string()),
            (
                "verdicts",
                "enabled, refused, parked, or verified".to_string(),
            ),
            ("verified field", "verified on closable".to_string()),
            (
                "verified code",
                "orchestration_verified_not_closable".to_string(),
            ),
            (
                "verified hold",
                "its claim HOLDS until the close lands it".to_string(),
            ),
            // The already-landed settle rule (denkhaus/work#2165, PR
            // #958) and the transition table (denkhaus/work#2172) pin
            // different layers of the same door: the settle rule is the
            // adjudicator's WHEN-to-write discipline, the table is what
            // the door accepts. Both survive.
            (
                "already-landed settle",
                "settles merge=verified, NEVER a repeated parked".to_string(),
            ),
            // The transition table (denkhaus/work#2172): the settled set
            // is formatted from [`OrchestrationVerdict::SETTLED`] — the
            // classifier refuses on `is_settled`, so prose and refusal
            // read one predicate. Pin fragments match the description
            // with its backticks removed, so the fragment carries none.
            (
                "settled set",
                OrchestrationVerdict::SETTLED
                    .into_iter()
                    .map(|verdict| verdict.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            ("settled writes", "accepts NO further write".to_string()),
            ("settled re-mark", "the same value included".to_string()),
            ("settled code", VERDICT_SETTLED_WIRE_CODE.to_string()),
            (
                "legal writes",
                "Pending (no verdict yet) and parked".to_string(),
            ),
            // The evidence-based exception (operator decision of
            // 2026-12-12): the pool repair flip, gated on the fold state
            // named from [`AcceptanceState::NoClaimOpenItem`] — the same
            // shape the queue's walk decides on.
            ("repair pair", "from refused to enabled".to_string()),
            (
                "repair shape",
                format!(
                    "terminal, unarchived, an OPEN pull request, a released claim, item fold {}",
                    AcceptanceState::NoClaimOpenItem
                ),
            ),
            (
                "repair gate",
                "without that evidence the flip answers".to_string(),
            ),
            ("target", "full run id".to_string()),
            ("grant", "refuses a field".to_string()),
            ("self", "marking itself".to_string()),
        ]),
        (FABRO_RUN_QUEUE_TOOL_NAME, vec![
            ("fields", "merge or closable".to_string()),
            ("verdict", "enabled, refused, or verified".to_string()),
            (
                "verified worklist",
                "field=merge + verdict=verified".to_string(),
            ),
            ("requires shape", "field=verdict pair".to_string()),
            ("requires other field", "the OTHER field".to_string()),
            (
                "requires exclusivity",
                "cannot combine with verdict".to_string(),
            ),
            ("blank workflow", "a blank value is refused".to_string()),
        ]),
        (FABRO_RUN_MERGE_TOOL_NAME, vec![
            ("target", "full run id".to_string()),
            (
                "precondition",
                "latest merge verdict is enabled".to_string(),
            ),
            ("no verdict", "writes no verdict".to_string()),
        ]),
        (FABRO_RUN_PUSH_RESOLUTION_TOOL_NAME, vec![
            ("target", "full run id".to_string()),
            ("commit", "a blank commit is refused".to_string()),
            ("branch", "run's own".to_string()),
            ("fast-forward", "non-fast-forward".to_string()),
        ]),
        (FABRO_PR_PUSH_RESOLUTION_TOOL_NAME, vec![
            ("target", "the packet's".to_string()),
            ("blank", "a blank value of".to_string()),
            ("label", LABEL_DOOR_LABEL.to_string()),
            ("closed", "closed or merged pull request".to_string()),
            ("branch", format!("starting with {RUN_BRANCH_PREFIX}")),
            ("fast-forward", "non-fast-forward".to_string()),
        ]),
        (FABRO_OBSERVATION_LIST_TOOL_NAME, vec![(
            "target",
            "full run id".to_string(),
        )]),
        (FABRO_WORK_RADIUS_TOOL_NAME, vec![
            ("item key", "a blank value is refused".to_string()),
            ("project", "project to use this run's project".to_string()),
        ]),
        (FABRO_WORK_COMMENTS_TOOL_NAME, vec![
            ("item key", "a blank value is refused".to_string()),
            ("project", "project to use this run's project".to_string()),
        ]),
        (FABRO_WORK_COMMENT_CREATE_TOOL_NAME, vec![
            ("item key", "a blank value of either is refused".to_string()),
            ("body", "a blank value of either is refused".to_string()),
            ("project", "project to use this run's project".to_string()),
            // The provenance contract (denkhaus/work#1753): the door
            // stamps the block, the caller never writes it.
            ("provenance", "the marking is the door's".to_string()),
        ]),
        (FABRO_RUN_PULL_REQUEST_CREATE_TOOL_NAME, vec![
            ("target", "full id".to_string()),
            ("model", "a blank value is refused".to_string()),
            (
                "timeout",
                format!("at most {MAX_PULL_REQUEST_CREATE_TIMEOUT_MS}"),
            ),
            (
                "timeout default",
                format!("{DEFAULT_PULL_REQUEST_CREATE_TIMEOUT_MS}"),
            ),
            ("pending", "call again to continue waiting".to_string()),
            (
                "merge discipline",
                "the merger gear and the human own it".to_string(),
            ),
        ]),
        (FABRO_OBSERVATION_RECORD_TOOL_NAME, vec![
            (
                "chars",
                format!("at most {MAX_OBSERVATION_TEXT_CHARS} characters"),
            ),
            ("categories", "deferred".to_string()),
            ("blank", "blank or longer is refused".to_string()),
            ("stage", "workflow stage".to_string()),
        ]),
        (FABRO_OBSERVATION_MANAGE_TOOL_NAME, vec![
            ("target", "full run id".to_string()),
            ("actions", "filing_blocked".to_string()),
            ("link_existing", "project and itemKey".to_string()),
            ("reason", "blank reason is refused".to_string()),
            // work#2121: the idempotent echo is taught as terminal in the
            // tool's own contract — a rule that lives only in a prompt is
            // enforced by refusal instead of by instruction.
            (
                "already_linked echo",
                "the record is already disposed".to_string(),
            ),
        ]),
        (FABRO_OBSERVATION_FEED_TOOL_NAME, vec![
            ("default page", format!("default {DEFAULT_FEED_LIMIT}")),
            ("page cap", format!("at most {MAX_FEED_LIMIT}")),
            ("categories", "deferred".to_string()),
            ("clamped", "clamped".to_string()),
            ("bench", "NEVER appear in this feed".to_string()),
        ]),
        (FABRO_RUN_WAIT_TOOL_NAME, vec![
            ("run_id", "run_id is required".to_string()),
            ("timeout floor", "at least 1".to_string()),
            ("timeout cap", format!("at most {MAX_WAIT_TIMEOUT_MS}")),
        ]),
        (FABRO_RUN_DIFFS_TOOL_NAME, vec![(
            "target",
            "run id".to_string(),
        )]),
        (FABRO_WORK_NEXT_TOOL_NAME, vec![
            ("lane", "lane is required".to_string()),
            ("exclusivity", "live claim per item and per run".to_string()),
            ("project", "project to use this run's project".to_string()),
            ("backpressure", "the blocking PR's merge state".to_string()),
            (
                "escalation",
                format!(
                    "older than {} hours escalates",
                    fabro_work::AWAITING_MERGE_ESCALATION_AFTER.num_hours()
                ),
            ),
            (
                "drained-lane park",
                "park this lap and wait for the merge verdict".to_string(),
            ),
        ]),
        (FABRO_WORK_SHOW_TOOL_NAME, vec![
            ("item key", "blank itemKey is refused".to_string()),
            ("project", "project to use this run's project".to_string()),
        ]),
        (FABRO_WORK_LIST_TOOL_NAME, vec![
            (
                "default page",
                format!("defaults to {DEFAULT_WORK_LIST_LIMIT}"),
            ),
            ("page cap", format!("at most {MAX_WORK_LIST_LIMIT}")),
            ("blank filters", "blank filter value is refused".to_string()),
            ("clamped", "clamped".to_string()),
        ]),
        (FABRO_WORK_CLOSE_TOOL_NAME, vec![
            ("reason", "blank reason is refused".to_string()),
            ("grant", "work_item_close under [run.grants]".to_string()),
            ("grant code", "close_not_adjudicator".to_string()),
            ("claim code", "close_no_live_claim".to_string()),
            (
                "arm one",
                "closable: enabled (the merger integrated its pull request)".to_string(),
            ),
            (
                "arm two",
                "merge: verified (the adjudicator verified the run's park".to_string(),
            ),
            (
                "provenance",
                "only when a workflow declaring work_item_close wrote it".to_string(),
            ),
            ("verdict code", "close_not_closable".to_string()),
            ("radius code", "close_radius_open".to_string()),
            ("no force", "this tool never forces".to_string()),
            ("lands", "close LANDS the claim".to_string()),
            ("project", "project to use this run's project".to_string()),
        ]),
        (FABRO_WORK_CREATE_TOOL_NAME, vec![
            (
                "title and body",
                "title and body must not be blank".to_string(),
            ),
            (
                "observation refs",
                "a malformed runId is refused".to_string(),
            ),
            (
                "mandatory priority",
                format!("priority (integer {WORK_ITEM_PRIORITY_MAX}, files the prio:pN label)"),
            ),
            (
                "mandatory type",
                "type (task|bug|feature|epic, files the type:<t> label) are required on \
                 EVERY filing"
                    .to_string(),
            ),
            (
                "server beyond it",
                "the server refuses a create without both".to_string(),
            ),
            (
                "refusal names families",
                "the refusal names the missing families".to_string(),
            ),
            (
                "family conflict",
                "contradicting the parameters is refused".to_string(),
            ),
            (
                "lane choice",
                "Optional lane is the lane NAME as the project declares it".to_string(),
            ),
            (
                "unknown lane",
                "refuses an unknown lane, naming the declared ones".to_string(),
            ),
            (
                "no lane",
                "OMIT lane to file into NO lane — the human-triage backlog, which no \
                 agent lane claims"
                    .to_string(),
            ),
            (
                "surface decides",
                "Choose the lane by the fix surface, never by where the finding was \
                 recorded"
                    .to_string(),
            ),
            (
                "outside this repository",
                "fix lands outside this repository".to_string(),
            ),
            (
                "deploy-conditioned",
                "waits on a deploy or a live observation".to_string(),
            ),
            (
                "misroute cost",
                "one claim-and-release lap per encounter".to_string(),
            ),
        ]),
        (FABRO_WORK_CLOSE_TOOL_NAME, vec![(
            "reason",
            "a blank reason is refused".to_string(),
        )]),
        (FABRO_WORK_UPDATE_TOOL_NAME, vec![
            ("at least one", "a title or a body".to_string()),
            ("blank", "blank is refused".to_string()),
        ]),
        (FABRO_WORK_RELEASE_TOOL_NAME, vec![
            ("claim", "claim id".to_string()),
            ("reason", "reason is refused".to_string()),
        ]),
        (FABRO_WORK_RELANE_TOOL_NAME, vec![
            ("fixed placement", "the placement is FIXED".to_string()),
            ("ops label", fabro_work::OPS_TOPIC_LABEL.to_string()),
            ("no lane parameter", "the call names no lane".to_string()),
            (
                "blank values",
                "a blank value of either is refused".to_string(),
            ),
            ("lock wins", "the lock always wins".to_string()),
            ("ambiguity", "The door cannot judge ambiguity".to_string()),
            ("release-only arm", "stays release-only".to_string()),
            ("audit trace", "lands an audit comment".to_string()),
            ("user door", "the operator's door".to_string()),
            ("project", "project to use this run's project".to_string()),
        ]),
        (FABRO_ASK_TOOL_NAME, vec![
            ("question chars", format!("at most {MAX_QUESTION_CHARS}")),
            ("required", "question is required".to_string()),
        ]),
        (FABRO_ASK_OPERATOR_TOOL_NAME, vec![
            ("question chars", format!("at most {MAX_QUESTION_CHARS}")),
            ("required", "question is required".to_string()),
            ("options window", format!("2 to {MAX_OPERATOR_OPTIONS}")),
            (
                "option key chars",
                format!("at most {MAX_OPERATOR_OPTION_KEY_CHARS}"),
            ),
            (
                "option label chars",
                format!("at most {MAX_OPERATOR_OPTION_LABEL_CHARS}"),
            ),
            (
                "option description chars",
                format!("at most {MAX_OPERATOR_OPTION_DESCRIPTION_CHARS}"),
            ),
            (
                "context chars",
                format!("at most {MAX_OPERATOR_CONTEXT_CHARS}"),
            ),
            (
                "budget",
                format!("at most {OPERATOR_ASK_BUDGET_PER_RUN} questions per run"),
            ),
            (
                "default timeout",
                format!("default {DEFAULT_OPERATOR_ASK_TIMEOUT_SECONDS}"),
            ),
            (
                "timeout cap",
                format!("at most {MAX_OPERATOR_ASK_TIMEOUT_SECONDS}"),
            ),
            ("timeout fallback", "RETURN".to_string()),
            ("assumption recording", "assumed X because Y".to_string()),
        ]),
        (FABRO_SESSION_SEARCH_TOOL_NAME, vec![
            ("query", "a blank query is refused".to_string()),
            (
                "default page",
                format!("default {DEFAULT_SESSION_SEARCH_LIMIT}"),
            ),
            ("page cap", format!("at most {MAX_SESSION_SEARCH_LIMIT}")),
            ("clamped", "clamped".to_string()),
        ]),
        (FABRO_SESSION_READ_TOOL_NAME, vec![
            ("default budget", format!("default {DEFAULT_MAX_TOKENS}")),
            (
                "budget window",
                format!("{MIN_MAX_TOKENS} to {MAX_MAX_TOKENS}"),
            ),
            ("clamped", "clamped".to_string()),
        ]),
        (FABRO_RUN_FILES_TOOL_NAME, vec![
            ("run_id", "required".to_string()),
            ("depth", format!("1 to {RUN_FILES_MAX_DEPTH}")),
            ("default depth", "default 1".to_string()),
            ("clamped", "clamped".to_string()),
        ]),
        (FABRO_RUN_FILE_TOOL_NAME, vec![
            (
                "size cap",
                format!("{} KiB", RUN_FILE_READ_MAX_BYTES / 1024),
            ),
            ("size refusal", "refuses instead of truncating".to_string()),
            ("encoding", "UTF-8".to_string()),
            ("sensitive paths", "sensitive paths".to_string()),
            ("blank path", "a blank path is refused".to_string()),
        ]),
        (FABRO_BLOB_TOOL_NAME, vec![
            ("default page", format!("default {DEFAULT_PAGE_LINES}")),
            ("page cap", format!("at most {MAX_PAGE_LINES}")),
            ("page bytes", format!("{} KiB", PAGE_MAX_BYTES / 1024)),
            ("clamped", "clamped".to_string()),
        ]),
    ]
}

/// Phrases that read as inviting a violation of the bound beside them.
const FORBIDDEN: &[(&str, &str)] = &[
    (FABRO_RUN_SET_TITLE_TOOL_NAME, "sentences"),
    (FABRO_RUN_SET_TITLE_TOOL_NAME, "few words"),
];

#[test]
fn every_catalog_tool_description_states_its_limits() {
    let definitions = crate::tool_definitions();
    let catalog: Vec<&str> = definitions
        .iter()
        .map(|definition| definition.name)
        .collect();
    let pins = pins();

    let pinned: Vec<&str> = pins.iter().map(|(name, _)| *name).collect();
    let unpinned: Vec<&str> = catalog
        .iter()
        .copied()
        .filter(|name| !pinned.contains(name))
        .collect();
    assert!(
        unpinned.is_empty(),
        "catalog tools without a description pin: {unpinned:?}"
    );

    let unknown: Vec<&str> = pinned
        .iter()
        .copied()
        .filter(|name| !catalog.contains(name))
        .collect();
    assert!(
        unknown.is_empty(),
        "pin rows naming no catalog tool: {unknown:?}"
    );

    let definition_of = |name: &str| {
        definitions
            .iter()
            .find(|definition| definition.name == name)
            .expect("the catalog membership is asserted above")
    };

    let mut failures = Vec::new();
    for (name, fragments) in &pins {
        assert!(
            !fragments.is_empty(),
            "{name}: a pin row carries at least one fragment"
        );
        let prose = definition_of(name).description.replace('`', "");
        for (limit, fragment) in fragments {
            if !prose.contains(fragment.as_str()) {
                failures.push(format!("{name}: {limit} — missing {fragment:?}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "descriptions that do not state a limit they enforce:\n{}",
        failures.join("\n")
    );

    for (name, phrase) in FORBIDDEN {
        let description = definition_of(name).description;
        assert!(
            !description.to_lowercase().contains(phrase),
            "{name}: the description invites a violation — {phrase:?} in {description:?}"
        );
    }
}
