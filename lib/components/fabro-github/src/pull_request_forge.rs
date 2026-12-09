//! The GitHub adapter for the forge pull-request port (ADR-0040's label
//! door, work#1205).
//!
//! Like the tracker adapter beside it, this maps the forge-agnostic port
//! onto one forge: pull requests are GitHub pull requests, the opaque
//! `id` is the pull-request number spelled as a string, labels ride the
//! issues endpoint (the pulls endpoint does not carry them), and merges
//! go through the pulls endpoint with GitHub's merge vocabulary. A
//! Forgejo adapter can implement the same port beside this one; the
//! port, the server handler, and the merger workflow change nothing.
//!
//! The adapter OWNS its credentials and HTTP client (the port object is
//! `Send + Sync + 'static` behind an `Arc`); each call binds a borrowed
//! [`GitHubContext`] over them.

use async_trait::async_trait;
use fabro_types::settings::run::MergeStrategy;
use fabro_work::{
    ForgeMergeMethod, ForgePullRequest, ForgePullRequestDetail, ForgePullRequestError,
    PullRequestForge,
};

use crate::{GitHubContext, GitHubCredentials, ListedPullRequest, PullRequestApiError};

/// The label door over GitHub, owning the server-resolved credentials
/// and HTTP client.
pub struct GitHubPullRequestForge {
    creds:       GitHubCredentials,
    base_url:    String,
    http_client: fabro_http::HttpClient,
}

impl GitHubPullRequestForge {
    #[must_use]
    pub fn new(
        creds: GitHubCredentials,
        base_url: impl Into<String>,
        http_client: fabro_http::HttpClient,
    ) -> Self {
        Self {
            creds,
            base_url: base_url.into(),
            http_client,
        }
    }

    fn context(&self) -> GitHubContext<'_> {
        GitHubContext::with_http_client(&self.creds, &self.base_url, self.http_client.clone())
    }
}

fn split_repo(repo: &str) -> Result<(&str, &str), ForgePullRequestError> {
    repo.split_once('/')
        .filter(|(owner, name)| {
            !owner.is_empty() && !name.is_empty() && !owner.contains('/') && !name.contains('/')
        })
        .ok_or_else(|| {
            ForgePullRequestError::Failed(format!(
                "repo must be owner/name (for example denkhaus/fabro), got '{repo}'"
            ))
        })
}

fn parse_id(id: &str) -> Result<u64, ForgePullRequestError> {
    id.parse::<u64>().map_err(|_| {
        ForgePullRequestError::Failed(format!(
            "pull request id '{id}' is not a GitHub pull-request number"
        ))
    })
}

fn listed_into_port(item: ListedPullRequest) -> ForgePullRequest {
    ForgePullRequest {
        id:          item.number.to_string(),
        title:       item.title,
        state:       item.state,
        url:         item.html_url,
        labels:      item.labels,
        head_branch: item.head_branch,
        body:        item.body,
    }
}

fn map_merge_method(method: ForgeMergeMethod) -> MergeStrategy {
    match method {
        ForgeMergeMethod::Merge => MergeStrategy::Merge,
        ForgeMergeMethod::Squash => MergeStrategy::Squash,
        ForgeMergeMethod::Rebase => MergeStrategy::Rebase,
    }
}

/// Merge through the pulls API, resolving the merge-in-progress race
/// (work#1368): GitHub answers 405 "Merge already in progress" while a
/// merge — ours or an overlapping one — is landing, and the landed
/// state follows seconds later. The port counts an already-merged pull
/// request as a SUCCESS (the trait's `merge_pull_request` contract), so
/// the adapter re-reads the pull request once and lets the landed state
/// answer. Every other refusal stays the error it was.
async fn merge_pull_request_resolving_race(
    client: &impl crate::HttpClient,
    ctx: &GitHubContext<'_>,
    owner: &str,
    repository: &str,
    number: u64,
    method: MergeStrategy,
) -> Result<(), ForgePullRequestError> {
    match crate::merge_pull_request_with_client(client, ctx, owner, repository, number, method)
        .await
    {
        // The port's merge contract discards the merge commit's SHA —
        // the tracker merge path has no files-fallback reader.
        Ok(_) => Ok(()),
        Err(crate::PullRequestApiError::NotFound { .. }) => Err(ForgePullRequestError::NotFound),
        Err(err) => {
            if merge_in_progress_race(&err).is_some() {
                // One re-read decides: a landed merge is success (the
                // port contract), an unlanded one keeps the original
                // refusal — as `Failed`, never as a conflict: the merge
                // is landing, nothing for the resolve pass to resolve.
                // A failed re-read never upgrades the error — the
                // original 405 stays the answer.
                if let Ok(detail) =
                    crate::get_pull_request_with_client(client, ctx, owner, repository, number)
                        .await
                {
                    if detail.merged {
                        return Ok(());
                    }
                }
                return Err(ForgePullRequestError::Failed(err.to_string()));
            }
            Err(mapped_merge_refusal(&err))
        }
    }
}

/// The typed merge refusal (denkhaus/work#1869): a conflict keeps its
/// typed meaning across the port — the merger's label arm routes a
/// session pull request to the resolve pass on exactly this variant,
/// never on prose. Every other refusal stays `Failed`.
fn mapped_merge_refusal(err: &PullRequestApiError) -> ForgePullRequestError {
    match err {
        PullRequestApiError::Conflict { .. } => ForgePullRequestError::Conflict(err.to_string()),
        PullRequestApiError::NotFound { .. } => ForgePullRequestError::NotFound,
        other @ PullRequestApiError::Other(_) => ForgePullRequestError::Failed(other.to_string()),
    }
}

/// The 405 "Merge already in progress" race and nothing else: a real
/// conflict (405-not-mergeable, 409) must keep its typed meaning — the
/// merger parks on it (fabro #1117).
fn merge_in_progress_race(err: &crate::PullRequestApiError) -> Option<u64> {
    match err {
        crate::PullRequestApiError::Conflict {
            number,
            status: 405,
            body,
        } if body.contains("Merge already in progress") => Some(*number),
        _ => None,
    }
}

#[async_trait]
impl PullRequestForge for GitHubPullRequestForge {
    async fn list_pull_requests(
        &self,
        repo: &str,
        state: &str,
        label: Option<&str>,
    ) -> Result<Vec<ForgePullRequest>, ForgePullRequestError> {
        let (owner, repository) = split_repo(repo)?;
        crate::list_pull_requests(&self.context(), owner, repository, state, label)
            .await
            .map(|listing| listing.into_iter().map(listed_into_port).collect())
            .map_err(|err| ForgePullRequestError::Failed(err.to_string()))
    }

    async fn merge_pull_request(
        &self,
        repo: &str,
        id: &str,
        method: ForgeMergeMethod,
    ) -> Result<(), ForgePullRequestError> {
        let (owner, repository) = split_repo(repo)?;
        let number = parse_id(id)?;
        let ctx = self.context();
        let client = ctx
            .http_client()
            .map_err(|err| ForgePullRequestError::Failed(err.to_string()))?;
        merge_pull_request_resolving_race(
            &client,
            &ctx,
            owner,
            repository,
            number,
            map_merge_method(method),
        )
        .await
    }

    async fn pull_request_detail(
        &self,
        repo: &str,
        id: &str,
    ) -> Result<ForgePullRequestDetail, ForgePullRequestError> {
        let (owner, repository) = split_repo(repo)?;
        let number = parse_id(id)?;
        let ctx = self.context();
        let detail = crate::get_pull_request(&ctx, owner, repository, number)
            .await
            .map_err(|err| mapped_merge_refusal(&err))?;
        Ok(ForgePullRequestDetail {
            head:   detail.head.ref_name,
            base:   detail.base.ref_name,
            state:  detail.state,
            merged: detail.merged,
        })
    }
}

#[cfg(test)]
mod merge_race_tests {
    use fabro_types::settings::run::MergeStrategy;
    use fabro_work::ForgePullRequestError;

    use super::merge_pull_request_resolving_race;
    use crate::tests_mock::MockHttpClient;
    use crate::{GitHubContext, GitHubCredentials, HttpMethod};

    async fn merge_with(mock: &MockHttpClient) -> Result<(), ForgePullRequestError> {
        let creds = GitHubCredentials::Pat("test-token".to_string());
        let ctx = GitHubContext::new(&creds, "https://api.github.com");
        merge_pull_request_resolving_race(
            mock,
            &ctx,
            "denkhaus",
            "fabro",
            565,
            MergeStrategy::Merge,
        )
        .await
    }

    #[tokio::test]
    async fn a_merge_in_progress_race_lands_as_success() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Put,
                "/pulls/565/merge",
                405,
                r#"{"message":"Merge already in progress"}"#,
            )
            .on(
                HttpMethod::Get,
                "/pulls/565",
                200,
                r#"{"number":565,"state":"closed","draft":false,"merged":true,"title":"landed","body":null,"additions":1,"deletions":1,"changed_files":1,"html_url":"https://github.com/denkhaus/fabro/pull/565","user":{"login":"fabro-the-factory[bot]"},"head":{"ref":"feat/x"},"base":{"ref":"denkhaus"},"created_at":"2026-11-16T10:00:00Z","updated_at":"2026-11-16T11:00:00Z"}"#,
            );
        merge_with(&mock)
            .await
            .expect("a landed merge answers success (work#1368: PR #565)");
    }

    #[tokio::test]
    async fn a_real_conflict_keeps_its_typed_signal_without_a_reread() {
        let mock = MockHttpClient::new().on(
            HttpMethod::Put,
            "/pulls/565/merge",
            405,
            r#"{"message":"Pull Request is not mergeable"}"#,
        );
        let err = merge_with(&mock).await.expect_err("a real conflict fails");
        assert!(
            matches!(err, ForgePullRequestError::Conflict(ref detail) if detail.contains("not mergeable")),
            "the conflict crosses the port typed (denkhaus/work#1869): {err:?}"
        );
        assert_eq!(mock.request_count(), 1, "no re-read for a real conflict");
    }

    #[tokio::test]
    async fn an_unlanded_race_stays_failed() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Put,
                "/pulls/565/merge",
                405,
                r#"{"message":"Merge already in progress"}"#,
            )
            .on(
                HttpMethod::Get,
                "/pulls/565",
                200,
                r#"{"number":565,"state":"open","draft":false,"merged":false,"title":"still open","body":null,"additions":1,"deletions":1,"changed_files":1,"html_url":"https://github.com/denkhaus/fabro/pull/565","user":{"login":"fabro-the-factory[bot]"},"head":{"ref":"feat/x"},"base":{"ref":"denkhaus"},"created_at":"2026-11-16T10:00:00Z","updated_at":"2026-11-16T11:00:00Z"}"#,
            );
        let err = merge_with(&mock).await.expect_err("an unlanded race fails");
        assert!(
            matches!(err, ForgePullRequestError::Failed(ref detail) if detail.contains("Merge already in progress"))
        );
    }
}

#[cfg(test)]
mod listing_tests {
    use crate::tests_mock::MockHttpClient;
    use crate::{GitHubCredentials, HttpMethod};

    const ISSUE: &str = r#"{"number":777,"title":"session work","state":"open","html_url":"https://github.com/denkhaus/fabro/pull/777","labels":[{"name":"merge:enabled"}],"pull_request":{"url":"https://api.github.com/repos/denkhaus/fabro/pulls/777"}}"#;
    const PULL: &str = r#"{"number":777,"head":{"ref":"fix/1869-session-branch"}}"#;

    /// The listing names the head branch (denkhaus/work#1869): the
    /// issues page admits the pull request, the pulls page joins the
    /// branch by number.
    #[tokio::test]
    async fn the_listing_joins_the_head_branch_by_number() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/issues?state=open&per_page=100&labels=merge%3Aenabled",
                200,
                &format!("[{ISSUE}]"),
            )
            .on(
                HttpMethod::Get,
                "/pulls?state=open&per_page=100",
                200,
                &format!("[{PULL}]"),
            );
        let creds = GitHubCredentials::Pat("test-token".to_string());
        let ctx = crate::GitHubContext::new(&creds, "https://api.github.com");
        let client = mock;
        let listed = crate::list_pull_requests_with_client(
            &client,
            &ctx,
            "denkhaus",
            "fabro",
            "open",
            Some("merge:enabled"),
        )
        .await
        .expect("the listing reads");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].head_branch.as_deref(),
            Some("fix/1869-session-branch")
        );
        assert_eq!(client.request_count(), 2, "issues page + pulls page");
    }

    /// A failed pulls read is not a failed listing: the entry lists
    /// without its branch — the merge door's conflict still names the PR.
    #[tokio::test]
    async fn a_failed_pulls_read_lists_the_entry_without_a_branch() {
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/issues?state=open&per_page=100",
                200,
                &format!("[{ISSUE}]"),
            )
            .on(
                HttpMethod::Get,
                "/pulls?state=open&per_page=100",
                500,
                r#"{"message":"boom"}"#,
            );
        let creds = GitHubCredentials::Pat("test-token".to_string());
        let ctx = crate::GitHubContext::new(&creds, "https://api.github.com");
        let listed =
            crate::list_pull_requests_with_client(&mock, &ctx, "denkhaus", "fabro", "open", None)
                .await
                .expect("the listing reads");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].head_branch, None);
    }

    /// The listing carries the body beside the title (denkhaus/work#1957):
    /// the merger's session arm parses the goal convention from title and
    /// body to close goal-named items at the merge; a PR without a body
    /// lists `None` (the issues endpoint omits the field, not the value).
    #[tokio::test]
    async fn the_listing_carries_the_body_beside_the_title() {
        let with_body = ISSUE.replace(
            "\"title\":\"session work\",",
            "\"title\":\"session work\",\"body\":\"Work denkhaus/work#1957: the session arm closes the named item.\",",
        );
        let without_body = ISSUE.replace("\"number\":777,", "\"number\":778,");
        let mock = MockHttpClient::new()
            .on(
                HttpMethod::Get,
                "/issues?state=open&per_page=100",
                200,
                &format!("[{with_body},{without_body}]"),
            )
            .on(
                HttpMethod::Get,
                "/pulls?state=open&per_page=100",
                500,
                r#"{"message":"boom"}"#,
            );
        let creds = GitHubCredentials::Pat("test-token".to_string());
        let ctx = crate::GitHubContext::new(&creds, "https://api.github.com");
        let listed =
            crate::list_pull_requests_with_client(&mock, &ctx, "denkhaus", "fabro", "open", None)
                .await
                .expect("the listing reads");
        assert_eq!(listed.len(), 2);
        assert_eq!(
            listed[0].body.as_deref(),
            Some("Work denkhaus/work#1957: the session arm closes the named item.")
        );
        assert_eq!(listed[1].body, None);
    }
}
