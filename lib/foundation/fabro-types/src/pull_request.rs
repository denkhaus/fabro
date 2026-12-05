use chrono::{DateTime, Utc};
use serde::de::Error as DeError;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::id::ulid_id;

ulid_id!(PullRequestCreationId);

/// Durable status for an explicitly requested pull request creation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PullRequestCreationStatus {
    Pending,
    Succeeded,
    Failed,
}

/// Latest explicit pull request creation requested for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestCreation {
    pub id:           PullRequestCreationId,
    pub status:       PullRequestCreationStatus,
    pub model:        String,
    pub force:        bool,
    pub requested_at: DateTime<Utc>,
    pub updated_at:   DateTime<Utc>,
    /// Copy of the run's pull request link so that polling the creation
    /// resource alone is enough to learn the outcome. Always equal to the
    /// run's `pull_request` when the status is `Succeeded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error:        Option<String>,
}

impl PullRequestCreation {
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.status == PullRequestCreationStatus::Pending
    }

    pub fn succeed(&mut self, pull_request: PullRequestLink, ts: DateTime<Utc>) {
        self.status = PullRequestCreationStatus::Succeeded;
        self.updated_at = ts;
        self.pull_request = Some(pull_request);
        self.error = None;
    }

    pub fn fail(&mut self, error: String, ts: DateTime<Utc>) {
        self.status = PullRequestCreationStatus::Failed;
        self.updated_at = ts;
        self.error = Some(error);
    }
}

/// Durable record of the engine's auto-merge enable attempt for a run's
/// pull request (fabro-b4ed).
///
/// GitHub only accepts `enablePullRequestAutoMerge` on a protected base
/// branch. On an unprotected base the mutation fails ("Protected branch
/// rules not configured" / "Pull request is in clean status") and nothing
/// will ever merge the PR automatically — a stuck-gate signal the merged
/// wait must classify instead of treating the PR as young forever.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestAutoMergeState {
    pub status: PullRequestAutoMergeStatus,
    /// GitHub's error message when enabling failed. Absent when auto-merge
    /// was enabled successfully.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error:  Option<String>,
}

/// Outcome of the engine's auto-merge enable attempt (fabro-b4ed).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PullRequestAutoMergeStatus {
    /// Auto-merge was enabled; GitHub owns the merge from here.
    Enabled,
    /// Enable failed on an unprotected base: no protection rules means no
    /// auto-merge path — the PR can only be merged manually.
    UnprotectedBase,
    /// Enable failed for another reason (transport, permissions, ...).
    Failed,
}

/// The pull request's outcome as the platform recorded it
/// (denkhaus/work#1173): `Merged` is written by the merge door (and the
/// merged-wait's observation of an external merge), `Closed` by the close
/// door (and a closed-unmerged wait observation). Absent means the
/// platform has not observed a terminal outcome — the link is young or
/// its outcome is simply unknown to Fabro.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Merged,
    Closed,
}

/// Minimal GitHub pull request reference stored on a workflow run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestLink {
    pub owner:            String,
    pub repo:             String,
    pub number:           u64,
    /// The PR's recorded outcome (denkhaus/work#1173): absent until a
    /// writer observed it. Serialized only when present (the manual
    /// Serialize impl), so stored links predate the field without a
    /// migration.
    pub state:            Option<PullRequestState>,
    /// The PR's merge commit SHA once a writer observed the merge
    /// (denkhaus/work#1933): the run-files fallback door resolves a
    /// deleted branch through the merge commit's second parent — the
    /// branch tip — so the terminal run's committed work stays readable.
    /// Serialized only when present, so stored links predate the field
    /// without a migration.
    pub merge_commit_sha: Option<String>,
}

impl PullRequestLink {
    #[must_use]
    pub fn html_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner, self.repo, self.number
        )
    }

    pub fn from_github_url(url: &str) -> Result<Self, String> {
        github_pull_request_link_from_url(url)
    }
}

impl Serialize for PullRequestLink {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut serializer_state = serializer.serialize_struct("PullRequestLink", 6)?;
        serializer_state.serialize_field("owner", &self.owner)?;
        serializer_state.serialize_field("repo", &self.repo)?;
        serializer_state.serialize_field("number", &self.number)?;
        serializer_state.serialize_field("html_url", &self.html_url())?;
        if let Some(pr_state) = self.state {
            serializer_state.serialize_field("state", &pr_state)?;
        }
        if let Some(merge_commit_sha) = &self.merge_commit_sha {
            serializer_state.serialize_field("merge_commit_sha", merge_commit_sha)?;
        }
        serializer_state.end()
    }
}

impl<'de> Deserialize<'de> for PullRequestLink {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            #[serde(default)]
            html_url:         Option<String>,
            #[serde(default)]
            owner:            Option<String>,
            #[serde(default)]
            repo:             Option<String>,
            #[serde(default)]
            number:           Option<u64>,
            #[serde(default)]
            state:            Option<PullRequestState>,
            #[serde(default)]
            merge_commit_sha: Option<String>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let (Some(owner), Some(repo), Some(number)) = (wire.owner, wire.repo, wire.number) else {
            return Err(D::Error::custom("missing pull request owner/repo/number"));
        };
        // The stored SHA is canonical: validated and lowercased, the form
        // every later git resolution accepts without a second pass.
        let merge_commit_sha = wire
            .merge_commit_sha
            .map(|sha| {
                crate::normalize_git_commit_sha(&sha).ok_or_else(|| {
                    D::Error::custom("pull request merge_commit_sha must be a full hex git SHA")
                })
            })
            .transpose()?;
        let link = Self {
            owner,
            repo,
            number,
            state: wire.state,
            merge_commit_sha,
        };

        if let Some(html_url) = wire.html_url {
            let url_link =
                github_pull_request_link_from_url(&html_url).map_err(D::Error::custom)?;
            // Compare coordinates only: a recorded outcome (`state`,
            // denkhaus/work#1173) never contradicts the URL.
            if (&url_link.owner, &url_link.repo, url_link.number)
                != (&link.owner, &link.repo, link.number)
            {
                return Err(D::Error::custom(
                    "pull request html_url does not match owner/repo/number",
                ));
            }
        }

        Ok(link)
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "Pull request links are public github.com URLs stored for display and coordinate inference."
)]
fn github_pull_request_link_from_url(raw_url: &str) -> Result<PullRequestLink, String> {
    let parsed =
        url::Url::parse(raw_url).map_err(|err| format!("Invalid pull request URL: {err}"))?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("github.com") {
        return Err(
            "Pull request link must be a GitHub pull request URL like https://github.com/owner/repo/pull/123."
                .to_string(),
        );
    }
    let segments = parsed
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let [owner, repo, "pull", number] = segments.as_slice() else {
        return Err(
            "Pull request link must use https://github.com/owner/repo/pull/123.".to_string(),
        );
    };
    let number = number
        .parse()
        .map_err(|_| "Pull request URL number must be an unsigned integer.".to_string())?;
    Ok(PullRequestLink {
        owner: (*owner).to_string(),
        repo: (*repo).to_string(),
        number,
        state: None,
        merge_commit_sha: None,
    })
}

/// Stored pull request link plus optional live GitHub details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub link:    PullRequestLink,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<PullRequestDetails>,
}

/// Response metadata for `GET /runs/{id}/pull_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestMeta {
    pub details_status:             PullRequestDetailsStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details_unavailable_reason: Option<PullRequestDetailsUnavailableReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestResponse {
    pub data: PullRequest,
    pub meta: PullRequestMeta,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PullRequestDetailsStatus {
    Available,
    Unavailable,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PullRequestDetailsUnavailableReason {
    IntegrationUnavailable,
    NotFound,
    FetchFailed,
}

/// GitHub user summary for a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestUser {
    pub login: String,
}

/// Git reference summary for a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
}

/// Fields mirrored directly from GitHub's pull request REST payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestGithubDetail {
    pub number:           u64,
    pub title:            String,
    pub body:             Option<String>,
    pub state:            String,
    pub draft:            bool,
    #[serde(default)]
    pub merged:           bool,
    #[serde(default)]
    pub merged_at:        Option<String>,
    pub mergeable:        Option<bool>,
    /// Raw GitHub `mergeable_state` (`clean`, `dirty`, `blocked`,
    /// `unknown`, ...). `None` or `unknown` means GitHub is still
    /// computing mergeability — callers must not treat that as a
    /// gate-failure signal.
    #[serde(default)]
    pub mergeable_state:  Option<String>,
    /// The PR's merge commit SHA once GitHub merged it; absent while the
    /// PR is open (work#1933: the files-fallback door resolves a deleted
    /// branch through the merge commit's second parent).
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    pub additions:        u64,
    pub deletions:        u64,
    pub changed_files:    u64,
    pub html_url:         String,
    pub user:             PullRequestUser,
    pub head:             PullRequestRef,
    pub base:             PullRequestRef,
    pub created_at:       String,
    pub updated_at:       String,
}

/// Live GitHub pull request fields returned only after a successful GitHub API
/// fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestDetails {
    pub title:         String,
    pub body:          Option<String>,
    pub state:         String,
    pub draft:         bool,
    pub merged:        bool,
    pub merged_at:     Option<String>,
    pub mergeable:     Option<bool>,
    pub additions:     u64,
    pub deletions:     u64,
    pub changed_files: u64,
    pub author:        PullRequestUser,
    pub head_branch:   String,
    pub base_branch:   String,
    pub timestamps:    PullRequestTimestamps,
}

impl From<PullRequestGithubDetail> for PullRequestDetails {
    fn from(detail: PullRequestGithubDetail) -> Self {
        Self {
            title:         detail.title,
            body:          detail.body,
            state:         detail.state,
            draft:         detail.draft,
            merged:        detail.merged,
            merged_at:     detail.merged_at,
            mergeable:     detail.mergeable,
            additions:     detail.additions,
            deletions:     detail.deletions,
            changed_files: detail.changed_files,
            author:        detail.user,
            head_branch:   detail.head.ref_name,
            base_branch:   detail.base.ref_name,
            timestamps:    PullRequestTimestamps {
                created_at: detail.created_at,
                updated_at: detail.updated_at,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestTimestamps {
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub name:       String,
    pub status:     CheckRunStatus,
    pub conclusion: Option<String>,
    pub html_url:   Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckRunStatus {
    Queued,
    InProgress,
    Completed,
    Unknown,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn pull_request_link_serializes_computed_html_url() {
        let link = PullRequestLink {
            owner:            "fabro-sh".to_string(),
            repo:             "fabro".to_string(),
            number:           270,
            state:            None,
            merge_commit_sha: None,
        };

        assert_eq!(
            serde_json::to_value(link).unwrap(),
            json!({
                "owner": "fabro-sh",
                "repo": "fabro",
                "number": 270,
                "html_url": "https://github.com/fabro-sh/fabro/pull/270"
            })
        );
    }

    #[test]
    fn pull_request_link_state_round_trips_when_present_and_absent() {
        let merged = PullRequestLink {
            owner:            "fabro-sh".to_string(),
            repo:             "fabro".to_string(),
            number:           270,
            state:            Some(PullRequestState::Merged),
            merge_commit_sha: None,
        };
        let value = serde_json::to_value(&merged).unwrap();
        assert_eq!(value["state"], json!("merged"));
        let round_trip: PullRequestLink = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, merged);

        // Pre-#1173 links carry no state and still deserialize to None.
        let stateless = json!({
            "owner": "fabro-sh",
            "repo": "fabro",
            "number": 270,
            "html_url": "https://github.com/fabro-sh/fabro/pull/270"
        });
        assert_eq!(
            serde_json::from_value::<PullRequestLink>(stateless)
                .unwrap()
                .state,
            None
        );
    }

    #[test]
    fn pull_request_link_merge_commit_sha_round_trips_and_serializes_only_when_present() {
        let merged = PullRequestLink {
            owner:            "fabro-sh".to_string(),
            repo:             "fabro".to_string(),
            number:           270,
            state:            Some(PullRequestState::Merged),
            merge_commit_sha: Some("1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".to_string()),
        };
        let value = serde_json::to_value(&merged).unwrap();
        assert_eq!(
            value["merge_commit_sha"],
            json!("1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b")
        );
        let round_trip: PullRequestLink = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, merged);

        // Links without an observed merge carry no sha on the wire
        // (the field is absent, not null).
        let shaless = PullRequestLink {
            owner:            "fabro-sh".to_string(),
            repo:             "fabro".to_string(),
            number:           270,
            state:            None,
            merge_commit_sha: None,
        };
        let value = serde_json::to_value(&shaless).unwrap();
        assert!(value.get("merge_commit_sha").is_none());
        assert_eq!(
            serde_json::from_value::<PullRequestLink>(value).unwrap(),
            shaless
        );
    }

    #[test]
    fn pull_request_link_rejects_a_non_sha_merge_commit_sha() {
        let value = json!({
            "owner": "fabro-sh",
            "repo": "fabro",
            "number": 270,
            "merge_commit_sha": "not-a-sha"
        });
        assert!(serde_json::from_value::<PullRequestLink>(value).is_err());
    }

    #[test]
    fn pull_request_link_rejects_an_unknown_state() {
        let value = json!({
            "owner": "fabro-sh",
            "repo": "fabro",
            "number": 270,
            "state": "reopened"
        });
        assert!(serde_json::from_value::<PullRequestLink>(value).is_err());
    }

    #[test]
    fn pull_request_link_rejects_extra_legacy_record_fields() {
        let result = serde_json::from_value::<PullRequestLink>(json!({
            "provider": "github",
            "html_url": "https://github.com/fabro-sh/fabro/pull/270",
            "number": 270,
            "owner": "fabro-sh",
            "repo": "fabro",
            "title": "ignored live metadata"
        }));

        assert!(result.is_err());
    }
}
