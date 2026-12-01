//! The merger's session pull request resolve push door
//! (`fabro_pr_push_resolution`, denkhaus/work#1869).
//!
//! The agent-tool twin of `POST /pull-requests/{id}/resolution`: after
//! the LABEL merge door declined a session pull request with
//! `merge_conflict`, the resolve pass commits its resolution on the pull
//! request's head branch in its own checkout and names the commit here.
//! The server transfers the commit's objects itself and pushes the
//! head branch with its own credentials. The door serves only OPEN pull
//! requests carrying the `merge:enabled` label, refuses a head branch
//! equal to the base (line) branch or under `fabro/run/` (the run
//! door's namespace), refuses non-fast-forward pushes, and lands a
//! `run.branch_pushed` audit record in the calling run's stream per
//! push.
//!
//! The capability is the operator decision of 2026-12-01 (the resolve
//! agent MAY resolve conflicts on session pull request branches and
//! merge them) — the ADR-0019 gate this door would otherwise trip.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;

use super::common::{FabroToolBackend, ToolError, ToolResult};

/// The resolve push: the session pull request whose head branch
/// receives the resolution, the repository it lives in, and the
/// resolution commit itself.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabroPrPushResolutionParams {
    /// The pull request's opaque provider-stable id (GitHub spells it
    /// the number) — the conflict packet's pull request, the one whose
    /// label-door merge was declined. It must be open and carry the
    /// `merge:enabled` label; the branch is the forge's to name, there
    /// is no branch parameter to pass.
    pub pull_request: String,
    /// The repository the pull request lives in (`owner/name`).
    pub repo:         String,
    /// The resolution commit's sha, as committed on the pull request's
    /// head branch in THIS checkout (a short or full sha the checkout
    /// resolves). The commit must sit on the checkout's branch for the
    /// head branch — resolve first, then name the commit.
    pub commit:       String,
}

/// A validated push: a PRESENT pull request id, repository and commit
/// (blank values are refused — both twins refuse the same argv).
#[derive(Debug, PartialEq, Eq)]
pub struct ValidatedPrPushResolution {
    pub pull_request: String,
    pub repo:         String,
    pub commit:       String,
}

impl TryFrom<FabroPrPushResolutionParams> for ValidatedPrPushResolution {
    type Error = ToolError;

    fn try_from(params: FabroPrPushResolutionParams) -> Result<Self, Self::Error> {
        let pull_request = params.pull_request.trim();
        if pull_request.is_empty() {
            return Err(ToolError::message(
                "pull_request must not be blank; pass the id of the session pull request whose \
                 head branch the resolution lands on",
            ));
        }
        let repo = params.repo.trim();
        if repo.is_empty() {
            return Err(ToolError::message(
                "repo must not be blank; pass the repository the pull request lives in \
                 (owner/name)",
            ));
        }
        let commit = params.commit.trim().to_string();
        if commit.is_empty() {
            return Err(ToolError::message(
                "commit must not be blank; pass the resolution commit's sha as committed on the \
                 pull request's head branch in this checkout",
            ));
        }
        Ok(Self {
            pull_request: pull_request.to_string(),
            repo: repo.to_string(),
            commit,
        })
    }
}

/// The push result as the pass reads it.
#[derive(Debug, serde::Serialize)]
pub struct PrPushResolutionResult {
    /// The pull request whose head branch now carries the resolution.
    pub pull_request: String,
    /// True when the branch head on the forge is the resolution commit
    /// (this call pushed it, or an earlier call already did — the door
    /// is idempotent).
    pub pushed:       bool,
    /// The head branch the door pushed.
    pub branch:       String,
    /// The resolution commit the branch now names.
    pub head_sha:     String,
}

/// Push the resolution through the backend (the tool twin of
/// `POST /pull-requests/{id}/resolution`).
pub async fn pr_push_resolution(
    backend: Arc<dyn FabroToolBackend>,
    params: ValidatedPrPushResolution,
) -> ToolResult<PrPushResolutionResult> {
    let pushed = backend
        .push_pull_request_resolution(&params.pull_request, &params.repo, &params.commit)
        .await
        .map_err(|err| ToolError::from_anyhow(&err))?;
    Ok(pushed)
}

/// The one-line rendering: what landed, where.
pub fn pr_push_resolution_text(result: &PrPushResolutionResult) -> String {
    format!(
        "pull request {} resolution {} on {} — pushed",
        result.pull_request, result.head_sha, result.branch
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pull_request: &str, repo: &str, commit: &str) -> FabroPrPushResolutionParams {
        FabroPrPushResolutionParams {
            pull_request: pull_request.to_string(),
            repo:         repo.to_string(),
            commit:       commit.to_string(),
        }
    }

    #[test]
    fn a_blank_pull_request_refuses_teaching_the_target() {
        let error = ValidatedPrPushResolution::try_from(params("  ", "denkhaus/fabro", "abc123"))
            .expect_err("a blank pull request must fail");
        assert!(
            error.to_string().contains("session pull request"),
            "the refusal teaches the target: {error}"
        );
    }

    #[test]
    fn a_blank_repo_refuses_teaching_the_shape() {
        let error = ValidatedPrPushResolution::try_from(params("777", " ", "abc123"))
            .expect_err("a blank repo must fail");
        assert!(
            error.to_string().contains("owner/name"),
            "the refusal teaches the repo: {error}"
        );
    }

    #[test]
    fn a_blank_commit_refuses_teaching_the_sha() {
        let error = ValidatedPrPushResolution::try_from(params("777", "denkhaus/fabro", "  "))
            .expect_err("a blank commit must fail");
        assert!(
            error.to_string().contains("resolution commit"),
            "the refusal teaches the commit: {error}"
        );
    }

    #[test]
    fn a_valid_triple_trims_every_value() {
        let validated =
            ValidatedPrPushResolution::try_from(params(" 777 ", " denkhaus/fabro ", " abc123 "))
                .expect("a valid triple passes");
        assert_eq!(validated.pull_request, "777");
        assert_eq!(validated.repo, "denkhaus/fabro");
        assert_eq!(validated.commit, "abc123");
    }

    #[test]
    fn the_text_renderer_names_pull_request_sha_and_branch() {
        let text = pr_push_resolution_text(&PrPushResolutionResult {
            pull_request: "777".to_string(),
            pushed:       true,
            branch:       "fix/session-branch".to_string(),
            head_sha:     "f32050d6f".to_string(),
        });
        assert_eq!(
            text,
            "pull request 777 resolution f32050d6f on fix/session-branch — pushed"
        );
    }
}
