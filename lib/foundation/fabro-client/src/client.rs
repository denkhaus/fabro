use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use anyhow::{Context as _, Result, anyhow, bail};
use bytes::Bytes;
use fabro_api::types;
use fabro_api::types::RunControlAcknowledgement;
use fabro_http::header::{ACCEPT, AUTHORIZATION, RANGE};
use fabro_types::settings::run::MergeStrategy;
use fabro_types::{
    BlobHash, Model, ModelTestMode, PairId, PairMessageRecord, PairMessageRequest, PairRecord,
    PairStartRequest, PairTranscriptResponse, PullRequestState, Run, RunId, RunPairStatusResponse,
    RunProjection, RunSessionMetadata, RunStreamItem, SessionEvent, SessionId, StageId,
    WorkflowVersion, WorkflowVersionId,
};
use fabro_util::exit::{ErrorExt, ExitClass};
use futures::future::BoxFuture;
use futures::{Stream, StreamExt};
use lithos_llm::catalog::ProviderId;
use lithos_llm::types::ReasoningEffort;
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time;

use crate::credential::Credential;
use crate::error::{
    ApiError, ApiFailure, api_failure_for, classify_api_error, classify_http_response,
    convert_type, is_not_found_error, raw_response_failure_error, supervisor_read_cap,
};
use crate::session::OAuthSession;
use crate::target::ServerTarget;
use crate::{AuthEntry, OAuthEntry, StoredSubject, sse};

const DEFAULT_CONTROL_PLANE_REQUEST_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);
/// The work-comments read's own request budget (denkhaus/work#1854):
/// the server-side door walks TWO forge round trips (the item's
/// existence gate and the comment listing), each eligible for the
/// tracker's 8s rate-limit backoff budget (denkhaus/work#1656) plus
/// the body transfer of a comment-heavy item. The 30s control-plane
/// default starves that real latency into the opaque client timeouts
/// that forced blind re-parks, so the comments read carries its own
/// budget — every surface (the run tool, the CLI verb, the
/// adjudicator's packet pre-fetch) reads the answer channel with the
/// endpoint's real latency.
const WORK_COMMENTS_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(2);
/// The resolve-push doors' own request budget (denkhaus/work#2073): the
/// server-side landing is a git OBJECT TRANSFER, not a control-plane
/// read — it mints the push token (forge round trips), resolves and
/// bundles the resolution out of the calling run's sandbox (several
/// sandbox git calls, each with its own 30s ceiling), fetches the
/// origin branch plus a bundle of up to 64 MiB into the scratch
/// repository, and pushes to the forge. The 30s control-plane default
/// starved that real latency into a client timeout whose failure forced
/// a full re-resolve, so both doors (the run door and the session
/// pull-request door — they share the landing) carry the transfer's own
/// budget. The door is idempotent besides: a re-drive of the same
/// commit answers `pushed` without re-pushing.
const RESOLVE_PUSH_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(5);
const DEFAULT_HEALTH_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
/// Matches the `Retry-After` the server sends on the 202
/// (`PULL_REQUEST_CREATION_RETRY_AFTER` in `fabro-server`).
const PULL_REQUEST_CREATION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Overall polling deadline. The server abandons a creation attempt after 10
/// minutes, but a creation can also sit pending behind the server's worker
/// pool (or a dead server), so the client needs its own bound.
const PULL_REQUEST_CREATION_POLL_DEADLINE: std::time::Duration = std::time::Duration::from_mins(15);

type TransportFuture = BoxFuture<'static, Result<(fabro_http::HttpClient, String)>>;

/// The live stream of a Petri run, as `GET /runs/{id}/attach` serves it:
/// one `RunStreamItem` per `data:` frame, in `stream_seq` order.
pub struct RunStreamItemStream {
    stream:         progenitor_client::ByteStream,
    pending_bytes:  Vec<u8>,
    buffered_items: VecDeque<RunStreamItem>,
}

/// One page of a Petri run's stream.
#[derive(Debug, Clone)]
pub struct RunStreamPage {
    pub items:                  Vec<RunStreamItem>,
    pub has_more:               bool,
    /// Petri's `EVENT_CONTRACT_VERSION` the server serves; `None` when the
    /// page was empty and the server reported no version beside it.
    pub event_contract_version: Option<u32>,
}

type HttpByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// The live stream of an Ask Fabro turn, as `POST /sessions/{id}/turns`
/// serves it: one `SessionEvent` per `data:` frame, in `seq` order.
pub struct SessionEventStream {
    stream:          HttpByteStream,
    pending_bytes:   Vec<u8>,
    buffered_events: VecDeque<SessionEvent>,
}

/// What a rewind returned: the response, and the status that says whether
/// the source was archived.
pub struct RewindRunResult {
    pub status:   u16,
    pub response: types::RewindResponse,
}

/// The snapshot read door's payload (`GET /runs/{id}/snapshot`, work#1430):
/// the integrity proof the server computed over the COMPLETE bundle before
/// streaming, plus the live byte stream. `sha256` and `bytes` are `None` only
/// from a server that predates the proof; consumers must verify the received
/// bytes against them so a truncated transfer fails loudly.
pub struct RunSnapshotDownload {
    /// The bundle's SHA256, hex-encoded, over the complete bundle.
    pub sha256: Option<String>,
    /// The bundle's exact byte count.
    pub bytes:  Option<u64>,
    /// The bundle bytes. Consume incrementally; the proof only holds for the
    /// full stream.
    pub stream: HttpByteStream,
}

/// Filters the server applies to a strict run-store listing BEFORE
/// pagination (denkhaus/work#227): the caller reads exactly its slice off
/// the listing instead of pulling an unfiltered inventory and
/// post-filtering it. `in_flight` folds the non-terminal status set
/// (`RunStatusKind::IN_FLIGHT_KINDS`), `repository` is an exact
/// `owner/repository` match on the run's durable repository ref, and
/// `pull_request_state` matches the run's recorded pull request outcome (a
/// run with no pull request, or whose link carries no recorded outcome,
/// never matches).
#[derive(Debug, Clone, Default)]
pub struct StoreRunFilter {
    pub parent_id:          Option<RunId>,
    pub in_flight:          bool,
    pub repository:         Option<String>,
    pub pull_request_state: Option<PullRequestState>,
}

impl StoreRunFilter {
    /// No filtering beyond the archive overlay the listing itself applies.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }
}

/// Rows per `GET /api/v1/runs` page — the server's page ceiling
/// (`clamp_page_limit`), so every request asks for the most a page
/// carries.
const RUN_LISTING_PAGE_SIZE: usize = 100;

/// One page of the lenient run listing with the server's continuation
/// flag (work#1413): callers that cap their table stop once they hold
/// enough rows instead of walking the whole store.
#[derive(Debug)]
pub struct RunListingPage {
    pub listing:  RunListing,
    /// Whether the server holds more rows after this page.
    pub has_more: bool,
}

/// Walks `GET /api/v1/runs` newest first, one page at a time
/// (work#1413). The order is pinned on the wire (`sort=created_at`,
/// `direction=desc`) rather than inherited from the server default, so
/// a caller that stops early keeps the NEWEST rows by contract.
pub struct RunListingPager<'a> {
    client:    &'a Client,
    parent_id: Option<String>,
    offset:    usize,
    exhausted: bool,
}

impl Client {
    /// A newest-first pager over the run listing; `parent_id` scopes it
    /// to one parent's children, server-side.
    #[must_use]
    pub fn run_listing_pager(&self, parent_id: Option<RunId>) -> RunListingPager<'_> {
        RunListingPager {
            client:    self,
            parent_id: parent_id.map(|run_id| run_id.to_string()),
            offset:    0,
            exhausted: false,
        }
    }
}

impl RunListingPager<'_> {
    /// Fetch the next page, asking the server for at most `rows_wanted`
    /// rows (and never more than one page carries). `None` once the
    /// server has no more rows.
    pub async fn next_page(&mut self, rows_wanted: usize) -> Result<Option<RunListingPage>> {
        if self.exhausted {
            return Ok(None);
        }
        let limit = rows_wanted.clamp(1, RUN_LISTING_PAGE_SIZE);
        let page = self
            .client
            .fetch_raw_run_page(limit, self.offset, self.parent_id.as_deref())
            .await?;
        // Pagination advances by EVERY row the server sent: skipping
        // an undecodable row from the count would re-fetch the same
        // page forever.
        let decoded = decode_run_rows(page.data);
        let rows_in_page = decoded.runs.len() + decoded.undecodable.len();
        self.offset += rows_in_page;
        let has_more = page.meta.is_some_and(|meta| meta.has_more) && rows_in_page > 0;
        if !has_more {
            self.exhausted = true;
        }
        Ok(Some(RunListingPage {
            listing: decoded,
            has_more,
        }))
    }
}

/// One page of `GET /api/v1/runs` as raw JSON: the lenient listing's
/// envelope (work#1437). Only the pagination contract is typed — the
/// rows stay `Value` so each can decode (or refuse) on its own. The
/// envelope itself stays loud: a 200 response without `data` is drift
/// the caller must see, not a silently empty listing.
#[derive(Debug, Deserialize)]
struct RawRunPage {
    data: Vec<serde_json::Value>,
    /// Absent or `null` meta reads as "no more pages" — the lenient
    /// path takes the one field its loop needs and ignores the rest.
    meta: Option<RawRunPageMeta>,
}

#[derive(Debug, Deserialize)]
struct RawRunPageMeta {
    #[serde(default)]
    has_more: bool,
}

/// One run-listing row the client could not decode into a typed `Run`:
/// the server's payload carries a field or variant this build does not
/// know (schema drift — work#1437's incident shape: a new run-status
/// kind an older CLI's enum rejects).
#[derive(Debug, Clone)]
pub struct UndecodableRunRow {
    /// The row verbatim, so renderers can still surface its identity
    /// (`id`, `title`, `lifecycle.status.kind`) without understanding it.
    pub raw:   serde_json::Value,
    /// Why the row refused to decode (the serde error text).
    pub error: String,
}

impl UndecodableRunRow {
    /// The run's id, when the raw row carries one.
    #[must_use]
    pub fn run_id(&self) -> Option<&str> {
        self.raw.get("id").and_then(serde_json::Value::as_str)
    }

    /// The status-kind tag of the row's `lifecycle.status`, when the raw
    /// row carries one (`"human_needed"` for work#1437's shape).
    #[must_use]
    pub fn status_kind(&self) -> Option<&str> {
        self.raw
            .pointer("/lifecycle/status/kind")
            .and_then(serde_json::Value::as_str)
    }

    /// The run's title, when the raw row carries one.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.raw.get("title").and_then(serde_json::Value::as_str)
    }
}

/// A run listing that degrades per row instead of failing whole
/// (work#1437): every row that decoded, plus every row that refused —
/// ONE unknown variant on ONE row must not kill the whole table.
#[derive(Debug, Clone, Default)]
pub struct RunListing {
    pub runs:        Vec<Run>,
    pub undecodable: Vec<UndecodableRunRow>,
}

/// Per-row decode of one raw listing page: rows that decode join
/// `runs`, rows that refuse land verbatim in `undecodable`. A free
/// function so the leniency contract stays unit-testable without a
/// server.
fn decode_run_rows(rows: Vec<serde_json::Value>) -> RunListing {
    let mut listing = RunListing::default();
    for row in rows {
        match serde_json::from_value::<Run>(row.clone()) {
            Ok(run) => listing.runs.push(run),
            Err(error) => listing.undecodable.push(UndecodableRunRow {
                raw:   row,
                error: error.to_string(),
            }),
        }
    }
    listing
}

#[derive(Clone)]
struct ClientState {
    client:       fabro_api::ApiClient,
    http_client:  fabro_http::HttpClient,
    bearer_token: Option<String>,
    base_url:     String,
}

#[derive(Clone)]
pub struct Client {
    state:               Arc<RwLock<ClientState>>,
    oauth_session:       Option<OAuthSession>,
    /// Serializes rotation between this client's own tasks. The cross-process
    /// half lives in `AuthStore::acquire_refresh_lock`.
    local_refresh_lock:  Arc<Mutex<()>>,
    transport_connector: Option<TransportConnector>,
    request_timeout:     Option<std::time::Duration>,
}

#[derive(Clone)]
pub struct TransportConnector {
    connect: Arc<dyn Fn(Option<String>) -> TransportFuture + Send + Sync>,
}

#[derive(Default)]
pub struct ClientBuilder {
    target:              Option<ServerTarget>,
    credential:          Option<Credential>,
    oauth_session:       Option<OAuthSession>,
    transport:           Option<(String, fabro_http::HttpClient)>,
    transport_connector: Option<TransportConnector>,
    request_timeout:     Option<std::time::Duration>,
}

#[derive(Debug, Deserialize)]
struct CliTokenResponse {
    access_token:             String,
    access_token_expires_at:  chrono::DateTime<chrono::Utc>,
    refresh_token:            String,
    refresh_token_expires_at: chrono::DateTime<chrono::Utc>,
    subject:                  CliTokenSubject,
}

#[derive(Debug, Deserialize)]
struct CliTokenSubject {
    idp_issuer:  String,
    idp_subject: String,
    login:       String,
    name:        String,
    email:       String,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    error:             String,
    #[serde(default)]
    error_description: Option<String>,
}

impl RunStreamItemStream {
    #[must_use]
    pub fn new(stream: progenitor_client::ByteStream) -> Self {
        Self {
            stream,
            pending_bytes: Vec::new(),
            buffered_items: VecDeque::new(),
        }
    }

    pub async fn next_item(&mut self) -> Result<Option<RunStreamItem>> {
        loop {
            if let Some(item) = self.buffered_items.pop_front() {
                return Ok(Some(item));
            }

            if let Some(chunk) = self.stream.next().await {
                let chunk = chunk.map_err(anyhow::Error::new)?;
                self.pending_bytes.extend_from_slice(&chunk);
                self.buffer_sse_items(false)?;
            } else {
                self.buffer_sse_items(true)?;
                return Ok(self.buffered_items.pop_front());
            }
        }
    }

    fn buffer_sse_items(&mut self, finalize: bool) -> Result<()> {
        for payload in sse::drain_sse_payloads(&mut self.pending_bytes, finalize) {
            self.buffered_items
                .push_back(serde_json::from_str(&payload)?);
        }
        Ok(())
    }
}

impl SessionEventStream {
    #[must_use]
    pub fn new(stream: HttpByteStream) -> Self {
        Self {
            stream,
            pending_bytes: Vec::new(),
            buffered_events: VecDeque::new(),
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<SessionEvent>> {
        loop {
            if let Some(event) = self.buffered_events.pop_front() {
                return Ok(Some(event));
            }

            if let Some(chunk) = self.stream.next().await {
                let chunk = chunk?;
                self.pending_bytes.extend_from_slice(&chunk);
                self.buffer_sse_events(false)?;
            } else {
                self.buffer_sse_events(true)?;
                return Ok(self.buffered_events.pop_front());
            }
        }
    }

    fn buffer_sse_events(&mut self, finalize: bool) -> Result<()> {
        for payload in sse::drain_sse_payloads(&mut self.pending_bytes, finalize) {
            self.buffered_events
                .push_back(serde_json::from_str(&payload)?);
        }
        Ok(())
    }
}

impl TransportConnector {
    pub fn new<F, Fut>(connect: F) -> Self
    where
        F: Fn(Option<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(fabro_http::HttpClient, String)>> + Send + 'static,
    {
        Self {
            connect: Arc::new(move |bearer_token| Box::pin(connect(bearer_token))),
        }
    }

    pub async fn connect(
        &self,
        bearer_token: Option<String>,
    ) -> Result<(fabro_http::HttpClient, String)> {
        (self.connect)(bearer_token).await
    }
}

impl ClientBuilder {
    #[must_use]
    pub fn target(mut self, target: ServerTarget) -> Self {
        self.target = Some(target);
        self
    }

    #[must_use]
    pub fn credential(mut self, credential: Credential) -> Self {
        self.credential = Some(credential);
        self
    }

    #[must_use]
    pub fn oauth_session(mut self, oauth_session: OAuthSession) -> Self {
        self.oauth_session = Some(oauth_session);
        self
    }

    #[must_use]
    pub fn transport(
        mut self,
        base_url: impl Into<String>,
        http_client: fabro_http::HttpClient,
    ) -> Self {
        self.transport = Some((base_url.into(), http_client));
        self
    }

    #[must_use]
    pub fn transport_connector(mut self, transport_connector: TransportConnector) -> Self {
        self.transport_connector = Some(transport_connector);
        self
    }

    #[must_use]
    pub fn request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    pub async fn connect(self) -> Result<Client> {
        let bearer_token = self
            .credential
            .as_ref()
            .map(Credential::bearer_token)
            .map(ToOwned::to_owned);
        let target = self.target.clone().or_else(|| {
            self.oauth_session
                .as_ref()
                .map(|session| session.target.clone())
        });
        let uses_default_target_transport =
            self.transport.is_none() && self.transport_connector.is_none() && target.is_some();
        let request_timeout = self.request_timeout.or_else(|| {
            uses_default_target_transport.then_some(DEFAULT_CONTROL_PLANE_REQUEST_TIMEOUT)
        });
        let transport_connector = self
            .transport_connector
            .or_else(|| target.map(default_transport_connector));

        let state = if let Some((base_url, http_client)) = self.transport {
            client_state(base_url, http_client, bearer_token.clone())
        } else {
            let Some(transport_connector) = transport_connector.clone() else {
                bail!("client builder requires a target, transport, or transport connector");
            };
            let (http_client, base_url) = transport_connector.connect(bearer_token.clone()).await?;
            client_state(base_url, http_client, bearer_token.clone())
        };

        Ok(Client {
            state: Arc::new(RwLock::new(state)),
            oauth_session: self.oauth_session,
            local_refresh_lock: Arc::new(Mutex::new(())),
            transport_connector,
            request_timeout,
        })
    }
}

impl Client {
    #[must_use]
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    #[must_use]
    pub fn from_http_client(
        base_url: impl Into<String>,
        http_client: fabro_http::HttpClient,
    ) -> Self {
        Self {
            state:               Arc::new(RwLock::new(client_state(
                base_url.into(),
                http_client,
                None,
            ))),
            oauth_session:       None,
            local_refresh_lock:  Arc::new(Mutex::new(())),
            transport_connector: None,
            request_timeout:     None,
        }
    }

    pub fn new_no_proxy(base_url: &str) -> Result<Self> {
        let http_client = fabro_http::HttpClientBuilder::new().no_proxy().build()?;
        Ok(Self::from_http_client(base_url.to_string(), http_client))
    }

    #[must_use]
    pub fn clone_for_reuse(&self) -> Self {
        self.clone()
    }

    #[must_use]
    pub fn api_client(&self) -> fabro_api::ApiClient {
        self.current_state().client
    }

    #[must_use]
    pub fn http_client(&self) -> fabro_http::HttpClient {
        self.current_state().http_client
    }

    #[must_use]
    pub fn base_url(&self) -> String {
        self.current_state().base_url
    }

    fn current_state(&self) -> ClientState {
        self.state
            .read()
            .expect("client state lock should not be poisoned")
            .clone()
    }

    fn replace_state(&self, state: ClientState) {
        *self
            .state
            .write()
            .expect("client state lock should not be poisoned") = state;
    }

    async fn with_request_timeout<T>(
        &self,
        timeout: Option<std::time::Duration>,
        future: impl Future<Output = T>,
    ) -> Result<T> {
        let Some(timeout) = timeout else {
            return Ok(future.await);
        };

        match time::timeout(timeout, future).await {
            Ok(value) => Ok(value),
            Err(_) => bail!("server request timed out after {timeout:?}"),
        }
    }

    /// would preempt it.
    async fn send_api_long_poll<T, E, F, Fut>(
        &self,
        request: F,
    ) -> Result<progenitor_client::ResponseValue<T>>
    where
        F: FnOnce(fabro_api::ApiClient) -> Fut + Clone,
        Fut: Future<
            Output = std::result::Result<
                progenitor_client::ResponseValue<T>,
                progenitor_client::Error<E>,
            >,
        >,
        E: serde::Serialize + std::fmt::Debug + Send + Sync + 'static,
    {
        let state = self.current_state();
        match request.clone()(state.client.clone()).await {
            Ok(response) => Ok(response),
            Err(err) => {
                let mapped = classify_api_error(err).await;
                if self.should_refresh(mapped.failure.as_ref()) {
                    if let Some(failed_token) = state.bearer_token.as_deref() {
                        self.refresh_access_token(failed_token).await?;
                        let state = self.current_state();
                        return match request(state.client).await {
                            Ok(response) => Ok(response),
                            Err(err) => Err(classify_api_error(err).await.error),
                        };
                    }
                }
                Err(mapped.error)
            }
        }
    }

    async fn send_api<T, E, F, Fut>(
        &self,
        request: F,
    ) -> Result<progenitor_client::ResponseValue<T>>
    where
        F: FnOnce(fabro_api::ApiClient) -> Fut + Clone,
        Fut: Future<
            Output = std::result::Result<
                progenitor_client::ResponseValue<T>,
                progenitor_client::Error<E>,
            >,
        >,
        E: serde::Serialize + std::fmt::Debug + Send + Sync + 'static,
    {
        self.send_api_with_budget(self.request_timeout, request)
            .await
    }

    /// [`send_api`] with an explicit request budget: a read whose
    /// endpoint's real latency outgrows the control-plane default
    /// (the work-comments door, denkhaus/work#1854) passes its own
    /// timeout; `None` never caps the call.
    async fn send_api_with_budget<T, E, F, Fut>(
        &self,
        timeout: Option<std::time::Duration>,
        request: F,
    ) -> Result<progenitor_client::ResponseValue<T>>
    where
        F: FnOnce(fabro_api::ApiClient) -> Fut + Clone,
        Fut: Future<
            Output = std::result::Result<
                progenitor_client::ResponseValue<T>,
                progenitor_client::Error<E>,
            >,
        >,
        E: serde::Serialize + std::fmt::Debug + Send + Sync + 'static,
    {
        self.run_channel_compatibility_probe().await?;
        let state = self.current_state();
        match self
            .with_request_timeout(timeout, Box::pin(request.clone()(state.client.clone())))
            .await?
        {
            Ok(response) => Ok(response),
            Err(err) => {
                let mapped = classify_api_error(err).await;
                if self.should_refresh(mapped.failure.as_ref()) {
                    if let Some(failed_token) = state.bearer_token.as_deref() {
                        self.refresh_access_token(failed_token).await?;
                        let state = self.current_state();
                        let retry_response = self
                            .with_request_timeout(timeout, Box::pin(request(state.client.clone())))
                            .await?;
                        return match retry_response {
                            Ok(response) => Ok(response),
                            Err(err) => Err(classify_api_error(err).await.error),
                        };
                    }
                }
                Err(mapped.error)
            }
        }
    }

    fn should_refresh(&self, failure: Option<&ApiFailure>) -> bool {
        self.oauth_session.is_some()
            && failure.is_some_and(|failure| {
                failure.status == fabro_http::StatusCode::UNAUTHORIZED
                    && failure.code.as_deref() == Some("access_token_expired")
            })
    }

    /// The run-channel compatibility floor (ADR-0042 part 4): on the
    /// FIRST channel request of this process, probe the serving
    /// server's version and refuse loudly when it is older than the
    /// client supports. A FLOOR, never equality — a candidate CLI must
    /// talk to the deployed server; only a server below the floor
    /// fails, with a clear version error instead of a 404 trail. The
    /// probe fails OPEN on transport (the request itself will surface
    /// the connection's real state) and fails CLOSED on identity: a
    /// channel server that reports no version at all is refused.
    async fn run_channel_compatibility_probe(&self) -> Result<()> {
        if RUN_CHANNEL_FLOOR_CHECKED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        // The channel's own handshake condition (the same token env
        // fabro-http's attach site reads): only an in-sandbox channel
        // client checks the floor.
        #[expect(
            clippy::disallowed_methods,
            reason = "the one channel-presence read beside fabro-http's own: the floor probe \
                      must see exactly the env the handshake attaches to"
        )]
        let in_channel = std::env::var_os(fabro_static::EnvVars::FABRO_RUN_CHANNEL_TOKEN).is_some();
        if !in_channel {
            return Ok(());
        }
        // The probe rides get_system_info, which itself goes through
        // send_api and thus re-enters this probe; the flag swap above
        // makes that re-entry a no-op (depth is bounded at two), and
        // the box satisfies the compiler's recursion check.
        let Ok(info) = Box::pin(self.get_system_info()).await else {
            // Transport trouble is the request's story to tell, not the
            // probe's; a version verdict needs a reachable, answering
            // server.
            return Ok(());
        };
        enforce_run_channel_floor(info.version.as_deref(), RUN_CHANNEL_MIN_SERVER)
    }

    async fn refresh_access_token(&self, failed_access_token: &str) -> Result<()> {
        fn session_expired() -> anyhow::Error {
            anyhow!("CLI session has expired. Run `fabro auth login` again.")
                .classify(ExitClass::AuthRequired)
        }

        let Some(oauth_session) = &self.oauth_session else {
            return Err(session_expired());
        };

        let _guard = self.local_refresh_lock.lock().await;
        let current_state = self.current_state();
        if current_state.bearer_token.as_deref() != Some(failed_access_token) {
            return Ok(());
        }

        // Refresh tokens are single-use, so rotation has to be serialized
        // across processes too, not just across this client's tasks. The
        // AuthStore calls below take the shorter auth-file lock inside this
        // guard; nothing takes the two in the other order.
        let _refresh_guard = oauth_session.auth_store.acquire_refresh_lock().await?;
        let Some(entry) = oauth_session.auth_store.get(&oauth_session.target)? else {
            self.rebuild_with_fallback(oauth_session).await?;
            return Err(session_expired());
        };
        let oauth_entry = match entry {
            AuthEntry::DevToken(entry) => {
                self.rebuild_client(Some(entry.token)).await?;
                return Ok(());
            }
            AuthEntry::OAuth(entry) => entry,
        };
        // Adopt a token another process already rotated, but only while it is
        // still usable. The caller retries once and does not refresh again, so
        // installing an expired token here would surface a 401. An expired one
        // falls through and rotates with the refresh token just read.
        if oauth_entry.access_token != failed_access_token
            && oauth_entry.access_token_expires_at > chrono::Utc::now()
        {
            self.rebuild_client(Some(oauth_entry.access_token)).await?;
            return Ok(());
        }
        if oauth_entry.refresh_token_expires_at <= chrono::Utc::now() {
            oauth_session.auth_store.remove(&oauth_session.target)?;
            self.rebuild_with_fallback(oauth_session).await?;
            return Err(session_expired());
        }
        let (http_client, base_url) = oauth_session.target.build_public_http_client()?;
        let response = http_client
            .post(format!("{base_url}/auth/cli/refresh"))
            .header(
                AUTHORIZATION,
                format!("Bearer {}", oauth_entry.refresh_token),
            )
            .send()
            .await?;

        if response.status().is_success() {
            let tokens = response
                .json::<CliTokenResponse>()
                .await
                .context("failed to parse CLI auth refresh response")?;
            let entry = OAuthEntry {
                access_token:             tokens.access_token.clone(),
                access_token_expires_at:  tokens.access_token_expires_at,
                refresh_token:            tokens.refresh_token.clone(),
                refresh_token_expires_at: tokens.refresh_token_expires_at,
                subject:                  StoredSubject {
                    idp_issuer:  tokens.subject.idp_issuer,
                    idp_subject: tokens.subject.idp_subject,
                    login:       tokens.subject.login,
                    name:        tokens.subject.name,
                    email:       tokens.subject.email,
                },
                logged_in_at:             oauth_entry.logged_in_at,
            };
            oauth_session
                .auth_store
                .put(&oauth_session.target, AuthEntry::OAuth(entry.clone()))
                .context("failed to persist refreshed CLI auth tokens")?;
            self.rebuild_client(Some(entry.access_token)).await?;
            return Ok(());
        }

        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let parsed_error = serde_json::from_str::<OAuthErrorBody>(&body).ok();
        let auth_recoverable = parsed_error.as_ref().is_some_and(|error| {
            matches!(
                error.error.as_str(),
                "refresh_token_expired" | "refresh_token_revoked"
            )
        });
        if auth_recoverable {
            oauth_session.auth_store.remove(&oauth_session.target)?;
            self.rebuild_with_fallback(oauth_session).await?;
        }

        let err = if let Some(parsed_error) = parsed_error {
            let message = parsed_error
                .error_description
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| format!("request failed with status {status}"));
            anyhow!("{message}")
        } else if body.is_empty() {
            anyhow!("request failed with status {status}")
        } else {
            anyhow!("request failed with status {status}: {body}")
        };

        Err(if auth_recoverable {
            err.classify(ExitClass::AuthRequired)
        } else {
            err
        })
    }

    async fn rebuild_with_fallback(&self, oauth_session: &OAuthSession) -> Result<()> {
        let credential = oauth_session.resolve_fallback();
        self.rebuild_client(
            credential
                .as_ref()
                .map(Credential::bearer_token)
                .map(ToOwned::to_owned),
        )
        .await
    }

    async fn rebuild_client(&self, bearer_token: Option<String>) -> Result<()> {
        let Some(transport_connector) = &self.transport_connector else {
            bail!("client transport cannot be rebuilt");
        };
        let (http_client, base_url) = transport_connector.connect(bearer_token.clone()).await?;
        self.replace_state(client_state(base_url, http_client, bearer_token));
        Ok(())
    }

    pub async fn send_http_response<T, F, Fut>(
        &self,
        request: F,
    ) -> Result<std::result::Result<fabro_http::Response, ApiError>>
    where
        F: FnOnce(fabro_http::HttpClient) -> Fut + Clone,
        Fut: Future<Output = std::result::Result<fabro_http::Response, T>>,
        T: Into<anyhow::Error>,
    {
        let state = self.current_state();
        let response = self
            .with_request_timeout(
                self.request_timeout,
                Box::pin(request.clone()(state.http_client.clone())),
            )
            .await?
            .map_err(Into::into)?;
        match classify_http_response(response).await? {
            Ok(response) => Ok(Ok(response)),
            Err(failure) => {
                if self.should_refresh(Some(failure.api_failure())) {
                    if let Some(failed_token) = state.bearer_token.as_deref() {
                        self.refresh_access_token(failed_token).await?;
                        let state = self.current_state();
                        let response = self
                            .with_request_timeout(
                                self.request_timeout,
                                Box::pin(request(state.http_client.clone())),
                            )
                            .await?
                            .map_err(Into::into)?;
                        return classify_http_response(response).await;
                    }
                }
                Ok(Err(failure))
            }
        }
    }

    async fn send_http<T, F, Fut>(&self, request: F) -> Result<fabro_http::Response>
    where
        F: FnOnce(fabro_http::HttpClient) -> Fut + Clone,
        Fut: Future<Output = std::result::Result<fabro_http::Response, T>>,
        T: Into<anyhow::Error>,
    {
        match self.send_http_response(request).await? {
            Ok(response) => Ok(response),
            Err(failure) => Err(raw_response_failure_error(&failure)),
        }
    }

    pub async fn retrieve_resolved_server_settings(&self) -> Result<types::ServerSettings> {
        let url = format!("{}/api/v1/settings", self.base_url());
        let response = self
            .send_http(|http_client| async move { http_client.get(&url).send().await })
            .await?;

        response
            .json::<types::ServerSettings>()
            .await
            .context("server returned invalid JSON for server settings")
    }

    pub async fn create_run_session(
        &self,
        run_id: RunId,
        body: types::CreateRunSessionRequest,
    ) -> Result<RunSessionMetadata> {
        let response = self
            .send_api(|client| {
                let body = body.clone();
                async move {
                    client
                        .create_run_session()
                        .id(run_id.to_string())
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    #[expect(
        clippy::disallowed_types,
        reason = "Client builds raw server API request URLs for wire transit; logging redaction is handled at log boundaries."
    )]
    pub async fn submit_session_turn_stream(
        &self,
        session_id: SessionId,
        input: impl Into<String>,
    ) -> Result<SessionEventStream> {
        let base_url = self.base_url();
        let mut url = fabro_http::Url::parse(&base_url)
            .with_context(|| format!("invalid server base URL {base_url}"))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("server base URL cannot accept path segments"))?
            .extend(["api", "v1", "sessions", &session_id.to_string(), "turns"]);
        let body = types::SubmitTurnRequest {
            input:   input.into(),
            turn_id: None,
        };
        let response = self
            .send_http(|http_client| {
                let url = url.clone();
                let body = body.clone();
                async move {
                    http_client
                        .post(url)
                        .header(ACCEPT, "text/event-stream")
                        .json(&body)
                        .send()
                        .await
                }
            })
            .await?;
        let stream = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(anyhow::Error::new));
        Ok(SessionEventStream::new(Box::pin(stream)))
    }

    /// The Ask Fabro capability flip (ADR-0046, work#1453): the same
    /// server-enforced, audited door the web UI performs, driven by the
    /// CLI's own principal. The posture applies from the session's next
    /// turn.
    pub async fn set_session_capability(
        &self,
        session_id: SessionId,
        capability: types::AskFabroCapability,
    ) -> Result<types::SessionDetail> {
        let response = self
            .send_api(|client| {
                let body = types::SetSessionCapabilityRequest { capability };
                async move {
                    client
                        .set_session_capability()
                        .id(session_id)
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The session archaeology search door (ADR-0046 phase 2,
    /// denkhaus/work#1679): Ask Fabro sessions whose run anchor, title, or
    /// recorded message text matches a keyword. Served to users and
    /// supervisor-scope worker tokens; the supervisor session's backend
    /// carries exactly that scope.
    pub async fn search_sessions(
        &self,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> Result<types::PaginatedSessionList> {
        let response = self
            .send_api(|client| {
                let query = query.to_string();
                async move {
                    client
                        .search_sessions()
                        .q(query)
                        .page_limit(u64::from(limit))
                        .page_offset(u64::from(offset))
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The session archaeology transcript door (ADR-0046 phase 2,
    /// denkhaus/work#1679): one session's transcript, folded and
    /// compacted server-side under a token budget.
    pub async fn read_session_transcript(
        &self,
        session_id: SessionId,
        max_tokens: u64,
    ) -> Result<types::SessionTranscript> {
        let response = self
            .send_api(|client| {
                let max_tokens = i64::try_from(max_tokens).unwrap_or(i64::MAX);
                async move {
                    client
                        .read_session_transcript()
                        .id(session_id)
                        .max_tokens(max_tokens)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Retrieves one canonical server-managed environment by ID.
    /// Reads one workspace directory of a run's sandbox: the run-tool
    /// `files_from` collection (fabro-4b29). Worker-token scoped on the
    /// server; keys are relative to the directory's parent.
    pub async fn list_run_sandbox_files(
        &self,
        run_id: &RunId,
        directory: &str,
    ) -> Result<types::RunSandboxFileMap> {
        let response = self
            .send_api(|client| {
                let run_id = run_id.to_string();
                let directory = directory.to_string();
                async move {
                    client
                        .list_run_sandbox_files()
                        .id(run_id)
                        .directory(directory)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The supervisor's sandbox listing door (work#1680): the named
    /// run's directory entries for `fabro_run_files`. Supervisor-scope
    /// worker tokens and users; the server drops sensitive-path entries.
    pub async fn list_sandbox_tool_files(
        &self,
        run_id: &RunId,
        path: &str,
        depth: u32,
    ) -> Result<types::SandboxFileListResponse> {
        let response = self
            .send_api(|client| {
                let run_id = run_id.to_string();
                let path = path.to_string();
                let depth = u64::from(depth);
                async move {
                    client
                        .list_sandbox_tool_files()
                        .id(run_id)
                        .path(path)
                        .depth(depth)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The supervisor's bounded text read (work#1680): one file from the
    /// named run's sandbox for `fabro_run_file`. The read refuses
    /// instead of truncating (size cap, non-UTF-8, sensitive path).
    pub async fn get_sandbox_tool_file(
        &self,
        run_id: &RunId,
        path: &str,
    ) -> Result<types::SandboxToolFileResponse> {
        let response = self
            .send_api(|client| {
                let run_id = run_id.to_string();
                let path = path.to_string();
                async move {
                    client
                        .get_sandbox_tool_file()
                        .id(run_id)
                        .path(path)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn retrieve_environment(&self, id: &str) -> Result<types::Environment> {
        let response = self
            .send_api(|client| {
                let id = id.to_string();
                async move { client.retrieve_environment().id(id).send().await }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Lists the canonical server-managed environment catalog.
    pub async fn list_environments(&self) -> Result<Vec<types::Environment>> {
        let response = self
            .send_api(|client| async move { client.list_environments().send().await })
            .await?;
        Ok(response.into_inner().data)
    }

    /// Replaces a server-managed environment definition when `revision`
    /// matches the server's current revision (optimistic concurrency via
    /// `If-Match`). On success, returns the replaced environment with its
    /// new revision.
    pub async fn replace_environment(
        &self,
        id: &str,
        revision: &str,
        request: types::ReplaceEnvironmentRequest,
    ) -> Result<types::Environment> {
        let response = self
            .send_api(|client| {
                let id = id.to_string();
                let revision = revision.to_string();
                let request = request.clone();
                async move {
                    client
                        .replace_environment()
                        .id(id)
                        .if_match(revision)
                        .body(request)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Lists all configured automation definitions.
    pub async fn list_automations(&self) -> Result<Vec<types::Automation>> {
        let response = self
            .send_api(|client| async move { client.list_automations().send().await })
            .await?;
        Ok(response.into_inner().data)
    }

    /// The label door (ADR-0040, work#1205): a repository's pull requests
    /// through the server's forge integration, optionally narrowed by label.
    pub async fn list_pull_requests(
        &self,
        repo: &str,
        state: &str,
        label: Option<&str>,
    ) -> Result<types::PullRequestListResponse> {
        let repo = repo.to_string();
        let state = state.to_string();
        let label = label.map(str::to_string);
        let response = self
            .send_api(|client| async move {
                let mut request = client.list_pull_requests().repo(repo).state(state);
                if let Some(label) = label {
                    request = request.label(label);
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The label door's write side (work#1205): merge one repository pull
    /// request by its opaque provider-stable id.
    pub async fn merge_repository_pull_request(
        &self,
        repo: &str,
        id: &str,
        method: &str,
    ) -> Result<types::MergeRepositoryPullRequestResponse> {
        let repo = repo.to_string();
        let id = id.to_string();
        let method = method.to_string();
        let response = self
            .send_api(|client| async move {
                client
                    .merge_repository_pull_request()
                    .id(id)
                    .body(types::MergeRepositoryPullRequestRequest {
                        repo,
                        method: method.parse().map_err(|_| {
                            progenitor_client::Error::InvalidRequest(
                                "unknown merge method (merge | squash | rebase)".to_string(),
                            )
                        })?,
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Retrieves one automation definition by id.
    pub async fn retrieve_automation(&self, id: &str) -> Result<types::Automation> {
        let response = self
            .send_api(|client| {
                let id = id.to_string();
                async move { client.retrieve_automation().id(id).send().await }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Replaces an automation definition when `revision` matches the
    /// server's current revision (optimistic concurrency via `If-Match`).
    /// On success, returns the replaced automation with its new revision.
    pub async fn replace_automation(
        &self,
        id: &str,
        revision: &str,
        request: types::ReplaceAutomationRequest,
    ) -> Result<types::Automation> {
        let response = self
            .send_api(|client| {
                let id = id.to_string();
                let revision = revision.to_string();
                let request = request.clone();
                async move {
                    client
                        .replace_automation()
                        .id(id)
                        .if_match(revision)
                        .body(request)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Deletes an automation definition when `revision` matches the
    /// server's current revision (optimistic concurrency via `If-Match`).
    /// On success the definition is gone; callers that want a snapshot of
    /// what was removed read it before deleting.
    pub async fn delete_automation(&self, id: &str, revision: &str) -> Result<()> {
        self.send_api(|client| {
            let id = id.to_string();
            let revision = revision.to_string();
            async move {
                client
                    .delete_automation()
                    .id(id)
                    .if_match(revision)
                    .send()
                    .await
            }
        })
        .await?;
        Ok(())
    }

    /// Lists the durable runs one automation created, walking all pages
    /// newest-first as the server orders them.
    pub async fn list_automation_runs(&self, id: &str) -> Result<Vec<Run>> {
        let mut all_runs = Vec::new();
        let mut offset = 0_u64;
        let limit = 100_u64;

        loop {
            let response = self
                .send_api(|client| {
                    let id = id.to_string();
                    async move {
                        client
                            .list_automation_runs()
                            .id(id)
                            .page_limit(limit)
                            .page_offset(offset)
                            .send()
                            .await
                    }
                })
                .await?;
            let parsed = response.into_inner();
            let batch_len = parsed.data.len() as u64;
            all_runs.extend(parsed.data);

            if !parsed.meta.has_more || batch_len == 0 {
                break;
            }
            offset += batch_len;
        }

        Ok(all_runs)
    }

    /// Fires an automation's enabled API trigger, creating a new run.
    /// `force` overrides the automation's `on_overlap=skip` refusal
    /// while a previous run of it is still non-terminal (work#1374).
    pub async fn create_automation_run(&self, id: &str, force: bool) -> Result<Run> {
        let response = self
            .send_api(|client| {
                let id = id.to_string();
                async move {
                    client
                        .create_automation_run()
                        .id(id)
                        .force(force)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Registers one workflow version and verifies the server assigned the
    /// content-derived id, so a mismatched response fails loudly here rather
    /// than being trusted downstream.
    pub async fn create_workflow_version(
        &self,
        version: &WorkflowVersion,
    ) -> Result<WorkflowVersionId> {
        let expected_id = version.id()?;
        let response = self
            .send_api(|client| {
                let version = version.clone();
                async move { client.create_workflow_version().body(version).send().await }
            })
            .await?;
        let returned_id = response.into_inner().workflow_version_id;
        if returned_id != expected_id {
            bail!(
                "workflow version registration returned {returned_id} for expected {expected_id}"
            );
        }
        Ok(returned_id)
    }

    /// Registers versions in iteration order, stopping at the first failure.
    /// Callers must order dependencies before the versions that reference them.
    pub async fn register_workflow_versions<'a>(
        &self,
        versions: impl IntoIterator<Item = &'a WorkflowVersion>,
    ) -> Result<()> {
        for (index, version) in versions.into_iter().enumerate() {
            self.create_workflow_version(version)
                .await
                .with_context(|| format!("failed to register workflow version at index {index}"))?;
        }
        Ok(())
    }

    /// Reads one stored workflow version (work#1347): the stored
    /// immutable package for the id, exactly as registered.
    pub async fn get_workflow_version(&self, id: &WorkflowVersionId) -> Result<WorkflowVersion> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_workflow_version()
                    .id(id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn create_run_from_intent(&self, intent: types::RunIntent) -> Result<RunId> {
        self.create_run_from_intent_plain(intent).await
    }

    /// Create a run from an immutable workflow version (Petri model).
    pub async fn create_run_from_intent_plain(&self, intent: types::RunIntent) -> Result<RunId> {
        let response = self
            .send_api(|client| async move { client.create_run().body(intent.clone()).send().await })
            .await?;
        Ok(response.into_inner().id)
    }

    pub async fn list_secrets(&self) -> Result<Vec<types::SecretMetadata>> {
        let response = self
            .send_api(|client| async move { client.list_secrets().send().await })
            .await?;
        Ok(response.into_inner().data)
    }

    pub async fn create_secret(
        &self,
        body: types::CreateSecretRequest,
    ) -> Result<types::SecretMetadata> {
        let response = self
            .send_api(
                |client| async move { client.create_secret().body(body.clone()).send().await },
            )
            .await?;
        Ok(response.into_inner())
    }

    pub async fn delete_secret_by_name(&self, name: &str) -> Result<()> {
        self.send_api(|client| async move {
            client
                .delete_secret_by_name()
                .body(types::DeleteSecretRequest {
                    name: name.to_string(),
                })
                .send()
                .await
        })
        .await?;
        Ok(())
    }

    pub async fn list_variables(&self) -> Result<Vec<types::Variable>> {
        let response = self
            .send_api(|client| async move { client.list_variables().send().await })
            .await?;
        Ok(response.into_inner().data)
    }

    pub async fn get_variable(&self, name: &str) -> Result<types::Variable> {
        let response = self
            .send_api(
                |client| async move { client.get_variable().name(name.to_string()).send().await },
            )
            .await?;
        Ok(response.into_inner())
    }

    pub async fn create_variable(
        &self,
        body: types::CreateVariableRequest,
    ) -> Result<types::Variable> {
        let response = self
            .send_api(
                |client| async move { client.create_variable().body(body.clone()).send().await },
            )
            .await?;
        Ok(response.into_inner())
    }

    pub async fn update_variable(
        &self,
        name: &str,
        body: types::UpdateVariableRequest,
    ) -> Result<types::Variable> {
        let response = self
            .send_api(|client| async move {
                client
                    .update_variable()
                    .name(name.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn delete_variable(&self, name: &str) -> Result<()> {
        self.send_api(|client| async move {
            client.delete_variable().name(name.to_string()).send().await
        })
        .await?;
        Ok(())
    }

    pub async fn list_models(
        &self,
        provider: Option<&str>,
        query: Option<&str>,
    ) -> Result<Vec<Model>> {
        let provider = provider.map(ProviderId::new);
        let mut offset = 0u64;
        let mut models = Vec::new();

        loop {
            let provider = provider.clone();
            let response = self
                .send_api(|client| async move {
                    let mut request = client.list_models().page_limit(100u64).page_offset(offset);
                    if let Some(provider) = provider {
                        request = request.provider(provider);
                    }
                    if let Some(query) = query {
                        request = request.query(query.to_string());
                    }
                    request.send().await
                })
                .await?;
            let parsed = response.into_inner();
            let count = parsed.data.len() as u64;
            models.extend(convert_type::<_, Vec<Model>>(parsed.data)?);
            if !parsed.meta.has_more {
                break;
            }
            offset += count;
        }

        Ok(models)
    }

    pub async fn list_providers(&self) -> Result<Vec<types::Provider>> {
        let response = self
            .send_api(|client| async move { client.list_providers().send().await })
            .await?;
        convert_type::<_, Vec<types::Provider>>(response.into_inner().data)
    }

    pub async fn test_provider_credentials(
        &self,
        provider: &ProviderId,
        api_key: &str,
    ) -> Result<()> {
        self.send_api(|client| async move {
            client
                .test_provider_credentials()
                .provider(provider.to_string())
                .body(types::ProviderCredentialTestRequest {
                    api_key: api_key.to_string(),
                })
                .send()
                .await
        })
        .await?;
        Ok(())
    }

    pub async fn test_model(
        &self,
        id: &str,
        provider: Option<&ProviderId>,
        mode: Option<ModelTestMode>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<types::ModelTestResult> {
        let response = self
            .send_api(|client| async move {
                let mut request = client.test_model().id(id.to_string());
                if let Some(provider) = provider {
                    request = request.provider(provider.clone());
                }
                if let Some(mode) = mode {
                    request = request.mode(mode);
                }
                if let Some(reasoning_effort) = reasoning_effort {
                    request = request.reasoning_effort(reasoning_effort);
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn attach_events(&self, run_ids: &[String]) -> Result<progenitor_client::ByteStream> {
        let response = self
            .send_api(|client| async move {
                let mut request = client.attach_events();
                if !run_ids.is_empty() {
                    request = request.run_id(run_ids.join(","));
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_system_info(&self) -> Result<types::SystemInfoResponse> {
        let response = self
            .send_api(|client| async move { client.get_system_info().send().await })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_system_disk_usage(&self, verbose: bool) -> Result<types::DiskUsageResponse> {
        let response = self
            .send_api(|client| async move {
                client.get_system_disk_usage().verbose(verbose).send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_system_stats(&self) -> Result<types::SystemStatsResponse> {
        let response = self
            .send_api(|client| async move { client.get_system_stats().send().await })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_system_repair_runs(&self) -> Result<types::SystemRepairRunsResponse> {
        let response = self
            .send_api(|client| async move { client.get_system_repair_runs().send().await })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn prune_runs(
        &self,
        body: types::PruneRunsRequest,
    ) -> Result<types::PruneRunsResponse> {
        let response = self
            .send_api(|client| async move { client.prune_runs().body(body.clone()).send().await })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_health(&self) -> Result<()> {
        match time::timeout(
            DEFAULT_HEALTH_REQUEST_TIMEOUT,
            self.send_api(|client| async move { client.get_health().send().await }),
        )
        .await
        {
            Ok(result) => {
                result?;
            }
            Err(_) => bail!("server health check timed out"),
        }
        Ok(())
    }

    pub async fn run_diagnostics(&self) -> Result<types::DiagnosticsReport> {
        let response = self
            .send_api(|client| async move { client.run_diagnostics().send().await })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_github_repo(
        &self,
        owner: &str,
        name: &str,
    ) -> Result<types::RepoCheckResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_github_repo()
                    .owner(owner.to_string())
                    .name(name.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn run_preflight(
        &self,
        manifest: types::RunManifest,
    ) -> Result<types::PreflightResponse> {
        self.send_api(
            |client| async move { client.run_preflight().body(manifest.clone()).send().await },
        )
        .await
        .map(progenitor_client::ResponseValue::into_inner)
    }

    pub async fn validate_run_manifest(
        &self,
        manifest: types::RunManifest,
    ) -> Result<types::ValidateResponse> {
        self.send_api(|client| async move {
            client
                .validate_run_manifest()
                .body(manifest.clone())
                .send()
                .await
        })
        .await
        .map(progenitor_client::ResponseValue::into_inner)
    }

    pub async fn render_workflow_graph(
        &self,
        request: types::RenderWorkflowGraphRequest,
    ) -> Result<Vec<u8>> {
        let response = self
            .send_api(|client| async move {
                client
                    .render_workflow_graph()
                    .body(request.clone())
                    .send()
                    .await
            })
            .await?;
        let mut stream = response.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(anyhow::Error::new)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn start_run(&self, run_id: &RunId, resume: bool) -> Result<Run> {
        let response = self
            .send_api(|client| async move {
                client
                    .start_run()
                    .id(run_id.to_string())
                    .body(types::StartRunRequest { resume })
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn cancel_run(&self, run_id: &RunId) -> Result<Run> {
        let response = self
            .send_api(
                |client| async move { client.cancel_run().id(run_id.to_string()).send().await },
            )
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn approve_run(&self, run_id: &RunId) -> Result<Run> {
        let response = self
            .send_api(
                |client| async move { client.approve_run().id(run_id.to_string()).send().await },
            )
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn deny_run(&self, run_id: &RunId, reason: Option<String>) -> Result<Run> {
        let body = types::DenyRunRequest { reason };
        let response = self
            .send_api(|client| {
                let body = body.clone();
                async move {
                    client
                        .deny_run()
                        .id(run_id.to_string())
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        convert_type(response.into_inner())
    }

    /// Interrupt a run's live agent stage: stop its current model turn and
    /// keep its session. The stage is the one `stage` names (`node@visit`,
    /// or the node name) or the run's one live agent stage; `text`, when
    /// given, is the stage's next input, else the stage waits for the next
    /// steer.
    pub async fn interrupt_run(
        &self,
        run_id: &RunId,
        stage: Option<String>,
        text: Option<String>,
    ) -> Result<RunControlAcknowledgement> {
        let stage = stage
            .map(|stage| {
                types::InterruptRunRequestStage::try_from(stage)
                    .map_err(|e| anyhow!("invalid interrupt stage: {e}"))
            })
            .transpose()?;
        let text = text
            .map(|text| {
                types::InterruptRunRequestText::try_from(text)
                    .map_err(|e| anyhow!("invalid interrupt text: {e}"))
            })
            .transpose()?;
        let body = types::InterruptRunRequest { stage, text };
        let response = self
            .send_api(|client| {
                let body = body.clone();
                async move {
                    client
                        .interrupt_run()
                        .id(run_id.to_string())
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Steer a run: the named stage (`node@visit`, or the node name), or
    /// the run's one live agent stage when `stage` is `None`. The worker's
    /// answer: delivered, or pending when none came in time. A refusal is
    /// the error, with the refusal's code as its API failure code.
    pub async fn steer_run(
        &self,
        run_id: &RunId,
        text: String,
        interrupt: bool,
        stage: Option<String>,
    ) -> Result<RunControlAcknowledgement> {
        let stage = stage
            .map(|stage| {
                types::SteerRunRequestStage::try_from(stage)
                    .map_err(|e| anyhow!("invalid steer stage: {e}"))
            })
            .transpose()?;
        let body: types::SteerRunRequest = types::SteerRunRequest::builder()
            .text(text)
            .interrupt(interrupt)
            .stage(stage)
            .try_into()
            .map_err(|e| anyhow!("failed to build SteerRunRequest: {e}"))?;
        let response = self
            .send_api(|client| {
                let body = body.clone();
                async move {
                    client
                        .steer_run()
                        .id(run_id.to_string())
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn get_run_pair_status(&self, run_id: &RunId) -> Result<RunPairStatusResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_run_pair_status()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn start_run_pair(&self, run_id: &RunId, stage_id: StageId) -> Result<PairRecord> {
        let body = PairStartRequest { stage_id };
        let response = self
            .send_api(|client| {
                let body = body.clone();
                async move {
                    client
                        .start_run_pair()
                        .id(run_id.to_string())
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn get_run_pair(&self, run_id: &RunId, pair_id: &PairId) -> Result<PairRecord> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_run_pair()
                    .id(run_id.to_string())
                    .pair_id(*pair_id)
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn end_run_pair(&self, run_id: &RunId, pair_id: &PairId) -> Result<PairRecord> {
        let response = self
            .send_api(|client| async move {
                client
                    .end_run_pair()
                    .id(run_id.to_string())
                    .pair_id(*pair_id)
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn send_run_pair_message(
        &self,
        run_id: &RunId,
        pair_id: &PairId,
        request: PairMessageRequest,
    ) -> Result<PairMessageRecord> {
        let body = request;
        let response = self
            .send_api(|client| {
                let body = body.clone();
                async move {
                    client
                        .send_run_pair_message()
                        .id(run_id.to_string())
                        .pair_id(*pair_id)
                        .body(body)
                        .send()
                        .await
                }
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn get_run_pair_transcript(
        &self,
        run_id: &RunId,
        pair_id: &PairId,
        since_seq: Option<u32>,
        limit: Option<u32>,
    ) -> Result<PairTranscriptResponse> {
        let response = self
            .send_api(|client| async move {
                let mut builder = client
                    .get_run_pair_transcript()
                    .id(run_id.to_string())
                    .pair_id(*pair_id);
                if let Some(since_seq) = since_seq.and_then(non_zero_u64_from_u32) {
                    builder = builder.since_seq(since_seq);
                }
                if let Some(limit) = limit.and_then(non_zero_u64_from_u32) {
                    builder = builder.limit(limit);
                }
                builder.send().await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn archive_run(&self, run_id: &RunId) -> Result<Run> {
        let response = self
            .send_api(
                |client| async move { client.archive_run().id(run_id.to_string()).send().await },
            )
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn unarchive_run(&self, run_id: &RunId) -> Result<Run> {
        let response = self
            .send_api(
                |client| async move { client.unarchive_run().id(run_id.to_string()).send().await },
            )
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn list_store_runs(&self) -> Result<Vec<Run>> {
        self.list_store_runs_filtered(StoreRunFilter::none()).await
    }

    pub async fn list_store_runs_by_parent(&self, parent_id: RunId) -> Result<Vec<Run>> {
        self.list_store_runs_filtered(StoreRunFilter {
            parent_id: Some(parent_id),
            ..StoreRunFilter::none()
        })
        .await
    }

    /// The strict run-store listing with server-side filters
    /// (denkhaus/work#227): the filters ride the request, so the server
    /// answers with the caller's slice instead of the whole inventory.
    pub async fn list_store_runs_filtered(&self, filter: StoreRunFilter) -> Result<Vec<Run>> {
        let mut all_runs = Vec::new();
        let mut offset = 0_u64;
        let limit = 100_u64;
        let parent_id = filter.parent_id.map(|run_id| run_id.to_string());
        let in_flight = filter.in_flight;
        let repository = filter.repository;
        let pull_request_state = filter.pull_request_state;

        loop {
            let response = self
                .send_api(|client| {
                    let parent_id = parent_id.clone();
                    let repository = repository.clone();
                    async move {
                        let mut request = client
                            .list_runs()
                            .page_limit(limit)
                            .page_offset(offset)
                            .include_archived(true);
                        if let Some(parent_id) = parent_id {
                            request = request.parent_id(parent_id);
                        }
                        if in_flight {
                            request = request.in_flight(true);
                        }
                        if let Some(repository) = repository {
                            request = request.repository(repository);
                        }
                        if let Some(state) = pull_request_state {
                            request = request.pull_request_state(state);
                        }
                        request.send().await
                    }
                })
                .await?;
            let parsed = response.into_inner();
            let batch = parsed
                .data
                .into_iter()
                .map(convert_type)
                .collect::<Result<Vec<_>>>()?;
            let batch_len = batch.len() as u64;
            all_runs.extend(batch);

            if !parsed.meta.has_more || batch_len == 0 {
                break;
            }
            offset += batch_len;
        }

        Ok(all_runs)
    }

    /// Enumerate runs of one workflow slug, newest first, including
    /// archived runs. Used by the ADR-0011 revisor bookkeeping tool.
    /// `repository` scopes results to one repository label
    /// (`owner/repository`) server-side, before pagination.
    pub async fn list_runs_of_workflow(
        &self,
        workflow: &str,
        repository: Option<&str>,
        created_since: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<Run>> {
        let mut all_runs = Vec::new();
        let mut offset = 0_u64;
        let limit = 100_u64;

        loop {
            let response = self
                .send_api(|client| async move {
                    client
                        .list_runs()
                        .page_limit(limit)
                        .page_offset(offset)
                        .include_archived(true)
                        .send()
                        .await
                })
                .await?;
            let parsed = response.into_inner();
            let batch = parsed
                .data
                .into_iter()
                .map(convert_type)
                .collect::<Result<Vec<Run>>>()?
                .into_iter()
                // Petri's API has no workflow/repository/createdSince
                // query params; the fork helper keeps its contract by
                // filtering client-side over the archived pages.
                .filter(|run: &Run| {
                    (run.workflow.slug.as_deref() == Some(workflow)
                        || run.workflow.name.as_deref() == Some(workflow))
                        && repository.is_none_or(|repo| {
                            run.repository
                                .as_ref()
                                .is_some_and(|r| r.name.as_str() == repo)
                        })
                        && created_since.is_none_or(|since| run.timestamps.created_at >= since)
                })
                .collect::<Vec<_>>();
            let batch_len = batch.len() as u64;
            all_runs.extend(batch);

            if !parsed.meta.has_more || batch_len == 0 {
                break;
            }
            offset += batch_len;
        }

        Ok(all_runs)
    }

    /// The run listing the `ps` surfaces, fetched leniently (work#1437):
    /// pages arrive as raw JSON and decode per row, so one server-side
    /// drift — a status kind or field this build does not know —
    /// degrades to an [`UndecodableRunRow`] placeholder instead of
    /// failing the whole listing. The strict [`Client::list_store_runs`]
    /// stays for callers that must have every row typed.
    pub async fn list_store_runs_lenient(&self) -> Result<RunListing> {
        let mut listing = RunListing::default();
        let mut pager = self.run_listing_pager(None);

        while let Some(page) = pager.next_page(usize::MAX).await? {
            listing.runs.extend(page.listing.runs);
            listing.undecodable.extend(page.listing.undecodable);
        }

        Ok(listing)
    }

    /// The child-run listing for one parent, fetched leniently — the
    /// per-row degradation of [`Client::list_store_runs_lenient`].
    pub async fn list_store_runs_lenient_by_parent(&self, parent_id: RunId) -> Result<RunListing> {
        let mut listing = RunListing::default();
        let mut pager = self.run_listing_pager(Some(parent_id));

        while let Some(page) = pager.next_page(usize::MAX).await? {
            listing.runs.extend(page.listing.runs);
            listing.undecodable.extend(page.listing.undecodable);
        }

        Ok(listing)
    }

    /// One raw page of `GET /api/v1/runs` (work#1437): the same door the
    /// strict listing uses, built off the base URL with an absolute
    /// path join the way the generated client does (so a base that
    /// already carries `/api/v1` does not double it), and decoded only
    /// down to the envelope so the rows can lenient-decode one by one.
    #[expect(
        clippy::disallowed_types,
        reason = "Client builds raw server API request URLs for wire transit; logging redaction is handled at log boundaries."
    )]
    async fn fetch_raw_run_page(
        &self,
        limit: usize,
        offset: usize,
        parent_id: Option<&str>,
    ) -> Result<RawRunPage> {
        let base_url = self.base_url();
        let mut url = fabro_http::Url::parse(&base_url)
            .with_context(|| format!("invalid server base URL {base_url}"))?
            .join("/api/v1/runs")
            .with_context(|| format!("cannot build the run-listing URL from {base_url}"))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("page[limit]", &limit.to_string());
            pairs.append_pair("page[offset]", &offset.to_string());
            pairs.append_pair("include_archived", "true");
            // The order is pinned, not inherited from the server default:
            // a caller capping its table stops paging on the strength of
            // it (work#1413).
            pairs.append_pair("sort", "created_at");
            pairs.append_pair("direction", "desc");
            if let Some(parent_id) = parent_id {
                pairs.append_pair("parent_id", parent_id);
            }
        }

        let response = self
            .send_http(|http_client| {
                let url = url.clone();
                async move {
                    http_client
                        .get(url)
                        .header(ACCEPT, "application/json")
                        .send()
                        .await
                }
            })
            .await?;
        response
            .json::<RawRunPage>()
            .await
            .context("server returned invalid JSON for the run listing")
    }

    pub async fn link_run_parent(&self, child_id: &RunId, parent_id: &RunId) -> Result<Run> {
        let body = types::UpdateRunParentRequest {
            parent_id: parent_id.to_string(),
        };
        let response = self
            .send_api(|client| async move {
                client
                    .link_run_parent()
                    .id(child_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn unlink_run_parent(&self, child_id: &RunId) -> Result<Run> {
        let response = self
            .send_api(|client| async move {
                client
                    .unlink_run_parent()
                    .id(child_id.to_string())
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn retrieve_run(&self, run_id: &RunId) -> Result<Run> {
        let response = self
            .send_api(
                |client| async move { client.retrieve_run().id(run_id.to_string()).send().await },
            )
            .await?;
        convert_type(response.into_inner())
    }

    /// Set a run's title (fabro-9711/ADR-0030): the agent-refined half of
    /// the update-run endpoint. The server normalizes exactly like the
    /// user-facing patch.
    pub async fn update_run_title(&self, run_id: &RunId, title: &str) -> Result<Run> {
        // The generated newtype enforces the API's 100-char cap; the tool
        // path already rejects over-cap titles via
        // normalize_explicit_run_title, so this only guards non-tool
        // callers. The context names the actual length for the same
        // one-refusal-is-enough ergonomics (denkhaus/work#1075).
        let char_count = title.chars().count();
        let title = title
            .parse::<types::UpdateRunRequestTitle>()
            .with_context(|| {
                format!(
                    "run title exceeds the {}-character limit: {char_count} characters",
                    fabro_types::MAX_RUN_TITLE_CHARS
                )
            })?;
        let response = self
            .send_api(|client| async move {
                client
                    .update_run()
                    .id(run_id.to_string())
                    .body(types::UpdateRunRequest { title })
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    /// Mark one orchestration field of a run (ADR-0039 stage D): the
    /// verdict write door. The caller's own run (the worker principal)
    /// is the writer; the server's workflow allowlist binds each gear's
    /// workflow to exactly one field.
    pub async fn mark_run_orchestration(
        &self,
        run_id: &RunId,
        field: fabro_types::OrchestrationField,
        verdict: fabro_types::OrchestrationVerdict,
    ) -> Result<types::RunOrchestrationMarkResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .mark_run_orchestration()
                    .id(run_id.to_string())
                    .body(types::RunOrchestrationMarkRequest { field, verdict })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Every configured work-item project (ADR-0032).
    pub async fn list_work_projects(&self) -> Result<Vec<types::WorkProject>> {
        let response = self
            .send_api(|client| async move { client.list_work_projects().send().await })
            .await?;
        Ok(response.into_inner().data)
    }

    /// The run-resolve door (denkhaus/work#2081): settle another run's
    /// resumable park to the terminal verdict its own recorded conclusion
    /// named. The server enforces the `run_resolve` grant (ADR-0052), the
    /// park shape, and the no-live-process guard; a terminal target
    /// answers idempotently (`park_settled: false`).
    pub async fn resolve_parked_run(&self, run_id: &RunId) -> Result<types::RunResolveResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .resolve_parked_run()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// One configured work-item project. The host CLI needs the row itself
    /// to compose short item selectors and to translate lanes into the
    /// project's lane labels before a create.
    pub async fn retrieve_work_project(&self, project_id: &str) -> Result<types::WorkProject> {
        let response = self
            .send_api(|client| async move {
                client
                    .retrieve_work_project()
                    .project_id(project_id.to_string())
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    /// Create or replace a work project's tracker configuration
    /// (fabro-f1a9: the settings-declared registry's runbook hammer).
    pub async fn upsert_work_project(
        &self,
        project_id: &str,
        request: types::WorkProjectUpsertRequest,
    ) -> Result<types::WorkProject> {
        let response = self
            .send_api(|client| async move {
                client
                    .upsert_work_project()
                    .project_id(project_id.to_string())
                    .body(request)
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    /// Delete a work project and everything scoped to it
    /// (denkhaus/work#1832). The server refuses with `409` while the
    /// project holds a live claim and leaves the tracker repository
    /// untouched.
    pub async fn delete_work_project(&self, project_id: &str) -> Result<()> {
        self.send_api(|client| async move {
            client
                .delete_work_project()
                .project_id(project_id.to_string())
                .send()
                .await
        })
        .await?;
        Ok(())
    }

    /// The atomic next-item grant: the server picks the highest-priority
    /// free item of the project's lane and grants it to `run_id`.
    pub async fn claim_next_work_item(
        &self,
        project_id: &str,
        run_id: &RunId,
        lane: &str,
    ) -> Result<types::WorkClaimNextResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .claim_next_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkClaimNextRequest {
                        lane:   lane.to_string(),
                        run_id: run_id.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Grant one specific item to a run (the goal-named fast path):
    /// the server refuses when another live claim holds the item.
    pub async fn grant_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &RunId,
        lane: &str,
    ) -> Result<types::WorkClaimGrantResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .grant_work_claim()
                    .project_id(project_id.to_string())
                    .body(types::WorkClaimGrantRequest {
                        item_key: item_key.to_string(),
                        lane:     lane.to_string(),
                        run_id:   run_id.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Edit an item's title and/or body in place (spec corrections reach
    /// every later reader).
    pub async fn update_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        title: Option<&str>,
        body: Option<&str>,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .update_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemUpdateRequest {
                        item_key: item_key.to_string(),
                        title:    title.map(str::to_string),
                        body:     body.map(str::to_string),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// One page of the project's work items: per-`state` enumeration
    /// (`open` by default; `all` is the census read, work#1476) when
    /// `query` is absent, title+body text search including closed items
    /// when it is set (the duplicate check before filing needs the
    /// closed half). Optionally lane-filtered and limit-capped (the API
    /// clamps 1..=100), with a raw `label` filter beside the
    /// project/lane labels, a 1-based `page` (denkhaus/work#1001), and
    /// the cursor walk: pass the previous response's `next_cursor` as
    /// `cursor` for the following page (work#1476). Returns the full
    /// envelope — `data`, `total`, `next_cursor` — so a walker sees the
    /// next token; `data` alone is the item list.
    pub async fn list_work_items(
        &self,
        project_id: &str,
        lane: Option<&str>,
        limit: Option<u32>,
        query: Option<&str>,
        label: Option<&str>,
        state: Option<&str>,
        page: Option<u32>,
        cursor: Option<&str>,
        blocked: Option<bool>,
        ready: Option<bool>,
    ) -> Result<types::WorkItemListResponse> {
        let state = state
            .map(str::parse::<types::ListWorkItemsState>)
            .transpose()
            .map_err(|err| anyhow::anyhow!("unknown work-item state: {err}"))?;
        if blocked == Some(true) && ready == Some(true) {
            anyhow::bail!("blocked and ready are mutually exclusive — pick one view");
        }
        let response = self
            .send_api(|client| async move {
                let mut request = client.list_work_items().project_id(project_id.to_string());
                if let Some(lane) = lane {
                    request = request.lane(lane.to_string());
                }
                if let Some(limit) = limit {
                    request = request.limit(limit);
                }
                if let Some(query) = query {
                    request = request.query(query.to_string());
                }
                if let Some(label) = label {
                    request = request.label(label.to_string());
                }
                if let Some(state) = state {
                    request = request.state(state);
                }
                if let Some(page) = page {
                    request = request.page(page);
                }
                if let Some(cursor) = cursor {
                    request = request.cursor(cursor.to_string());
                }
                if let Some(blocked) = blocked {
                    request = request.blocked(blocked);
                }
                if let Some(ready) = ready {
                    request = request.ready(ready);
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// One work item by its provider-stable key.
    pub async fn retrieve_work_item(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .retrieve_work_item()
                    .project_id(project_id.to_string())
                    .item_key(item_key.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// A work item's closure radius (ADR-0038 read door, ADR-0039 stage
    /// D): the item beside the open work items linked to the
    /// observations of its runs — the same computation the close gate
    /// enforces.
    pub async fn work_item_radius(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<types::WorkItemRadiusResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_work_item_radius()
                    .project_id(project_id.to_string())
                    .item_key(item_key.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// A work item's comments, oldest first (ADR-0039 stage D part 2,
    /// denkhaus/work#1107): the comment READ verb — the answer channel
    /// a parked run's fork travels back on.
    pub async fn work_item_comments(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<types::WorkItemCommentList> {
        let response = self
            .send_api_with_budget(
                // The door's own latency budget (denkhaus/work#1854):
                // two forge round trips with backoff plus a
                // comment-heavy body transfer outgrow the 30s
                // control-plane default.
                Some(WORK_COMMENTS_REQUEST_TIMEOUT),
                |client| async move {
                    client
                        .list_work_item_comments()
                        .project_id(project_id.to_string())
                        .item_key(item_key.to_string())
                        .send()
                        .await
                },
            )
            .await?;
        Ok(response.into_inner())
    }

    /// The comment WRITE verb (denkhaus/work#1753, ADR-0056): post one
    /// comment on a work item through the server-side tracker-provider
    /// write. The server appends the mandatory machine-readable
    /// provenance block naming the acting principal before the comment
    /// reaches the tracker — the body the caller sends is prose, the
    /// marking is the door's.
    pub async fn work_item_comment_create(
        &self,
        project_id: &str,
        item_key: &str,
        body: &str,
    ) -> Result<()> {
        // The wire newtype enforces the spec's minLength 1 (a blank body
        // is refused at the edge, before the request is even built).
        let wire_body = body.to_string().parse().map_err(|err| {
            ::anyhow::anyhow!("the comment body does not satisfy the wire constraint: {err}")
        })?;
        let response = self
            .send_api(|client| async move {
                client
                    .create_work_item_comment()
                    .project_id(project_id.to_string())
                    .item_key(item_key.to_string())
                    .body(types::WorkItemCommentCreateRequest { body: wire_body })
                    .send()
                    .await
            })
            .await?;
        // The door answers 204 No Content; consume the response so the
        // transport's success is the function's success, then return the
        // unit the write promises.
        drop(response);
        Ok(())
    }

    /// The adjudication queue (ADR-0039 stage D read door): terminal runs
    /// whose latest verdict on the field is not settled, optionally
    /// narrowed to one workflow, each entry decorated with the work item
    /// and project of the run's latest claim. A settled `verdict`
    /// (stage E) flips the join: exactly the runs settled on that
    /// verdict list — the closing pass reads closable = enabled. The
    /// optional `requires` pair (work#1126) restricts the anti-join to
    /// runs whose latest verdict on the OTHER field IS the named one —
    /// the merger's worklist is closable anti-join + merge = enabled.
    pub async fn run_queue(
        &self,
        field: fabro_types::OrchestrationField,
        workflow: Option<&str>,
        verdict: Option<fabro_types::OrchestrationVerdict>,
        requires: Option<(
            fabro_types::OrchestrationField,
            fabro_types::OrchestrationVerdict,
        )>,
    ) -> Result<types::RunQueueList> {
        let workflow = workflow.map(str::to_string);
        let response = self
            .send_api(|client| async move {
                let mut request = client.list_run_queue().field(match field {
                    fabro_types::OrchestrationField::Merge => types::ListRunQueueField::Merge,
                    fabro_types::OrchestrationField::Closable => types::ListRunQueueField::Closable,
                });
                if let Some(workflow) = workflow {
                    request = request.workflow(workflow);
                }
                if let Some(verdict) = verdict {
                    request = request.verdict(match verdict {
                        fabro_types::OrchestrationVerdict::Enabled => {
                            types::ListRunQueueVerdict::Enabled
                        }
                        fabro_types::OrchestrationVerdict::Refused => {
                            types::ListRunQueueVerdict::Refused
                        }
                        fabro_types::OrchestrationVerdict::Verified => {
                            types::ListRunQueueVerdict::Verified
                        }
                        // Pending is absence (never a settled filter) and
                        // parked is the default anti-join queue — the CLI
                        // and tool twins refuse both before this layer.
                        fabro_types::OrchestrationVerdict::Parked => {
                            unreachable!(
                                "the settled-verdict filter accepts enabled, refused, or verified"
                            )
                        }
                    });
                }
                if let Some((other_field, required_verdict)) = requires {
                    // Pattern-constrained by construction: both halves are
                    // typed enums whose wire forms the pattern names.
                    let pair = format!("{other_field}={required_verdict}");
                    request = request.requires(
                        pair.parse::<types::ListRunQueueRequires>()
                            .expect("a typed field/verdict pair always satisfies the pattern"),
                    );
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The merger's merge door (ADR-0039 stage E): merge the target
    /// run's pull request server-side. The server enforces the merger
    /// workflow allowlist and the merge:enabled verdict; a conflict
    /// surfaces as an error carrying the merge_conflict code.
    pub async fn run_merge(&self, run_id: &RunId) -> Result<types::RunMergeResponse> {
        let response = self
            .send_api(
                |client| async move { client.merge_run().id(run_id.to_string()).send().await },
            )
            .await?;
        Ok(response.into_inner())
    }

    /// The merger's resolve push door (ADR-0047): land a resolution
    /// commit on the target run's own branch server-side. The server
    /// enforces the merger workflow allowlist, the `fabro/run/<id>`
    /// branch scope, and the fast-forward rule; a refused push surfaces
    /// as an error carrying the door's refusal code. The call carries
    /// the door's own transfer budget (denkhaus/work#2073), not the
    /// control-plane default.
    pub async fn push_run_resolution(
        &self,
        run_id: &RunId,
        commit: &str,
    ) -> Result<types::RunPushResolutionResponse> {
        let response = self
            .send_api_with_budget(
                // The door's own transfer budget (denkhaus/work#2073):
                // bundling out of the sandbox, the scratch fetches, and
                // the forge push are object-transfer latency, not a
                // 30s control-plane read.
                Some(RESOLVE_PUSH_REQUEST_TIMEOUT),
                |client| async move {
                    client
                        .push_run_resolution()
                        .id(run_id.to_string())
                        .body(types::RunPushResolutionRequest {
                            commit: commit.to_string(),
                        })
                        .send()
                        .await
                },
            )
            .await?;
        Ok(response.into_inner())
    }

    /// The session pull request resolve door (denkhaus/work#1869): land
    /// a resolution commit on a label-admitted pull request's head
    /// branch server-side. The server enforces the resolve_push grant,
    /// the open + merge:enabled admission, the branch scope (never the
    /// base branch, never fabro/run/), and the fast-forward rule; a
    /// refused push surfaces as an error carrying the door's refusal
    /// code. The call carries the door's own transfer budget
    /// (denkhaus/work#2073): the landing is the run door's shared
    /// object transfer.
    pub async fn push_pull_request_resolution(
        &self,
        pull_request: &str,
        repo: &str,
        commit: &str,
    ) -> Result<types::PullRequestPushResolutionResponse> {
        let response = self
            .send_api_with_budget(
                // The doors share `land_resolution_for` — the same
                // bundle-out-of-sandbox, scratch-fetch, and push
                // latency (denkhaus/work#2073).
                Some(RESOLVE_PUSH_REQUEST_TIMEOUT),
                |client| async move {
                    client
                        .push_pull_request_resolution()
                        .id(pull_request.to_string())
                        .body(types::PullRequestPushResolutionRequest {
                            repo:   repo.to_string(),
                            commit: commit.to_string(),
                        })
                        .send()
                        .await
                },
            )
            .await?;
        Ok(response.into_inner())
    }

    /// A run's observation records in seq order (ADR-0039 stage D read
    /// door): the facts its stages recorded, with the category that
    /// routes adjudication.
    pub async fn list_run_observations(&self, run_id: &RunId) -> Result<types::RunObservationList> {
        let response = self
            .send_api(|client| async move {
                client
                    .list_run_observations()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// File a work item (ADR-0032) — and, when observation references
    /// ride the call, link the item to them in the same request
    /// (ADR-0044: filing IS linking; the server writes the link rows
    /// beside the tracker create, idempotently). `lane` is the NAME of
    /// a lane the project declares (denkhaus/work#2154): the server
    /// resolves it to the lane label and refuses an unknown one; `None`
    /// files the item into no lane unless `labels` carries one.
    pub async fn create_work_item(
        &self,
        project_id: &str,
        title: &str,
        body: &str,
        labels: Vec<String>,
        lane: Option<&str>,
        observations: Vec<types::ObservationRef>,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .create_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemCreateRequest {
                        body: body.to_string(),
                        labels,
                        lane: lane.map(str::to_string),
                        title: title.to_string(),
                        observations,
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The triager's decision door (ADR-0044): record one triage
    /// decision on one observation record, keyed to its (run, seq)
    /// identity. `no_filing` — no work item is warranted; the feed
    /// derives `reviewed`. `link_existing` — an already-filed item
    /// carries the finding; the link row is written beside the decision.
    pub async fn manage_observation(
        &self,
        run_id: &str,
        seq: u64,
        action: &str,
        reason: &str,
        project: Option<&str>,
        item_key: Option<&str>,
    ) -> Result<types::ObservationManageResponse> {
        let action = action
            .parse::<types::ObservationManageRequestAction>()
            .map_err(|err| anyhow::anyhow!("unknown triage action '{action}': {err}"))?;
        let response = self
            .send_api(|client| async move {
                client
                    .manage_observation()
                    .body(types::ObservationManageRequest {
                        run_id: run_id.to_string(),
                        seq: seq.cast_signed(),
                        action,
                        reason: reason.to_string(),
                        project_id: project.filter(|id| !id.is_empty()).map(str::to_string),
                        item_key: item_key.filter(|key| !key.is_empty()).map(str::to_string),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The global observations feed (ADR-0039 stage D): every run's
    /// observation records in one server-paged listing with the derived
    /// triage state — the triager's worklist read (ADR-0044).
    pub async fn list_global_observations(
        &self,
        category: Option<&str>,
        triage: Option<&str>,
        run_id: Option<&str>,
        query: Option<&str>,
        sort: Option<&str>,
        limit: u32,
        page: u32,
    ) -> Result<types::GlobalObservationList> {
        let category = category
            .map(str::parse::<types::ListObservationsCategory>)
            .transpose()
            .map_err(|err| anyhow::anyhow!("unknown observation category: {err}"))?;
        let triage = triage
            .map(str::parse::<types::ListObservationsTriage>)
            .transpose()
            .map_err(|err| anyhow::anyhow!("unknown triage state: {err}"))?;
        let sort = sort
            .map(str::parse::<types::ListObservationsSort>)
            .transpose()
            .map_err(|err| anyhow::anyhow!("unknown sort key: {err}"))?;
        let response = self
            .send_api(|client| async move {
                let mut builder = client.list_observations().limit(limit).page(page);
                if let Some(category) = category {
                    builder = builder.category(category);
                }
                if let Some(triage) = triage {
                    builder = builder.triage(triage);
                }
                if let Some(run_id) = run_id {
                    builder = builder.run(run_id.to_string());
                }
                if let Some(query) = query {
                    builder = builder.q(query.to_string());
                }
                if let Some(sort) = sort {
                    builder = builder.sort(sort);
                }
                builder.send().await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Move a work item to a declared lane, or clear its lane
    /// (`lane` `None` unlans the item — denkhaus/work#1065).
    pub async fn lane_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        lane: Option<&str>,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .lane_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemLaneRequest {
                        item_key: item_key.to_string(),
                        lane:     lane.map(str::to_string),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Set a work item's priority (0-4), swapping its `prio:pN` label
    /// (denkhaus/work#1414) — user-only, the lane-move posture.
    pub async fn priority_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        priority: u8,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .priority_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemPriorityRequest {
                        item_key: item_key.to_string(),
                        priority: i64::from(priority),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Re-lane an unambiguously misrouted work item to the operator
    /// queue (denkhaus/work#2154, operator decision 2026-12-12): the
    /// run re-lane door — the placement is fixed server-side (no lane,
    /// the `ops` topic label on), a locked item is refused, and the
    /// mandatory `evidence` sentence lands as the audit comment.
    pub async fn relane_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        evidence: &str,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .relane_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemRelaneRequest {
                        item_key: item_key.to_string(),
                        evidence: evidence.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Place the operator lock on a work item (denkhaus/work#1420): a
    /// locked item is not grantable by the claim pool or the grant door;
    /// the lane stays untouched.
    pub async fn lock_work_item(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .lock_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemLockRequest {
                        item_key: item_key.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Lift the operator lock from a work item (denkhaus/work#1420):
    /// the item becomes grantable again.
    pub async fn unlock_work_item(
        &self,
        project_id: &str,
        item_key: &str,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .unlock_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemLockRequest {
                        item_key: item_key.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Add a Blocked-By dependency edge (denkhaus/work#1682): the item
    /// is not claimable while the blocker is open (the close door stays
    /// free — enforcement is hard on claim only).
    pub async fn block_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        blocked_by: &str,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .block_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemBlockRequest {
                        item_key:   item_key.to_string(),
                        blocked_by: blocked_by.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Remove a Blocked-By dependency edge (denkhaus/work#1682): the
    /// item becomes grantable again (claim-only enforcement; the close
    /// door was never gated).
    pub async fn unblock_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        blocked_by: &str,
    ) -> Result<types::WorkItem> {
        let response = self
            .send_api(|client| async move {
                client
                    .unblock_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemBlockRequest {
                        item_key:   item_key.to_string(),
                        blocked_by: blocked_by.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// List a project's Blocked-By dependency edges (denkhaus/work#1682),
    /// ordered by blocked key then blocking key.
    pub async fn list_work_item_edges(
        &self,
        project_id: &str,
    ) -> Result<types::WorkItemEdgeListResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .list_work_item_edges()
                    .project_id(project_id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Refresh the materialized work-item view (ADR-0050): force-load
    /// from the forge and re-materialize — one item when `item_key`
    /// names it, the project's whole universe when it is `None`. The
    /// explicit door for foreign edits made directly at the forge.
    pub async fn refresh_work_items(
        &self,
        project_id: &str,
        item_key: Option<&str>,
    ) -> Result<types::WorkItemRefreshResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .refresh_work_item_view()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemRefreshRequest {
                        item_key: item_key.map(str::to_string),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Close a work item with a reason comment. `force` overrides an
    /// open closure radius (ADR-0038); the response carries the closed
    /// item and the overridden open items. Whether work was done is
    /// never inferred from the item body's prose format (work#1776).
    pub async fn close_work_item(
        &self,
        project_id: &str,
        item_key: &str,
        reason: &str,
        force: bool,
    ) -> Result<types::WorkItemCloseResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .close_work_item()
                    .project_id(project_id.to_string())
                    .body(types::WorkItemCloseRequest {
                        item_key: item_key.to_string(),
                        reason:   reason.to_string(),
                        force:    Some(force),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Link a work item to an observation record by its (runId, seq)
    /// identity (ADR-0038) — the user-only backfill/bench surface;
    /// idempotent, the outcome names `already_linked`. Seq starts at 1
    /// (append-only per run); zero is refused locally.
    pub async fn link_work_item_observation(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &str,
        seq: u64,
    ) -> Result<types::WorkObservationLinkResponse> {
        let seq = Self::nonzero_seq(seq)?;
        let response = self
            .send_api(|client| async move {
                client
                    .link_work_item_observation()
                    .project_id(project_id.to_string())
                    .body(types::WorkObservationLinkRequest {
                        item_key: item_key.to_string(),
                        run_id: run_id.to_string(),
                        seq,
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Remove one work-item observation link; `removed` is false for an
    /// absent pair, never an error.
    pub async fn unlink_work_item_observation(
        &self,
        project_id: &str,
        item_key: &str,
        run_id: &str,
        seq: u64,
    ) -> Result<types::WorkObservationUnlinkResponse> {
        let seq = Self::nonzero_seq(seq)?;
        let response = self
            .send_api(|client| async move {
                client
                    .unlink_work_item_observation()
                    .project_id(project_id.to_string())
                    .body(types::WorkObservationLinkRequest {
                        item_key: item_key.to_string(),
                        run_id: run_id.to_string(),
                        seq,
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The observation seq wire type is non-zero (append-only from 1);
    /// zero is refused before the call, with the invariant named.
    fn nonzero_seq(seq: u64) -> Result<std::num::NonZeroU64> {
        std::num::NonZeroU64::new(seq).ok_or_else(|| {
            anyhow::anyhow!("observation seq starts at 1 — the record identity is append-only")
        })
    }

    /// The project's live claims — the queue view the host reads instead of
    /// scanning run PRs: granted, active and awaiting_merge claims with the
    /// item, the run, the lane and the claim's PR url.
    pub async fn list_work_claims(&self, project_id: &str) -> Result<Vec<types::WorkClaim>> {
        let response = self
            .send_api(|client| async move {
                client
                    .list_work_claims()
                    .project_id(project_id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner().data)
    }

    /// Release a claim back to the queue.
    pub async fn release_work_claim(
        &self,
        claim_id: &str,
        reason: &str,
    ) -> Result<types::WorkClaim> {
        let claim_id = claim_id
            .parse::<::uuid::Uuid>()
            .context("claim id must be a UUID")?;
        let response = self
            .send_api(move |client| async move {
                client
                    .release_work_claim()
                    .claim_id(claim_id)
                    .body(types::WorkClaimReleaseRequest {
                        reason: reason.to_string(),
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The run's checkpoint timeline, and where it was forked from.
    pub async fn run_timeline(&self, run_id: &RunId) -> Result<types::RunTimelineResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_run_timeline()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Fork the run at a checkpoint into a new run, started in resume mode.
    /// `force` fires through a provider credential-readiness miss
    /// (fabro-f93b).
    pub async fn fork_run(
        &self,
        run_id: &RunId,
        request: types::ForkRequest,
        force: bool,
    ) -> Result<types::ForkResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .fork_run()
                    .id(run_id.to_string())
                    .force(force)
                    .body(request)
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Rewind the run to a checkpoint: a fork that archives and supersedes
    /// the source. The status says whether the archive succeeded (200) or
    /// the new run was made without it (207). `force` fires through a
    /// provider credential-readiness miss (fabro-f93b).
    pub async fn rewind_run(
        &self,
        run_id: &RunId,
        request: types::RewindRequest,
        force: bool,
    ) -> Result<RewindRunResult> {
        let response = self
            .send_api(|client| async move {
                client
                    .rewind_run()
                    .id(run_id.to_string())
                    .force(force)
                    .body(request)
                    .send()
                    .await
            })
            .await?;
        let status = response.status().as_u16();
        Ok(RewindRunResult {
            status,
            response: response.into_inner(),
        })
    }

    /// deadline is the operation boundary.
    pub async fn wait_run(
        &self,
        run_id: &RunId,
        until: types::WaitRunUntil,
        timeout_ms: NonZeroU64,
    ) -> Result<types::RunWaitResult> {
        let response = self
            .send_api_long_poll(|client| async move {
                client
                    .wait_run()
                    .id(run_id.to_string())
                    .until(until)
                    .timeout_ms(timeout_ms)
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// Retry a terminal run from its last checkpoint: the new run. `force`
    /// fires through a provider credential-readiness miss (fabro-f93b).
    pub async fn retry_run(&self, run_id: &RunId, force: bool) -> Result<Run> {
        let response = self
            .send_api(|client| async move {
                client
                    .retry_run()
                    .id(run_id.to_string())
                    .force(force)
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    pub async fn resolve_run(&self, selector: &str) -> Result<Run> {
        let response = self
            .send_api(|client| async move {
                client
                    .resolve_run()
                    .selector(selector.to_string())
                    .send()
                    .await
            })
            .await?;
        convert_type(response.into_inner())
    }

    /// The server-owned live-anchor answer (work#1521): the newest run
    /// that may anchor a run-less Ask-Fabro conversation, or `None` when
    /// the server has no live run. The anchor predicate lives on the
    /// server (`RunLifecycle::is_anchorable`); no client re-derives it.
    pub async fn live_anchor_run(&self) -> Result<Option<Run>> {
        let response = self
            .send_api(|client| async move { client.get_live_anchor_run().send().await })
            .await?;
        Ok(response.into_inner().run)
    }

    pub async fn get_run_state(&self, run_id: &RunId) -> Result<RunProjection> {
        let response = self
            .send_api(
                |client| async move { client.get_run_state().id(run_id.to_string()).send().await },
            )
            .await?;
        convert_type(response.into_inner())
    }

    /// The integrity metadata and live byte stream of `GET
    /// /runs/{id}/snapshot`: the run's snapshot repository as a `git
    /// bundle` of all refs. `sha256` and `bytes` are the proof the server
    /// computed over the COMPLETE bundle before streaming (work#1430); a
    /// consumer that verifies its received bytes against them fails a
    /// truncated transfer loudly instead of salvaging a corrupt bundle.
    pub async fn download_run_snapshot(&self, run_id: &RunId) -> Result<RunSnapshotDownload> {
        let response = self
            .current_state()
            .client
            .get_run_snapshot()
            .id(run_id.to_string())
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(err) => return Err(classify_api_error(err).await.error),
        };
        let sha256 = response
            .headers()
            .get("x-bundle-sha256")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response
            .headers()
            .get("x-bundle-bytes")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let stream = response.into_inner().into_inner();
        Ok(RunSnapshotDownload {
            sha256,
            bytes,
            stream: Box::pin(stream.map(|chunk| chunk.map_err(anyhow::Error::new))),
        })
    }

    pub async fn get_run_logs(&self, run_id: &RunId) -> Result<Option<Vec<u8>>> {
        let response = self
            .current_state()
            .client
            .get_run_logs()
            .id(run_id.to_string())
            .send()
            .await;
        match response {
            Ok(response) => {
                let mut stream = response.into_inner();
                let mut bytes = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(anyhow::Error::new)?;
                    bytes.extend_from_slice(&chunk);
                }
                Ok(Some(bytes))
            }
            Err(err) => {
                let err = classify_api_error(err).await.error;
                if is_not_found_error(&err) {
                    Ok(None)
                } else {
                    Err(err)
                }
            }
        }
    }

    pub async fn create_run_pull_request(
        &self,
        run_id: &RunId,
        force: bool,
        model: Option<String>,
    ) -> Result<fabro_types::PullRequestLink> {
        let mut creation = self
            .request_run_pull_request_creation(run_id, force, model)
            .await?;
        let creation_id = creation.id;
        let deadline = std::time::Instant::now() + PULL_REQUEST_CREATION_POLL_DEADLINE;
        loop {
            match creation.status {
                fabro_types::PullRequestCreationStatus::Pending => {
                    if std::time::Instant::now() >= deadline {
                        bail!(
                            "Pull request creation {creation_id} is still pending after {} \
                             minutes. Check its status with: fabro pr create {run_id}",
                            PULL_REQUEST_CREATION_POLL_DEADLINE.as_secs() / 60
                        );
                    }
                    time::sleep(PULL_REQUEST_CREATION_POLL_INTERVAL).await;
                    creation = self.get_run_pull_request_creation(run_id).await?;
                    if creation.id != creation_id {
                        bail!(
                            "Pull request creation {creation_id} was superseded by {}",
                            creation.id
                        );
                    }
                }
                fabro_types::PullRequestCreationStatus::Succeeded => {
                    return creation.pull_request.ok_or_else(|| {
                        anyhow!(
                            "Pull request creation {} succeeded without a pull request record",
                            creation.id
                        )
                    });
                }
                fabro_types::PullRequestCreationStatus::Failed => {
                    bail!(
                        "Pull request creation failed: {}",
                        creation
                            .error
                            .as_deref()
                            .unwrap_or("the server did not provide an error")
                    );
                }
            }
        }
    }

    pub async fn request_run_pull_request_creation(
        &self,
        run_id: &RunId,
        force: bool,
        model: Option<String>,
    ) -> Result<fabro_types::PullRequestCreation> {
        let body = types::CreateRunPullRequestRequest { force, model };
        let response = self
            .send_api(|client| async move {
                client
                    .create_run_pull_request()
                    .id(run_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        Ok(response.into_inner())
    }

    pub async fn get_run_pull_request_creation(
        &self,
        run_id: &RunId,
    ) -> Result<fabro_types::PullRequestCreation> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_run_pull_request_creation()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        Ok(response.into_inner())
    }

    pub async fn get_run_pull_request(
        &self,
        run_id: &RunId,
    ) -> Result<fabro_types::PullRequestResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_run_pull_request()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        Ok(response.into_inner())
    }

    pub async fn link_run_pull_request(
        &self,
        run_id: &RunId,
        html_url: String,
    ) -> Result<fabro_types::PullRequestLink> {
        let body = types::LinkRunPullRequestRequest { html_url };
        let response = self
            .send_api(|client| async move {
                client
                    .link_run_pull_request()
                    .id(run_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        convert_type(response.into_inner())
    }

    pub async fn unlink_run_pull_request(
        &self,
        run_id: &RunId,
    ) -> Result<fabro_types::PullRequestLink> {
        let response = self
            .send_api(|client| async move {
                client
                    .unlink_run_pull_request()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        convert_type(response.into_inner())
    }

    pub async fn merge_run_pull_request(
        &self,
        run_id: &RunId,
        method: MergeStrategy,
    ) -> Result<types::MergeRunPullRequestResponse> {
        let body = types::MergeRunPullRequestRequest { method };
        let response = self
            .send_api(|client| async move {
                client
                    .merge_run_pull_request()
                    .id(run_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        convert_type(response.into_inner())
    }

    pub async fn close_run_pull_request(
        &self,
        run_id: &RunId,
    ) -> Result<types::CloseRunPullRequestResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .close_run_pull_request()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await
            .map_err(add_pr_upgrade_hint)?;
        convert_type(response.into_inner())
    }

    /// One page of a Petri run's stream: up to `limit` items with
    /// `stream_seq > after`, in order.
    pub async fn list_run_stream_page(
        &self,
        run_id: &RunId,
        after: u64,
        limit: Option<usize>,
    ) -> Result<RunStreamPage> {
        let response = self
            .send_api(|client| async move {
                let mut request = client.list_run_events().id(run_id.to_string()).after(after);
                let page_limit = limit.map(|limit| limit.min(1000));
                if let Some(limit) = page_limit.and_then(non_zero_u64_from_usize) {
                    request = request.limit(limit);
                }
                request.send().await
            })
            .await?;
        let page = response.into_inner();
        Ok(RunStreamPage {
            items:                  page.data,
            has_more:               page.meta.has_more,
            event_contract_version: Some(page.event_contract_version),
        })
    }

    /// At most `max_items` items of a Petri run's stream past `after`, in
    /// order, page by page.
    pub async fn list_run_stream_until(
        &self,
        run_id: &RunId,
        after: u64,
        max_items: usize,
    ) -> Result<Vec<RunStreamItem>> {
        let mut cursor = after;
        let mut all = Vec::new();
        while all.len() < max_items {
            let remaining = max_items - all.len();
            let page = self
                .list_run_stream_page(run_id, cursor, Some(remaining))
                .await?;
            let Some(last) = page.items.last() else {
                break;
            };
            cursor = last.stream_seq;
            let has_more = page.has_more;
            all.extend(page.items);
            if !has_more {
                break;
            }
        }
        all.truncate(max_items);
        Ok(all)
    }

    /// Every item of a Petri run's stream past `after`, page by page.
    pub async fn list_run_stream(&self, run_id: &RunId, after: u64) -> Result<Vec<RunStreamItem>> {
        let mut cursor = after;
        let mut all = Vec::new();
        loop {
            let page = self.list_run_stream_page(run_id, cursor, None).await?;
            let Some(last) = page.items.last() else {
                break;
            };
            cursor = last.stream_seq;
            let has_more = page.has_more;
            all.extend(page.items);
            if !has_more {
                break;
            }
        }
        Ok(all)
    }

    /// The live stream of a Petri run from `after` (the last `stream_seq`
    /// seen; `Some(0)` replays the whole run; `None` starts at the next
    /// unseen item).
    pub async fn attach_run_stream(
        &self,
        run_id: &RunId,
        after: Option<u64>,
    ) -> Result<RunStreamItemStream> {
        let response = self
            .send_api(|client| async move {
                let mut request = client.attach_run_events().id(run_id.to_string());
                if let Some(after) = after {
                    request = request.after(after);
                }
                request.send().await
            })
            .await?;
        Ok(RunStreamItemStream::new(response.into_inner()))
    }

    pub async fn list_run_questions(&self, run_id: &RunId) -> Result<Vec<types::ApiQuestion>> {
        let response = self
            .send_api(|client| async move {
                client
                    .list_run_questions()
                    .id(run_id.to_string())
                    .page_limit(100)
                    .page_offset(0)
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner().data)
    }

    pub async fn submit_run_answer(
        &self,
        run_id: &RunId,
        qid: &str,
        body: types::SubmitAnswerRequest,
    ) -> Result<()> {
        self.send_api(|client| async move {
            client
                .submit_run_answer()
                .id(run_id.to_string())
                .qid(qid)
                .body(body.clone())
                .send()
                .await
        })
        .await?;
        Ok(())
    }

    /// The `fabro_ask_operator` server door (denkhaus/work#2054): post one
    /// operator question onto the run's question surface and get back the
    /// id the answer door and the stream name.
    pub async fn ask_run_operator(
        &self,
        run_id: &RunId,
        body: types::OperatorQuestionAskRequest,
    ) -> Result<types::OperatorQuestionAskResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .ask_run_operator()
                    .id(run_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn write_run_blob(&self, run_id: &RunId, data: &[u8]) -> Result<BlobHash> {
        let response = self
            .send_api(|client| async move {
                client
                    .write_run_blob()
                    .id(run_id.to_string())
                    .body(data.to_vec())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner().hash)
    }

    /// Read one of the run's blobs. A supervisor token reading a diff
    /// patch over the server's supervisor read cap gets the cap refusal
    /// (`supervisor_read_cap`) and this method pages the blob in bounded
    /// `Range` pieces, so one response never exceeds the cap and the
    /// caller still receives the whole blob.
    pub async fn read_run_blob(
        &self,
        run_id: &RunId,
        blob_hash: &BlobHash,
    ) -> Result<Option<Bytes>> {
        let response = self
            .current_state()
            .client
            .read_run_blob()
            .id(run_id.to_string())
            .blob_hash(*blob_hash)
            .send()
            .await;
        match response {
            Ok(response) => {
                let mut stream = response.into_inner();
                let mut bytes = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(anyhow::Error::new)?;
                    bytes.extend_from_slice(&chunk);
                }
                Ok(Some(Bytes::from(bytes)))
            }
            Err(err) => {
                let err = classify_api_error(err).await.error;
                if is_not_found_error(&err) {
                    return Ok(None);
                }
                let Some((total, cap)) = supervisor_read_cap(&err) else {
                    return Err(err);
                };
                let mut bytes = Vec::new();
                let url = format!("{}/api/v1/runs/{run_id}/blobs/{blob_hash}", self.base_url());
                while bytes.len() < total {
                    let start = bytes.len();
                    let end = start.saturating_add(cap).saturating_sub(1).min(total - 1);
                    let range = format!("bytes={start}-{end}");
                    let url = url.clone();
                    let response = self
                        .send_http(move |http_client| {
                            let url = url.clone();
                            let range = range.clone();
                            async move { http_client.get(&url).header(RANGE, &range).send().await }
                        })
                        .await?;
                    let status = response.status();
                    let chunk = response.bytes().await?;
                    let chunk = chunk.to_vec();
                    anyhow::ensure!(
                        status == fabro_http::StatusCode::PARTIAL_CONTENT && !chunk.is_empty(),
                        "the server did not page blob {blob_hash} of run {run_id}: status {status}"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                Ok(Some(Bytes::from(bytes)))
            }
        }
    }

    // ── The Petri run store, as a worker reaches it ──────────────────────
    //
    // Each method is one request and answers with the server's reply as it
    // is: an error carries the store's `code` and `meta` in its `ApiFailure`
    // (see `api_failure_for`), and a transport failure carries none. Retry
    // policy belongs to the store implementation over these calls, not here.

    /// Open the run in the Petri run store for the worker.
    pub async fn open_petri_run(
        &self,
        run_id: &RunId,
        body: types::PetriOpenRequest,
    ) -> Result<types::PetriOpenResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .open_petri_run()
                    .id(run_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// End the worker's writer lease on the run when `owner` still holds it.
    pub async fn release_petri_run(&self, run_id: &RunId, owner: &str) -> Result<()> {
        self.send_api(|client| async move {
            client
                .release_petri_run()
                .id(run_id.to_string())
                .body(types::PetriReleaseRequest {
                    owner: owner.to_string(),
                })
                .send()
                .await
        })
        .await?;
        Ok(())
    }

    /// Append one batch of records to one log of the run. `log` is the log
    /// id as text; the generated client percent-encodes it.
    pub async fn append_petri_records(
        &self,
        run_id: &RunId,
        log: &str,
        body: types::PetriAppendRequest,
    ) -> Result<()> {
        self.send_api(|client| async move {
            client
                .append_petri_records()
                .id(run_id.to_string())
                .log(log)
                .body(body.clone())
                .send()
                .await
        })
        .await?;
        Ok(())
    }

    /// Every record of one log of the run, in `seq` order.
    pub async fn list_petri_records(
        &self,
        run_id: &RunId,
        log: &str,
    ) -> Result<Vec<types::PetriRecord>> {
        let response = self
            .send_api(|client| async move {
                client
                    .list_petri_records()
                    .id(run_id.to_string())
                    .log(log)
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner().records)
    }

    /// Store a blob by content for the run's `owner` and get its digest.
    pub async fn write_petri_blob(
        &self,
        run_id: &RunId,
        owner: &str,
        data: &[u8],
    ) -> Result<BlobHash> {
        let response = self
            .send_api(|client| async move {
                client
                    .write_petri_blob()
                    .id(run_id.to_string())
                    .owner(owner)
                    .body(data.to_vec())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner().hash)
    }

    /// Store one of Fabro's platform records for the run, tied to a Petri
    /// stage when it belongs to one, and get it back as stored.
    pub async fn append_petri_platform_record(
        &self,
        run_id: &RunId,
        body: types::PetriPlatformRecordAppendRequest,
    ) -> Result<types::PetriPlatformRecord> {
        let response = self
            .send_api(|client| async move {
                client
                    .append_petri_platform_record()
                    .id(run_id.to_string())
                    .body(body.clone())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    /// The run's platform records in `seq` order, of one kind when `kind`
    /// names it.
    pub async fn list_petri_platform_records(
        &self,
        run_id: &RunId,
        kind: Option<&str>,
    ) -> Result<Vec<types::PetriPlatformRecord>> {
        let response = self
            .send_api(|client| async move {
                let mut request = client.list_petri_platform_records().id(run_id.to_string());
                if let Some(kind) = kind {
                    request = request.kind(kind);
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner().records)
    }

    /// The blob with this digest, or `None` when the store holds no such
    /// blob. A run the store does not hold is an error.
    pub async fn read_petri_blob(
        &self,
        run_id: &RunId,
        blob_hash: &BlobHash,
    ) -> Result<Option<Bytes>> {
        let response = self
            .current_state()
            .client
            .read_petri_blob()
            .id(run_id.to_string())
            .blob_hash(*blob_hash)
            .send()
            .await;
        match response {
            Ok(response) => {
                let mut stream = response.into_inner();
                let mut bytes = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(anyhow::Error::new)?;
                    bytes.extend_from_slice(&chunk);
                }
                Ok(Some(Bytes::from(bytes)))
            }
            Err(err) => {
                let err = classify_api_error(err).await.error;
                let blob_missing = api_failure_for(&err)
                    .is_some_and(|failure| failure.code.as_deref() == Some("petri_blob_not_found"));
                if blob_missing { Ok(None) } else { Err(err) }
            }
        }
    }

    #[expect(
        clippy::disallowed_types,
        reason = "Client builds raw server API request URLs for wire transit; logging redaction is handled at log boundaries."
    )]
    pub async fn delete_store_run(&self, run_id: &RunId, force: bool) -> Result<()> {
        let base_url = self.base_url();
        let mut url = fabro_http::Url::parse(&base_url)
            .with_context(|| format!("invalid server base URL {base_url}"))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("server base URL cannot accept path segments"))?
            .extend(["api", "v1", "runs", &run_id.to_string()]);
        if force {
            url.query_pairs_mut().append_pair("force", "true");
        }

        self.send_http(|http_client| async move { http_client.delete(url.clone()).send().await })
            .await?;
        Ok(())
    }

    pub async fn list_run_artifacts(&self, run_id: &RunId) -> Result<Vec<types::RunArtifactEntry>> {
        let response = self
            .send_api(|client| async move {
                client
                    .list_run_artifacts()
                    .id(run_id.to_string())
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner().data)
    }

    pub async fn download_stage_artifact(
        &self,
        run_id: &RunId,
        stage_id: &StageId,
        retry: u32,
        filename: &str,
    ) -> Result<Vec<u8>> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_stage_artifact()
                    .id(run_id.to_string())
                    .stage_id(stage_id.to_string())
                    .retry(retry.cast_signed())
                    .filename(filename)
                    .send()
                    .await
            })
            .await?;
        let mut stream = response.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(anyhow::Error::new)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn generate_preview_url(
        &self,
        run_id: &RunId,
        port: u16,
        expires_in_secs: u64,
        signed: bool,
    ) -> Result<types::PreviewUrlResponse> {
        let expires_in_secs = NonZeroU64::new(expires_in_secs)
            .ok_or_else(|| anyhow!("preview expiry must be greater than zero"))?;
        let response = self
            .send_api(|client| async move {
                client
                    .generate_preview_url()
                    .id(run_id.to_string())
                    .body(types::PreviewUrlRequest {
                        expires_in_secs,
                        port: i64::from(port),
                        signed,
                    })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn create_run_ssh_access(
        &self,
        run_id: &RunId,
        ttl_minutes: f64,
    ) -> Result<types::SshAccessResponse> {
        let response = self
            .send_api(|client| async move {
                client
                    .create_run_ssh_access()
                    .id(run_id.to_string())
                    .body(types::SshAccessRequest { ttl_minutes })
                    .send()
                    .await
            })
            .await?;
        Ok(response.into_inner())
    }

    pub async fn list_sandbox_files(
        &self,
        run_id: &RunId,
        path: &str,
        depth: Option<u32>,
    ) -> Result<Vec<types::SandboxFileEntry>> {
        let response = self
            .send_api(|client| async move {
                let mut request = client
                    .list_sandbox_files()
                    .id(run_id.to_string())
                    .path(path);
                if let Some(depth) = depth.and_then(non_zero_u64_from_u32) {
                    request = request.depth(depth);
                }
                request.send().await
            })
            .await?;
        Ok(response.into_inner().data)
    }

    pub async fn get_sandbox_file(&self, run_id: &RunId, path: &str) -> Result<Vec<u8>> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_sandbox_file()
                    .id(run_id.to_string())
                    .path(path)
                    .send()
                    .await
            })
            .await?;
        let mut stream = response.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(anyhow::Error::new)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn get_sandbox_archive(&self, run_id: &RunId, path: &str) -> Result<Vec<u8>> {
        let response = self
            .send_api(|client| async move {
                client
                    .get_sandbox_archive()
                    .id(run_id.to_string())
                    .path(path)
                    .send()
                    .await
            })
            .await?;
        let mut stream = response.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(anyhow::Error::new)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn put_sandbox_file(&self, run_id: &RunId, path: &str, bytes: Vec<u8>) -> Result<()> {
        self.send_api(|client| async move {
            client
                .put_sandbox_file()
                .id(run_id.to_string())
                .path(path)
                .body(bytes.clone())
                .send()
                .await
        })
        .await?;
        Ok(())
    }
}

fn client_state(
    base_url: String,
    http_client: fabro_http::HttpClient,
    bearer_token: Option<String>,
) -> ClientState {
    let client = fabro_api::ApiClient::new_with_client(&base_url, http_client.clone());
    ClientState {
        client,
        http_client,
        bearer_token,
        base_url,
    }
}

fn default_transport_connector(target: ServerTarget) -> TransportConnector {
    TransportConnector::new(move |bearer_token| {
        let target = target.clone();
        async move { connect_target_transport(&target, bearer_token.as_deref()) }
    })
}

fn connect_target_transport(
    target: &ServerTarget,
    bearer_token: Option<&str>,
) -> Result<(fabro_http::HttpClient, String)> {
    if let Some(api_url) = target.as_http_url() {
        let mut builder = fabro_http::HttpClientBuilder::new();
        builder = match bearer_token {
            Some(token) => apply_bearer_token_auth(builder, token)?,
            None => builder,
        };
        let http_client = builder.build()?;
        return Ok((http_client, api_url.to_string()));
    }

    let Some(path) = target.as_unix_socket_path() else {
        bail!("server target must be an http(s) URL or absolute Unix socket path");
    };
    let mut builder = fabro_http::HttpClientBuilder::new()
        .unix_socket(path)
        .no_proxy();
    builder = match bearer_token {
        Some(token) => apply_bearer_token_auth(builder, token)?,
        None => builder,
    };
    // The channel handshake rides every UDS client (work#1043) — one
    // attach site in fabro-http, so no client can drift out of it.
    let builder = fabro_http::with_run_channel_handshake(builder);
    let http_client = builder.build()?;
    Ok((http_client, "http://fabro".to_string()))
}

/// The oldest server API this client speaks over the run channel
/// (ADR-0042 part 4). A FLOOR, not an equality: bump it as part of
/// DELIBERATELY breaking a channel-API change. "0.0" is the
/// mechanism's landing value — nothing is below it; the first bump is
/// the discipline's first exercise.
pub const RUN_CHANNEL_MIN_SERVER: &str = "0.0";

/// One probe per process: the CLI is one process per command, so this
/// is once per client too.
static RUN_CHANNEL_FLOOR_CHECKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Refuses a channel server below the floor, naming both versions.
fn enforce_run_channel_floor(server_version: Option<&str>, floor: &str) -> Result<()> {
    let Some(version) = server_version else {
        bail!(
            "run channel compatibility: the serving server reported no version; this client \
             requires {floor} or newer (ADR-0042) — deploy a server that identifies itself"
        );
    };
    match server_meets_floor(version, floor) {
        Ok(true) => Ok(()),
        Ok(false) => bail!(
            "run channel compatibility: this client requires a server of {floor} or newer; the \
             channel server reports {version} (ADR-0042) — deploy the matching server before \
             running against it"
        ),
        Err(unparsed) => bail!(
            "run channel compatibility: cannot read the serving server's version {unparsed:?} \
             against floor {floor} (ADR-0042)"
        ),
    }
}

/// `server >= floor` on the leading `major.minor`; anything else is an
/// error the caller reports (a floor check never guesses).
fn server_meets_floor(server: &str, floor: &str) -> std::result::Result<bool, String> {
    let parse = |text: &str| -> std::result::Result<(u64, u64), String> {
        let mut parts = text.split('.');
        let major = parts
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(|| text.to_string())?;
        let minor = parts
            .next()
            .and_then(|part| {
                let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
                digits.parse::<u64>().ok()
            })
            .ok_or_else(|| text.to_string())?;
        Ok((major, minor))
    };
    let server_pair = parse(server)?;
    let floor_pair = parse(floor)?;
    Ok(server_pair >= floor_pair)
}

pub fn apply_bearer_token_auth(
    builder: fabro_http::HttpClientBuilder,
    token: &str,
) -> Result<fabro_http::HttpClientBuilder> {
    let mut headers = fabro_http::HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        fabro_http::HeaderValue::from_str(&format!("Bearer {token}"))
            .context("invalid bearer token header value")?,
    );
    Ok(builder.default_headers(headers))
}

fn non_zero_u64_from_u32(value: u32) -> Option<NonZeroU64> {
    NonZeroU64::new(u64::from(value))
}

fn non_zero_u64_from_usize(value: usize) -> Option<NonZeroU64> {
    u64::try_from(value).ok().and_then(NonZeroU64::new)
}

// A 404 without a structured error code means the server didn't know the
// route — PR commands moved server-side in a recent release. Point users at
// an upgrade rather than leaving them with an opaque message. A 404 with a
// code (e.g. no_stored_record) is a normal app-level response and passes
// through unchanged.
fn add_pr_upgrade_hint(err: anyhow::Error) -> anyhow::Error {
    let is_missing_route = api_failure_for(&err).is_some_and(|failure| {
        failure.status == fabro_http::StatusCode::NOT_FOUND && failure.code.is_none()
    });
    if is_missing_route {
        anyhow!(
            "{err}\n\n\
             The fabro server may not support pull request endpoints — `fabro pr` commands \
             moved server-side in a recent release. Upgrade the fabro server."
        )
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    //! # Test-mock conventions
    //!
    //! **Hand-rolled HTTP/TCP mocks must be run-channel-floor-probe
    //! tolerant (work#2053).** Inside every run sandbox — exactly where
    //! `just qualitygate` runs — `FABRO_RUN_CHANNEL_TOKEN` is in the
    //! env, and the first `send_api`-backed call then fires the one-shot
    //! ADR-0042 floor probe as `GET /api/v1/system/info` BEFORE the
    //! test's own request. A mock that answers every request with
    //! 200+JSON deserializes as `SystemInfoResponse` with no version and
    //! the floor refuses, reddening the first request the mock sees.
    //! Give every raw-TCP mock the fails-open shape: answer non-target
    //! requests with a bare 404 (content-length 0, unrecorded, keep
    //! accepting) until the expected request arrives — see
    //! `spawn_run_listing_server`, the refresh, attach-stream, and
    //! comments mocks below.
    //! `raw_tcp_mocks_answer_non_target_requests_with_404` lints this
    //! file for the shape. httpmock servers inherit it for free:
    //! unmatched requests 404 by default.

    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{RUN_CHANNEL_MIN_SERVER, enforce_run_channel_floor, server_meets_floor};

    /// The floor parser: the line's real version shape ("0.362.0-fork.32"
    /// — a pre-release suffix on the minor), a bare major.minor, and the
    /// refusals for garbage and for a server below the floor.
    #[test]
    fn run_channel_floor_compares_major_minor_and_refuses_below() {
        assert!(server_meets_floor("0.362.0-fork.32", "0.0").unwrap());
        assert!(server_meets_floor("0.362.0-fork.32", "0.362").unwrap());
        assert!(server_meets_floor("1.4.0", "0.362").unwrap());
        assert!(!server_meets_floor("0.361.9-fork.31", "0.362").unwrap());
        assert!(!server_meets_floor("0.0", "0.362").unwrap());
        // Floors are major.minor by design: a patch-level floor string
        // truncates to its minor — the discipline bumps majors/minors,
        // never patches.
        assert!(server_meets_floor("0.362.0-fork.32", "0.362.5").unwrap());
        assert!(server_meets_floor("garbage", "0.0").is_err());
        assert!(server_meets_floor("0", "0.0").is_err());
    }

    /// The gate: a floor never demands equality (a NEWER server passes),
    /// a missing version is refused (a channel server must identify),
    /// and the refusal names both versions.
    #[test]
    fn run_channel_floor_gate_names_both_versions() {
        assert!(enforce_run_channel_floor(Some("99.0.0"), "0.362").is_ok());
        assert!(enforce_run_channel_floor(Some("0.362.0-fork.32"), "0.362").is_ok());
        let below = enforce_run_channel_floor(Some("0.361.0"), "0.362").unwrap_err();
        let text = below.to_string();
        assert!(text.contains("0.361.0"), "{text}");
        assert!(text.contains("0.362"), "{text}");
        assert!(enforce_run_channel_floor(None, "0.0").is_err());
        // The landing floor refuses nothing today — the mechanism's
        // first exercise is the first deliberate bump.
        assert!(enforce_run_channel_floor(Some("0.0.1"), RUN_CHANNEL_MIN_SERVER).is_ok());
    }

    /// Source-scan lint for the test-mock convention (work#2053): every
    /// raw-TCP mock response writer in this crate must carry a bare-404
    /// branch nearby. In a run channel the first `send_api` call fires
    /// the one-shot ADR-0042 floor probe (`GET /api/v1/system/info`)
    /// before the test's own request; a mock that 200s the probe with
    /// JSON deserializes as `SystemInfoResponse` with no version and the
    /// floor refuses — the reddening class this lint pins out. The probe
    /// fails open on the 404, so the convention is: each
    /// "HTTP/1.1 200 OK" writer in a hand-rolled mock sits within 30
    /// lines of a "HTTP/1.1 404 Not Found" writer.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a source-scan lint over the crate's own committed files is intentionally \
                  synchronous one-shot I/O, not a Tokio path"
    )]
    fn raw_tcp_mocks_answer_non_target_requests_with_404() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders: Vec<String> = Vec::new();
        let entries =
            std::fs::read_dir(&src).unwrap_or_else(|err| panic!("cannot read {src:?}: {err}"));
        for entry in entries {
            let entry = entry.unwrap();
            if entry.path().extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let path = entry.path();
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("cannot read {path:?}: {err}"));
            let lines: Vec<&str> = source.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                if !line.contains("HTTP/1.1 200 OK") {
                    continue;
                }
                let has_404_nearby = lines
                    .iter()
                    .skip(index.saturating_sub(30))
                    .take(61)
                    .any(|candidate| candidate.contains("HTTP/1.1 404 Not Found"));
                if !has_404_nearby {
                    let file = path.file_name().unwrap().to_string_lossy().to_string();
                    offenders.push(format!("{file}:{}", index + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "raw-TCP mock(s) at {offenders:?} answer with 200 OK but carry no bare-404 \
             branch within 30 lines — every hand-rolled mock must answer the run-channel \
             floor probe (GET /api/v1/system/info) with a bare 404 so the probe fails \
             open (work#2053; see the test-mock conventions at the top of this module)"
        );
    }

    use chrono::Duration as ChronoDuration;
    use fabro_types::{SandboxProviderKind, WorkflowPath};
    use fabro_util::exit;
    use httpmock::Method::{DELETE, GET, POST, PUT};
    use httpmock::{HttpMockResponse, MockServer};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::error::tag_with_failure;
    use crate::{AuthStore, DevTokenEntry};

    fn oauth_entry(login: &str) -> OAuthEntry {
        let now = chrono::Utc::now();
        OAuthEntry {
            access_token:             format!("access-{login}"),
            access_token_expires_at:  now + ChronoDuration::minutes(10),
            refresh_token:            format!("refresh-{login}"),
            refresh_token_expires_at: now + ChronoDuration::days(30),
            subject:                  StoredSubject {
                idp_issuer:  "https://github.com".to_string(),
                idp_subject: "12345".to_string(),
                login:       login.to_string(),
                name:        format!("Name {login}"),
                email:       format!("{login}@example.com"),
            },
            logged_in_at:             now,
        }
    }

    fn test_workflow_version(
        name: &str,
        workflow_dependencies: BTreeMap<WorkflowPath, WorkflowVersionId>,
    ) -> WorkflowVersion {
        let entrypoint = WorkflowPath::new("workflow.fabro").unwrap();
        WorkflowVersion::new(
            entrypoint.clone(),
            BTreeMap::from([(entrypoint, format!("digraph {name} {{}}"))]),
            workflow_dependencies,
        )
        .unwrap()
    }

    /// A minimal run row for a listing page: the lenient listing keeps
    /// it either way, so the wire test counts rows, not decodes.
    fn listing_row(id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "title": "row",
            "goal": "row goal",
            "workflow": {"name": "wf"},
            "lifecycle": {"status": {"kind": "succeeded", "reason": "completed"}},
            "timestamps": {"created_at": "2026-04-20T12:00:00Z"},
            "labels": {}
        })
    }

    /// Two listing pages behind a raw listener: every request line
    /// lands in `requests`; the first request answers `data` with
    /// `has_more`, the second `next_data` without. Returns the base URL.
    async fn spawn_run_listing_server(
        requests: Arc<std::sync::Mutex<Vec<String>>>,
        data: Vec<serde_json::Value>,
        next_data: Vec<serde_json::Value>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for rows in [data, next_data] {
                // In a run channel (`FABRO_RUN_CHANNEL_TOKEN` present in
                // the agent env) the one-shot ADR-0042 floor probe rides
                // `get_system_info` through `send_api` BEFORE the first
                // listing page; the probe fails open on any error, so
                // answer non-listing requests with a bare 404 (off the
                // record) and keep accepting until the listing arrives —
                // the same shape as the attach stream test below.
                let (mut stream, line) = loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut request = vec![0_u8; 4096];
                    let read = stream.read(&mut request).await.unwrap();
                    let request = String::from_utf8_lossy(&request[..read]).to_string();
                    let line = request.lines().next().unwrap_or_default().to_string();
                    let path = line.split_whitespace().nth(1).unwrap_or_default();
                    let is_listing = path == "/api/v1/runs" || path.starts_with("/api/v1/runs?");
                    if is_listing {
                        break (stream, line);
                    }
                    let not_found =
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    stream.write_all(not_found.as_bytes()).await.unwrap();
                };
                let has_more = line.contains("page%5Boffset%5D=0&");
                requests.lock().unwrap().push(line);
                let body = serde_json::json!({
                    "data": rows,
                    "meta": {"has_more": has_more}
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        format!("http://localhost:{port}")
    }

    /// The wire contract of the run listing (work#1413): every page
    /// asks for `created_at` descending explicitly, and a caller that
    /// wants N rows gets a `page[limit]` of N — not the whole store.
    #[tokio::test]
    async fn run_listing_pager_pins_order_and_limit_on_the_wire() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let base_url = spawn_run_listing_server(
            Arc::clone(&requests),
            vec![listing_row("01KRBZW4DW0000000000000001")],
            vec![],
        )
        .await;
        let client = Client::new_no_proxy(&base_url).unwrap();

        let page = client
            .run_listing_pager(None)
            .next_page(3)
            .await
            .unwrap()
            .expect("first page");

        // One row came back (decoded or leniently kept) with more to follow.
        assert_eq!(page.listing.runs.len() + page.listing.undecodable.len(), 1);
        assert!(page.has_more);
        let lines = requests.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("page%5Blimit%5D=3&"),
            "limit must ride the wire: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("sort=created_at&direction=desc"),
            "order must be pinned: {}",
            lines[0]
        );

        // The caller holds enough rows and stops here: one request, the
        // pager never walks to the second page on its own.
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    /// The full lenient listing still walks every page, newest page
    /// first, at the page ceiling.
    #[tokio::test]
    async fn list_store_runs_lenient_walks_pages_at_the_ceiling() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let base_url = spawn_run_listing_server(
            Arc::clone(&requests),
            vec![listing_row("01KRBZW4DW0000000000000001")],
            vec![listing_row("01KRBZW4DW0000000000000002")],
        )
        .await;
        let client = Client::new_no_proxy(&base_url).unwrap();

        let listing = client.list_store_runs_lenient().await.unwrap();

        assert_eq!(listing.runs.len() + listing.undecodable.len(), 2);
        let lines = requests.lock().unwrap().clone();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("page%5Blimit%5D=100&page%5Boffset%5D=0&"),
            "{}",
            lines[0]
        );
        assert!(lines[1].contains("page%5Boffset%5D=1&"), "{}", lines[1]);
    }

    /// The strict listing's server-side filters ride the wire
    /// (denkhaus/work#227): `list_store_runs_filtered` asks for exactly
    /// the caller's slice — in flight, one repository, one recorded pull
    /// request outcome — instead of pulling an unfiltered inventory.
    ///
    /// The wire contract must also hold with the one-shot ADR-0042 floor
    /// probe in front of the listing (work#2052): the probe fires only
    /// when the run-channel token is present, which inside a run sandbox
    /// is ambient and on a dev machine is absent — an accident of
    /// environment, never coverage. Setting the token here makes the
    /// probe fire deterministically in EVERY environment, so the mock's
    /// fails-open probe tolerance (404 off the record, keep accepting
    /// until the listing arrives) is pinned everywhere it can regress.
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the pin must reproduce the in-run channel env exactly; nextest runs one \
                  test per process, so the mutation cannot leak into siblings"
    )]
    async fn list_store_runs_filtered_pins_the_in_flight_slice_on_the_wire() {
        // nextest runs one test per process, so this process-local
        // mutation cannot leak into sibling tests; the var is removed on
        // the way out anyway (the attach-stream pin below uses the same
        // pattern).
        std::env::set_var(
            fabro_static::EnvVars::FABRO_RUN_CHANNEL_TOKEN,
            "test-channel",
        );
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let base_url = spawn_run_listing_server(Arc::clone(&requests), vec![], vec![]).await;
        let client = Client::new_no_proxy(&base_url).unwrap();

        let runs = client
            .list_store_runs_filtered(StoreRunFilter {
                in_flight: true,
                repository: Some("denkhaus/seeds".to_string()),
                pull_request_state: Some(PullRequestState::Open),
                ..StoreRunFilter::none()
            })
            .await
            .unwrap();

        assert!(runs.is_empty());
        let lines = requests.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("in_flight=true&"),
            "the in-flight fold must ride the wire: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("repository=denkhaus%2Fseeds"),
            "the repository scope must ride the wire: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("pull_request_state=open"),
            "the pull request state must ride the wire: {}",
            lines[0]
        );
        std::env::remove_var(fabro_static::EnvVars::FABRO_RUN_CHANNEL_TOKEN);
    }

    /// Mocks `POST /api/v1/workflow-versions` for exactly this version body.
    async fn mock_create_workflow_version<'a>(
        server: &'a MockServer,
        version: &WorkflowVersion,
        then: impl FnOnce(httpmock::Then) -> httpmock::Then,
    ) -> httpmock::Mock<'a> {
        let body = serde_json::to_value(version).unwrap();
        server
            .mock_async(|when, respond| {
                when.method(POST)
                    .path("/api/v1/workflow-versions")
                    .json_body(body);
                then(respond);
            })
            .await
    }

    fn created_workflow_version(then: httpmock::Then, id: WorkflowVersionId) -> httpmock::Then {
        then.status(201)
            .header("content-type", "application/json")
            .json_body(json!({ "workflow_version_id": id }))
    }

    fn workflow_version_response(id: WorkflowVersionId) -> HttpMockResponse {
        HttpMockResponse::builder()
            .status(201)
            .header("content-type", "application/json")
            .body(json!({ "workflow_version_id": id }).to_string())
            .build()
    }

    fn environment_json(id: &str, provider: &str) -> serde_json::Value {
        json!({
            "id": id,
            "revision": "0".repeat(64),
            "provider": provider,
            "image": { "docker": null, "dockerfile": null },
            "resources": { "cpu": null, "memory": null, "disk": null },
            "network": { "mode": "allow_all", "allow": [] },
            "lifecycle": {
                "preserve": false,
                "stop_on_terminal": true,
                "auto_stop": null
            },
            "labels": {},
            "env": {}
        })
    }

    /// A supervisor read the server caps (work#1711): the cap refusal
    /// (`supervisor_read_cap`) turns into bounded `Range` pages, and the
    /// caller still receives the whole blob.
    #[tokio::test]
    async fn read_run_blob_pages_a_capped_supervisor_read_by_range() {
        let server = MockServer::start_async().await;
        let blob = BlobHash::new(b"paged patch");
        let path = format!("/api/v1/runs/01KRBZW4DW0000000000000002/blobs/{blob}");
        let patch: Vec<u8> = (0..2500u32)
            .map(|index| u8::try_from(index % 251).expect("a byte"))
            .collect();
        let cap = 1000_u64;
        let refusal = server
            .mock_async(|when, then| {
                when.method(GET).path(path.clone()).header_missing("range");
                then.status(413).json_body(json!({
                    "errors": [{
                        "detail": "Refused: the patch blob is 2500 bytes, over the 1000-byte supervisor read cap",
                        "code": "supervisor_read_cap",
                        "meta": {"bytes": patch.len(), "cap": cap}
                    }]
                }));
            })
            .await;
        let mut pages = Vec::new();
        for (start, end) in [(0, 999), (1000, 1999), (2000, 2499)] {
            let slice = patch[start..=end].to_vec();
            pages.push(
                server
                    .mock_async(|when, then| {
                        when.method(GET)
                            .path(path.clone())
                            .header("range", format!("bytes={start}-{end}"));
                        then.status(206).body(slice);
                    })
                    .await,
            );
        }
        let client = Client::new_no_proxy(&server.url("")).unwrap();
        let run_id: RunId = "01KRBZW4DW0000000000000002".parse().unwrap();

        let read = client.read_run_blob(&run_id, &blob).await.unwrap();

        refusal.assert_calls_async(1).await;
        for page in &pages {
            page.assert_calls_async(1).await;
        }
        assert_eq!(read.expect("the blob is read").to_vec(), patch);
    }

    #[tokio::test]
    async fn retrieve_environment_returns_the_canonical_environment() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(GET).path("/api/v1/environments/local");
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(environment_json("local", "local"));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let environment = client.retrieve_environment("local").await.unwrap();

        mock.assert_async().await;
        assert_eq!(environment.id.as_str(), "local");
        assert_eq!(environment.settings.provider, SandboxProviderKind::LOCAL);
    }

    #[tokio::test]
    async fn list_environments_returns_the_canonical_catalog() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(GET).path("/api/v1/environments");
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "data": [environment_json("production", "daytona")],
                        "meta": { "total": 1 }
                    }));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let environments = client.list_environments().await.unwrap();

        mock.assert_async().await;
        assert_eq!(environments.len(), 1);
        assert_eq!(environments[0].id.as_str(), "production");
        assert_eq!(
            environments[0].settings.provider,
            SandboxProviderKind::DAYTONA
        );
    }

    #[tokio::test]
    async fn replace_environment_sends_if_match_and_returns_the_replacement() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/api/v1/environments/toolchain")
                    .header("if-match", "revision-1")
                    .json_body(json!({
                        "provider": "docker",
                        "image": {
                            "docker": "ghcr.io/denkhaus/fabro-toolchain:0000000000aa",
                            "dockerfile": null
                        },
                        "resources": { "cpu": null, "memory": null, "disk": null },
                        "network": { "mode": "allow_all", "allow": [] },
                        "lifecycle": {
                            "preserve": false,
                            "stop_on_terminal": true,
                            "auto_stop": null
                        },
                        "labels": {},
                        "env": {}
                    }));
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(environment_json("toolchain", "docker"));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let request = serde_json::from_value(json!({
            "provider": "docker",
            "image": {
                "docker": "ghcr.io/denkhaus/fabro-toolchain:0000000000aa",
                "dockerfile": null
            },
            "resources": { "cpu": null, "memory": null, "disk": null },
            "network": { "mode": "allow_all", "allow": [] },
            "lifecycle": {
                "preserve": false,
                "stop_on_terminal": true,
                "auto_stop": null
            },
            "labels": {},
            "env": {}
        }))
        .unwrap();

        let environment = client
            .replace_environment("toolchain", "revision-1", request)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(environment.id.as_str(), "toolchain");
        assert_eq!(environment.settings.provider, SandboxProviderKind::DOCKER);
    }

    fn automation_json(id: &str, revision: &str) -> serde_json::Value {
        json!({
            "id": id,
            "revision": revision,
            "name": "Nightly dependency update",
            "description": null,
            "environment_id": "toolchain",
            "last_error": null,
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "dependency-update",
            "on_overlap": "skip",
            "triggers": [
                { "id": "manual", "type": "api", "enabled": true },
                {
                    "id": "nightly",
                    "type": "schedule",
                    "enabled": true,
                    "expression": "0 3 * * *"
                }
            ]
        })
    }

    #[tokio::test]
    async fn list_automations_returns_the_definitions() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(GET).path("/api/v1/automations");
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "data": [automation_json(
                            "nightly-deps",
                            "1111111111111111111111111111111111111111111111111111111111111111"
                        )],
                        "meta": { "total": 1 }
                    }));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let automations = client.list_automations().await.unwrap();

        mock.assert_async().await;
        assert_eq!(automations.len(), 1);
        assert_eq!(automations[0].id.as_str(), "nightly-deps");
        assert_eq!(automations[0].triggers.len(), 2);
    }

    #[tokio::test]
    async fn replace_automation_sends_if_match_and_returns_the_replacement() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(PUT)
                    .path("/api/v1/automations/nightly-deps")
                    .header("if-match", "revision-1")
                    .json_body(json!({
                        "name": "Nightly dependency update",
                        "environment_id": "toolchain",
                        "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
                        "workflow": "dependency-update",
                        "on_overlap": "skip",
                        "triggers": [
                            { "id": "manual", "type": "api", "enabled": true },
                            {
                                "id": "nightly",
                                "type": "schedule",
                                "enabled": false,
                                "expression": "0 3 * * *"
                            }
                        ]
                    }));
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(automation_json(
                        "nightly-deps",
                        "2222222222222222222222222222222222222222222222222222222222222222",
                    ));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let request = serde_json::from_value(json!({
            "name": "Nightly dependency update",
            "description": null,
            "environment_id": "toolchain",
            "target": { "kind": "git", "repo": "fabro-sh/fabro", "branch": "main" },
            "workflow": "dependency-update",
            "on_overlap": "skip",
            "triggers": [
                { "id": "manual", "type": "api", "enabled": true },
                {
                    "id": "nightly",
                    "type": "schedule",
                    "enabled": false,
                    "expression": "0 3 * * *"
                }
            ]
        }))
        .unwrap();

        let automation = client
            .replace_automation("nightly-deps", "revision-1", request)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(automation.id.as_str(), "nightly-deps");
    }

    #[tokio::test]
    async fn delete_automation_sends_if_match() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(DELETE)
                    .path("/api/v1/automations/nightly-deps")
                    .header("if-match", "revision-1");
                then.status(204);
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        client
            .delete_automation("nightly-deps", "revision-1")
            .await
            .unwrap();

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn create_automation_run_fires_the_api_trigger() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v1/automations/nightly-deps/runs");
                then.status(201)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
                        "title": "manual fire",
                        "goal": "manual fire",
                        "workflow": { "slug": "dependency-update" },
                        "created_by": { "kind": "user", "identity": {
                            "issuer": "https://github.com", "subject": "123"
                        }, "login": "octocat", "auth_method": "github" },
                        "origin": { "kind": "api" },
                        "labels": {},
                        "lifecycle": {
                            "status": { "kind": "pending", "reason": "approval_required" },
                            "error": null,
                            "archived": false
                        },
                        "models": [],
                        "timestamps": { "created_at": "2026-09-20T12:00:00Z" },
                        "links": { "web": null }
                    }));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let run = client
            .create_automation_run("nightly-deps", false)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(run.id.to_string(), "01M2ZSYQR4ZM8N6HD67TT3AT3X");
    }

    #[tokio::test]
    async fn create_automation_run_force_pins_the_query() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v1/automations/nightly-deps/runs")
                    .query_param("force", "true");
                then.status(201)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "01M2ZSYQR4ZM8N6HD67TT3AT3X",
                        "title": "forced fire",
                        "goal": "forced fire",
                        "workflow": { "slug": "dependency-update" },
                        "created_by": { "kind": "user", "identity": {
                            "issuer": "https://github.com", "subject": "123"
                        }, "login": "octocat", "auth_method": "github" },
                        "origin": { "kind": "api" },
                        "labels": {},
                        "lifecycle": {
                            "status": { "kind": "pending", "reason": "approval_required" },
                            "error": null,
                            "archived": false
                        },
                        "models": [],
                        "timestamps": { "created_at": "2026-09-20T12:00:00Z" },
                        "links": { "web": null }
                    }));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let run = client
            .create_automation_run("nightly-deps", true)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(run.id.to_string(), "01M2ZSYQR4ZM8N6HD67TT3AT3X");
    }

    #[tokio::test]
    async fn retrieve_environment_preserves_api_failure_metadata() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(GET).path("/api/v1/environments/missing");
                then.status(404)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "errors": [{
                            "status": "404",
                            "title": "Not Found",
                            "detail": "environment not found",
                            "code": "environment_not_found"
                        }]
                    }));
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let error = client.retrieve_environment("missing").await.unwrap_err();

        mock.assert_async().await;
        let failure = api_failure_for(&error).expect("API failure metadata should be preserved");
        assert_eq!(failure.status, fabro_http::StatusCode::NOT_FOUND);
        assert_eq!(failure.code.as_deref(), Some("environment_not_found"));
    }

    #[tokio::test]
    async fn create_workflow_version_posts_exact_version_and_returns_server_id() {
        let server = MockServer::start_async().await;
        let version = test_workflow_version("ExactVersion", BTreeMap::new());
        let expected_id = version.id().unwrap();
        let mock = mock_create_workflow_version(&server, &version, |then| {
            created_workflow_version(then, expected_id)
        })
        .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        let actual_id = client.create_workflow_version(&version).await.unwrap();

        mock.assert_async().await;
        assert_eq!(actual_id, expected_id);
    }

    #[tokio::test]
    async fn get_workflow_version_reads_the_stored_bundle_back() {
        // work#1347's read door, the client leg the CLI show verb rides:
        // the stored bundle comes back exactly as registered.
        let server = MockServer::start_async().await;
        let version = test_workflow_version("ReadBack", BTreeMap::new());
        let expected_id = version.id().unwrap();
        let body = serde_json::to_value(&version).unwrap();
        let mock = server
            .mock_async(|when, respond| {
                when.method(GET)
                    .path(format!("/api/v1/workflow-versions/{expected_id}"));
                respond
                    .status(200)
                    .header("content-type", "application/json")
                    .json_body(body);
            })
            .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        let read = client.get_workflow_version(&expected_id).await.unwrap();

        mock.assert_async().await;
        assert_eq!(
            read.canonical_bytes().unwrap(),
            version.canonical_bytes().unwrap(),
            "the client's read door round-trips the stored bundle"
        );
    }

    #[tokio::test]
    async fn create_workflow_version_rejects_returned_id_mismatch() {
        let server = MockServer::start_async().await;
        let version = test_workflow_version("Expected", BTreeMap::new());
        let expected_id = version.id().unwrap();
        let returned_id = test_workflow_version("Returned", BTreeMap::new())
            .id()
            .unwrap();
        let mock = mock_create_workflow_version(&server, &version, |then| {
            created_workflow_version(then, returned_id)
        })
        .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        let message = client
            .create_workflow_version(&version)
            .await
            .unwrap_err()
            .to_string();

        mock.assert_async().await;
        assert!(message.contains(&expected_id.to_string()));
        assert!(message.contains(&returned_id.to_string()));
    }

    #[tokio::test]
    async fn register_workflow_versions_preserves_dependency_first_order() {
        let server = MockServer::start_async().await;
        let child = test_workflow_version("Child", BTreeMap::new());
        let child_id = child.id().unwrap();
        let parent = test_workflow_version(
            "Parent",
            BTreeMap::from([(WorkflowPath::new("child").unwrap(), child_id)]),
        );
        let parent_id = parent.id().unwrap();
        let child_response_completed = Arc::new(AtomicBool::new(false));
        let child_response_completed_for_child = Arc::clone(&child_response_completed);
        let child_mock = mock_create_workflow_version(&server, &child, move |then| {
            then.respond_with(move |_| {
                let response = workflow_version_response(child_id);
                child_response_completed_for_child.store(true, Ordering::SeqCst);
                response
            })
        })
        .await;
        let parent_mock = mock_create_workflow_version(&server, &parent, move |then| {
            then.respond_with(move |_| {
                assert!(
                    child_response_completed.load(Ordering::SeqCst),
                    "parent registration began before the child response completed"
                );
                workflow_version_response(parent_id)
            })
        })
        .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        client
            .register_workflow_versions([&child, &parent])
            .await
            .unwrap();

        child_mock.assert_async().await;
        parent_mock.assert_async().await;
    }

    #[tokio::test]
    async fn register_workflow_versions_stops_after_request_failure() {
        let server = MockServer::start_async().await;
        let first = test_workflow_version("First", BTreeMap::new());
        let first_id = first.id().unwrap();
        let failing = test_workflow_version("Failing", BTreeMap::new());
        let later = test_workflow_version("NeverSent", BTreeMap::new());
        let later_id = later.id().unwrap();
        let first_mock = mock_create_workflow_version(&server, &first, |then| {
            created_workflow_version(then, first_id)
        })
        .await;
        let failing_mock = mock_create_workflow_version(&server, &failing, |then| {
            then.status(422)
                .header("content-type", "application/json")
                .json_body(json!({
                    "errors": [{
                        "status": "422",
                        "title": "Unprocessable Entity",
                        "detail": "workflow dependency was not found",
                        "code": "workflow_version_dependency_not_found"
                    }]
                }))
        })
        .await;
        let later_mock = mock_create_workflow_version(&server, &later, |then| {
            created_workflow_version(then, later_id)
        })
        .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        let error = client
            .register_workflow_versions([&first, &failing, &later])
            .await
            .unwrap_err();

        first_mock.assert_async().await;
        failing_mock.assert_async().await;
        later_mock.assert_calls_async(0).await;
        assert!(error.to_string().contains("index 1"));
        let failure = api_failure_for(&error).expect("API failure metadata should survive context");
        assert_eq!(failure.status, fabro_http::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            failure.code.as_deref(),
            Some("workflow_version_dependency_not_found")
        );
    }

    #[tokio::test]
    async fn register_workflow_versions_accepts_empty_input_without_requests() {
        let server = MockServer::start_async().await;
        let unexpected = server
            .mock_async(|when, then| {
                when.method(POST).path("/api/v1/workflow-versions");
                then.status(500);
            })
            .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let none: [&WorkflowVersion; 0] = [];
        client.register_workflow_versions(none).await.unwrap();

        unexpected.assert_calls_async(0).await;
    }

    #[tokio::test]
    async fn create_workflow_version_accepts_repeated_canonical_content() {
        let server = MockServer::start_async().await;
        let version = test_workflow_version("Repeated", BTreeMap::new());
        let expected_id = version.id().unwrap();
        let mock = mock_create_workflow_version(&server, &version, |then| {
            created_workflow_version(then, expected_id)
        })
        .await;
        let client = Client::new_no_proxy(&server.url("")).unwrap();

        let first = client.create_workflow_version(&version).await.unwrap();
        let second = client.create_workflow_version(&version).await.unwrap();

        mock.assert_calls_async(2).await;
        assert_eq!(first, expected_id);
        assert_eq!(second, expected_id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_access_token_allows_plain_http_targets() {
        let temp = tempfile::tempdir().unwrap();
        let auth_store = AuthStore::new(temp.path().join("auth.json"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // Run-channel probe tolerance (work#1354): in a run channel
            // (`FABRO_RUN_CHANNEL_TOKEN` present) a send_api call fires
            // the one-shot floor probe (`GET /api/v1/system/info`)
            // before the test's own request. The refresh POST itself
            // does not ride send_api today, but the first-request
            // assertion must not panic if that ever changes — answer
            // non-refresh requests with a bare 404 (the probe fails
            // open) and keep accepting until the refresh arrives.
            let mut stream = loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                if request.starts_with("POST /auth/cli/refresh HTTP/1.1") {
                    break stream;
                }
                let not_found =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                stream.write_all(not_found.as_bytes()).await.unwrap();
            };
            let body = serde_json::json!({
                "access_token": "access-refreshed",
                "access_token_expires_at": (chrono::Utc::now() + ChronoDuration::minutes(10)).to_rfc3339(),
                "refresh_token": "refresh-refreshed",
                "refresh_token_expires_at": (chrono::Utc::now() + ChronoDuration::days(30)).to_rfc3339(),
                "subject": {
                    "idp_issuer": "https://github.com",
                    "idp_subject": "12345",
                    "login": "octocat",
                    "name": "Name octocat",
                    "email": "octocat@example.com"
                }
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let target = ServerTarget::http_url(format!("http://localhost:{port}")).unwrap();
        let entry = oauth_entry("octocat");
        auth_store
            .put(&target, AuthEntry::OAuth(entry.clone()))
            .unwrap();

        let client = Client::builder()
            .target(target.clone())
            .credential(Credential::OAuth(entry))
            .oauth_session(OAuthSession::new(target.clone(), auth_store.clone()))
            .transport("http://localhost", fabro_http::test_http_client().unwrap())
            .connect()
            .await
            .unwrap();

        client.refresh_access_token("access-octocat").await.unwrap();
        let refreshed = auth_store.get(&target).unwrap().unwrap();
        let AuthEntry::OAuth(refreshed) = refreshed else {
            panic!("expected OAuth entry");
        };
        assert_eq!(refreshed.access_token, "access-refreshed");
        assert_eq!(refreshed.refresh_token, "refresh-refreshed");
        server.abort();
    }

    /// The work-comments read carries its OWN latency budget
    /// (denkhaus/work#1854): against a server slower than the
    /// control-plane default, a default-budget read (the radius door)
    /// times out while the comments read still completes — the answer
    /// channel must not starve on the 30s default that forced blind
    /// re-parks.
    #[tokio::test]
    async fn work_item_comments_outlives_the_control_plane_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                // In a run channel (`FABRO_RUN_CHANNEL_TOKEN` present in
                // the agent env) the one-shot ADR-0042 floor probe rides
                // `GET /api/v1/system/info` through `send_api` BEFORE the
                // radius or comments read; a 200 body here deserializes
                // as SystemInfoResponse with no version and the floor
                // refuses. Answer the probe with a bare 404 (it fails
                // open, unrecorded) and keep accepting — the same shape
                // as every other hand-rolled mock in this module
                // (work#2053; see the test-mock conventions up top).
                if request.starts_with("GET /api/v1/system/info HTTP/1.1") {
                    let not_found =
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    stream.write_all(not_found.as_bytes()).await.unwrap();
                    continue;
                }
                let body = if request.contains("/comments") {
                    r#"{"comments":[{"author":"octo","body":"the operator's answer"}]}"#
                } else {
                    r#"{"item":{"itemKey":"denkhaus/work#7","title":"t","body":"b","state":"open","labels":[]},"radius":[],"residualRadius":[]}"#
                };
                // Slower than the 50ms control-plane budget below, well
                // inside the comments door's own budget.
                time::sleep(Duration::from_millis(150)).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let target = ServerTarget::http_url(format!("http://{addr}")).unwrap();
        let client = Client::builder()
            .target(target)
            .request_timeout(Duration::from_millis(50))
            .connect()
            .await
            .unwrap();

        let radius = client
            .work_item_radius("fabro", "denkhaus/work#7")
            .await
            .unwrap_err();
        assert!(
            radius.to_string().contains("timed out"),
            "the radius read keeps the control-plane budget: {radius}"
        );
        let comments = client
            .work_item_comments("fabro", "denkhaus/work#7")
            .await
            .unwrap();
        assert_eq!(comments.comments.len(), 1);
        assert_eq!(comments.comments[0].author, "octo");
        server.abort();
    }

    /// The resolve-push door carries its OWN latency budget
    /// (denkhaus/work#2073): against a server slower than the
    /// control-plane default, a default-budget read (the radius door)
    /// times out while the resolve push still completes — the git
    /// object transfer must not starve on the 30s default that forced
    /// full re-resolves on one transport timeout.
    #[tokio::test]
    async fn push_run_resolution_outlives_the_control_plane_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                // The one-shot ADR-0042 floor probe rides the system-info
                // read before the door (the comments test's shape, work
                // #2053): answer a bare 404 (fail-open) and keep
                // accepting.
                if request.starts_with("GET /api/v1/system/info HTTP/1.1") {
                    let not_found =
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    stream.write_all(not_found.as_bytes()).await.unwrap();
                    continue;
                }
                let body = if request.contains("/resolution") {
                    r#"{"run_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","pushed":true,"run_branch":"fabro/run/01ARZ3NDEKTSV4RRFFQ69G5FAV","head_sha":"f6602d9c8"}"#
                } else {
                    r#"{"item":{"itemKey":"denkhaus/work#7","title":"t","body":"b","state":"open","labels":[]},"radius":[],"residualRadius":[]}"#
                };
                // Slower than the 50ms control-plane budget below, well
                // inside the resolve-push door's own transfer budget.
                time::sleep(Duration::from_millis(150)).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let target = ServerTarget::http_url(format!("http://{addr}")).unwrap();
        let client = Client::builder()
            .target(target)
            .request_timeout(Duration::from_millis(50))
            .connect()
            .await
            .unwrap();

        let radius = client
            .work_item_radius("fabro", "denkhaus/work#7")
            .await
            .unwrap_err();
        assert!(
            radius.to_string().contains("timed out"),
            "the radius read keeps the control-plane budget: {radius}"
        );
        let run_id: RunId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        let pushed = client
            .push_run_resolution(&run_id, "f6602d9c8")
            .await
            .unwrap();
        assert!(pushed.pushed);
        assert_eq!(pushed.head_sha, "f6602d9c8");
        assert_eq!(pushed.run_branch, "fabro/run/01ARZ3NDEKTSV4RRFFQ69G5FAV");
        server.abort();
    }

    #[tokio::test]
    async fn request_timeout_does_not_cap_stream_body_after_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // In a run channel (`FABRO_RUN_CHANNEL_TOKEN` present in the
            // agent env) the one-shot floor probe rides `get_system_info`
            // through `send_api` BEFORE `attach_events`; the probe fails
            // open on any error, so answer non-attach requests with a
            // bare 404 and keep accepting until the attach arrives.
            let mut stream = loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                if request.starts_with("GET /api/v1/attach HTTP/1.1") {
                    break stream;
                }
                let not_found =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                stream.write_all(not_found.as_bytes()).await.unwrap();
            };

            let body = b"data: hello\n\n";
            let headers = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            time::sleep(Duration::from_millis(100)).await;
            stream.write_all(body).await.unwrap();
        });

        let target = ServerTarget::http_url(format!("http://{addr}")).unwrap();
        let client = Client::builder()
            .target(target)
            .request_timeout(Duration::from_millis(50))
            .connect()
            .await
            .unwrap();

        let mut stream = client.attach_events(&[]).await.unwrap();
        let chunk = time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(chunk, Bytes::from_static(b"data: hello\n\n"));
        server.await.unwrap();
    }

    // Regression pin for work#1354: with the run-channel token present
    // (the in-run sandbox env), the first send_api call fires the
    // one-shot floor probe as `GET /api/v1/system/info` BEFORE the
    // test's own request. A raw-TCP fake server that asserts on the
    // first request line panics in-run; the fails-open pattern (404 the
    // probe, keep accepting until the expected request) must hold.
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the pin must reproduce the in-run channel env exactly; nextest runs one \
                  test per process, so the mutation cannot leak into siblings"
    )]
    async fn attach_events_tolerates_floor_probe_in_run_channel() {
        // nextest runs one test per process, so the process-global
        // floor-check flag and this env var cannot leak into siblings.
        // Safety of the pattern under the run-channel handshake is the
        // point of the pin; the var is removed on the way out anyway.
        std::env::set_var(
            fabro_static::EnvVars::FABRO_RUN_CHANNEL_TOKEN,
            "test-channel",
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut stream = loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                if request.starts_with("GET /api/v1/attach HTTP/1.1") {
                    break stream;
                }
                let not_found =
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                stream.write_all(not_found.as_bytes()).await.unwrap();
            };

            let body = b"data: probed\n\n";
            let headers = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        });

        let target = ServerTarget::http_url(format!("http://{addr}")).unwrap();
        let client = Client::builder().target(target).connect().await.unwrap();

        let mut stream = client.attach_events(&[]).await.unwrap();
        let chunk = time::timeout(Duration::from_millis(500), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(chunk, Bytes::from_static(b"data: probed\n\n"));
        server.await.unwrap();
        std::env::remove_var(fabro_static::EnvVars::FABRO_RUN_CHANNEL_TOKEN);
    }

    #[tokio::test]
    async fn list_models_allows_custom_provider_filters() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/api/v1/models")
                    .query_param("provider", "bedrock");
                then.status(200)
                    .header("Content-Type", "application/json")
                    .body(
                        serde_json::json!({
                            "data": [],
                            "meta": { "has_more": false }
                        })
                        .to_string(),
                    );
            })
            .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        let models = client.list_models(Some("bedrock"), None).await.unwrap();

        mock.assert_async().await;
        assert!(models.is_empty());
    }

    #[tokio::test]
    async fn test_provider_credentials_posts_api_key() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/api/v1/providers/openrouter/credentials/test")
                    .json_body(json!({ "api_key": "sk-test" }));
                then.status(200)
                    .header("Content-Type", "application/json")
                    .json_body(json!({ "ok": true }));
            })
            .await;

        let client = Client::new_no_proxy(&server.url("")).unwrap();
        client
            .test_provider_credentials(&ProviderId::new("openrouter"), "sk-test")
            .await
            .unwrap();

        mock.assert_async().await;
    }

    async fn oauth_client(
        server: &MockServer,
    ) -> (tempfile::TempDir, Client, AuthStore, ServerTarget) {
        let temp = tempfile::tempdir().unwrap();
        let auth_store = AuthStore::new(temp.path().join("auth.json"));
        let target = ServerTarget::http_url(server.base_url()).unwrap();
        let entry = oauth_entry("octocat");
        auth_store
            .put(&target, AuthEntry::OAuth(entry.clone()))
            .unwrap();

        let client = Client::builder()
            .target(target.clone())
            .credential(Credential::OAuth(entry))
            .oauth_session(OAuthSession::new(target.clone(), auth_store.clone()))
            .transport(
                server.base_url(),
                fabro_http::HttpClientBuilder::new()
                    .no_proxy()
                    .build()
                    .unwrap(),
            )
            .connect()
            .await
            .unwrap();

        (temp, client, auth_store, target)
    }

    #[tokio::test]
    async fn refresh_access_token_reinstalls_stored_dev_token_without_refresh_request() {
        let server = MockServer::start();
        let refresh_mock = server.mock(|when, then| {
            when.method(POST).path("/auth/cli/refresh");
            then.status(500);
        });
        let temp = tempfile::tempdir().unwrap();
        let auth_store = AuthStore::new(temp.path().join("auth.json"));
        let target = ServerTarget::http_url(server.base_url()).unwrap();
        let old_token =
            "fabro_dev_cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let stored_token =
            "fabro_dev_abababababababababababababababababababababababababababababababab";
        auth_store
            .put(
                &target,
                AuthEntry::DevToken(DevTokenEntry {
                    token:        stored_token.to_string(),
                    logged_in_at: chrono::Utc::now(),
                }),
            )
            .unwrap();

        let seen_tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_tokens_for_connector = Arc::clone(&seen_tokens);
        let base_url = server.base_url();
        let client = Client::builder()
            .target(target.clone())
            .credential(Credential::DevToken(old_token.to_string()))
            .oauth_session(OAuthSession::new(target.clone(), auth_store.clone()))
            .transport_connector(TransportConnector::new(move |bearer_token| {
                let seen_tokens = Arc::clone(&seen_tokens_for_connector);
                let base_url = base_url.clone();
                async move {
                    seen_tokens.lock().unwrap().push(bearer_token);
                    Ok((fabro_http::test_http_client().unwrap(), base_url))
                }
            }))
            .connect()
            .await
            .unwrap();

        client.refresh_access_token(old_token).await.unwrap();

        assert_eq!(refresh_mock.calls(), 0);
        assert_eq!(*seen_tokens.lock().unwrap(), vec![
            Some(old_token.to_string()),
            Some(stored_token.to_string()),
        ]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_clients_refresh_a_rotating_token_once() {
        let server = MockServer::start_async().await;
        let refresh_mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/auth/cli/refresh")
                    .header("authorization", "Bearer refresh-octocat");
                then.status(200)
                    .delay(Duration::from_millis(100))
                    .header("Content-Type", "application/json")
                    .json_body(json!({
                        "access_token": "access-refreshed",
                        "access_token_expires_at": (chrono::Utc::now()
                            + ChronoDuration::minutes(10))
                            .to_rfc3339(),
                        "refresh_token": "refresh-refreshed",
                        "refresh_token_expires_at": (chrono::Utc::now()
                            + ChronoDuration::days(30))
                            .to_rfc3339(),
                        "subject": {
                            "idp_issuer": "https://github.com",
                            "idp_subject": "12345",
                            "login": "octocat",
                            "name": "Name octocat",
                            "email": "octocat@example.com"
                        }
                    }));
            })
            .await;
        let temp = tempfile::tempdir().unwrap();
        let auth_store = AuthStore::new(temp.path().join("auth.json"));
        let target = ServerTarget::http_url(server.base_url()).unwrap();
        let entry = oauth_entry("octocat");
        auth_store
            .put(&target, AuthEntry::OAuth(entry.clone()))
            .unwrap();

        // Two separately built clients hold separate in-process mutexes, so the
        // only thing serializing them is the lock file. That works in one
        // process because flock conflicts across distinct descriptors.
        let no_proxy_connector = || {
            let base_url = server.base_url();
            TransportConnector::new(move |_bearer_token| {
                let base_url = base_url.clone();
                async move { Ok((fabro_http::test_http_client().unwrap(), base_url)) }
            })
        };
        let first = Client::builder()
            .target(target.clone())
            .credential(Credential::OAuth(entry.clone()))
            .oauth_session(OAuthSession::new(target.clone(), auth_store.clone()))
            .transport_connector(no_proxy_connector())
            .connect()
            .await
            .unwrap();
        let second = Client::builder()
            .target(target.clone())
            .credential(Credential::OAuth(entry))
            .oauth_session(OAuthSession::new(target.clone(), auth_store.clone()))
            .transport_connector(no_proxy_connector())
            .connect()
            .await
            .unwrap();

        let (first_result, second_result) = tokio::join!(
            first.refresh_access_token("access-octocat"),
            second.refresh_access_token("access-octocat"),
        );

        first_result.unwrap();
        second_result.unwrap();
        refresh_mock.assert_calls_async(1).await;
        assert_eq!(
            first.current_state().bearer_token.as_deref(),
            Some("access-refreshed")
        );
        assert_eq!(
            second.current_state().bearer_token.as_deref(),
            Some("access-refreshed")
        );
        // The rotated refresh token must be what landed in the store, or the
        // next rotation would replay a spent one.
        let stored = match auth_store.get(&target).unwrap().unwrap() {
            AuthEntry::OAuth(stored) => stored,
            AuthEntry::DevToken(_) => panic!("expected an OAuth entry"),
        };
        assert_eq!(stored.access_token, "access-refreshed");
        assert_eq!(stored.refresh_token, "refresh-refreshed");
    }

    #[tokio::test]
    async fn refresh_access_token_rotates_when_the_stored_token_is_also_expired() {
        let server = MockServer::start_async().await;
        let refresh_mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/auth/cli/refresh")
                    .header("authorization", "Bearer refresh-octocat");
                then.status(200)
                    .header("Content-Type", "application/json")
                    .json_body(json!({
                        "access_token": "access-refreshed",
                        "access_token_expires_at": (chrono::Utc::now()
                            + ChronoDuration::minutes(10))
                            .to_rfc3339(),
                        "refresh_token": "refresh-refreshed",
                        "refresh_token_expires_at": (chrono::Utc::now()
                            + ChronoDuration::days(30))
                            .to_rfc3339(),
                        "subject": {
                            "idp_issuer": "https://github.com",
                            "idp_subject": "12345",
                            "login": "octocat",
                            "name": "Name octocat",
                            "email": "octocat@example.com"
                        }
                    }));
            })
            .await;
        let temp = tempfile::tempdir().unwrap();
        let auth_store = AuthStore::new(temp.path().join("auth.json"));
        let target = ServerTarget::http_url(server.base_url()).unwrap();

        // A sibling process rotated the store a while ago, and that token has
        // since expired too. Adopting it would 401 on the caller's single retry.
        let mut stored = oauth_entry("octocat");
        stored.access_token = "access-stale".to_string();
        stored.access_token_expires_at = chrono::Utc::now() - ChronoDuration::minutes(1);
        auth_store.put(&target, AuthEntry::OAuth(stored)).unwrap();

        let base_url = server.base_url();
        let client = Client::builder()
            .target(target.clone())
            .credential(Credential::OAuth(oauth_entry("octocat")))
            .oauth_session(OAuthSession::new(target, auth_store))
            .transport_connector(TransportConnector::new(move |_bearer_token| {
                let base_url = base_url.clone();
                async move { Ok((fabro_http::test_http_client().unwrap(), base_url)) }
            }))
            .connect()
            .await
            .unwrap();

        client.refresh_access_token("access-octocat").await.unwrap();

        refresh_mock.assert_calls_async(1).await;
        assert_eq!(
            client.current_state().bearer_token.as_deref(),
            Some("access-refreshed")
        );
    }

    #[tokio::test]
    async fn refresh_access_token_classifies_expired_refresh_tokens() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/auth/cli/refresh")
                .header("authorization", "Bearer refresh-octocat");
            then.status(401)
                .header("Content-Type", "application/json")
                .json_body(json!({
                    "error": "refresh_token_expired",
                    "error_description": "CLI session has expired. Run `fabro auth login` again."
                }));
        });

        let (_temp, client, auth_store, target) = oauth_client(&server).await;
        let err = client
            .refresh_access_token("access-octocat")
            .await
            .unwrap_err();

        assert_eq!(exit::exit_code_for(&err), 4);
        assert!(auth_store.get(&target).unwrap().is_none());
    }

    #[tokio::test]
    async fn refresh_access_token_keeps_server_errors_as_exit_1() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/auth/cli/refresh")
                .header("authorization", "Bearer refresh-octocat");
            then.status(500)
                .header("Content-Type", "application/json")
                .json_body(json!({
                    "error": "server_error",
                    "error_description": "OAuth server exploded."
                }));
        });

        let (_temp, client, auth_store, target) = oauth_client(&server).await;
        let err = client
            .refresh_access_token("access-octocat")
            .await
            .unwrap_err();

        assert_eq!(exit::exit_code_for(&err), 1);
        assert!(auth_store.get(&target).unwrap().is_some());
    }

    #[tokio::test]
    async fn refresh_access_token_keeps_login_not_permitted_as_exit_1() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/auth/cli/refresh")
                .header("authorization", "Bearer refresh-octocat");
            then.status(403)
                .header("Content-Type", "application/json")
                .json_body(json!({
                    "error": "unauthorized",
                    "error_description": "Login not permitted for this user."
                }));
        });

        let (_temp, client, auth_store, target) = oauth_client(&server).await;
        let err = client
            .refresh_access_token("access-octocat")
            .await
            .unwrap_err();

        assert_eq!(exit::exit_code_for(&err), 1);
        assert!(auth_store.get(&target).unwrap().is_some());
    }

    #[test]
    fn add_pr_upgrade_hint_appends_on_unstructured_404() {
        let err = tag_with_failure(
            anyhow!("request failed with status 404 Not Found"),
            ApiFailure::new(fabro_http::StatusCode::NOT_FOUND, None),
        );
        let wrapped = super::add_pr_upgrade_hint(err);
        let message = wrapped.to_string();
        assert!(
            message.contains("Upgrade the fabro server"),
            "expected upgrade hint, got: {message}"
        );
        assert!(message.contains("status 404"), "original preserved");
    }

    #[test]
    fn add_pr_upgrade_hint_does_not_touch_structured_404() {
        let err = tag_with_failure(
            anyhow!("No pull request found in store. Create one first with: fabro pr create abc"),
            ApiFailure::new(
                fabro_http::StatusCode::NOT_FOUND,
                Some("no_stored_record".to_string()),
            ),
        );
        let wrapped = super::add_pr_upgrade_hint(err);
        let message = wrapped.to_string();
        assert!(
            !message.contains("Upgrade the fabro server"),
            "hint should only fire on unstructured 404s, got: {message}"
        );
    }

    /// A minimal run row the typed `Run` accepts (every required field
    /// present, the rest defaulted), with the status kind selectable —
    /// `"queued_by_a_newer_server"` stands in for work#1437's
    /// server-side drift (a kind this build does not know).
    fn run_row_fixture(status_kind: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "01JNQVR7M0EJ5GKAT2SC4ERS1Z",
            "title": "t",
            "goal": "g",
            "workflow": {},
            "created_by": {"kind": "system", "system_kind": "engine"},
            "origin": {"kind": "api"},
            "labels": {},
            "lifecycle": {"status": {"kind": status_kind}, "archived": false},
            "models": [],
            "timestamps": {"created_at": "2026-11-19T00:00:00Z"},
            "links": {}
        })
    }

    /// work#1437: the lenient listing's per-row decode — a row carrying
    /// a status kind this build does not know refuses ALONE, verbatim,
    /// with its identity still readable off the raw row, while the
    /// known row decodes normally. The strict path would lose the
    /// whole page here.
    #[test]
    fn decode_run_rows_degrades_per_row_on_unknown_status_kind() {
        let listing = super::decode_run_rows(vec![
            run_row_fixture("running"),
            run_row_fixture("queued_by_a_newer_server"),
        ]);

        assert_eq!(listing.runs.len(), 1, "the known row must decode");
        assert_eq!(listing.undecodable.len(), 1, "the drifted row alone");

        let drifted = &listing.undecodable[0];
        assert_eq!(drifted.status_kind(), Some("queued_by_a_newer_server"));
        assert_eq!(drifted.run_id(), Some("01JNQVR7M0EJ5GKAT2SC4ERS1Z"));
        assert_eq!(drifted.title(), Some("t"));
        assert!(
            drifted
                .error
                .contains("unknown variant `queued_by_a_newer_server`"),
            "the serde verdict must travel: {}",
            drifted.error
        );
    }

    /// The lenient envelope reads: absent or `null` meta means "no more
    /// pages", while a response without `data` is envelope drift the
    /// caller must see — not a silently empty listing.
    #[test]
    fn raw_run_page_meta_is_lenient_but_data_is_demanded() {
        let page: super::RawRunPage = serde_json::from_value(json!({
            "data": [run_row_fixture("running")],
            "meta": null
        }))
        .unwrap();
        assert_eq!(page.data.len(), 1);
        assert!(!page.meta.is_some_and(|meta| meta.has_more));

        let page: super::RawRunPage = serde_json::from_value(json!({
            "data": []
        }))
        .unwrap();
        assert!(page.meta.is_none());

        assert!(
            serde_json::from_value::<super::RawRunPage>(json!({"meta": {"has_more": false}}))
                .is_err(),
            "a page without data must refuse, not decode to an empty listing"
        );
    }
}
