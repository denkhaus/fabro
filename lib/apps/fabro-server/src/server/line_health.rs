//! The line-health surface (ADR-0061 decision 7, denkhaus/work#2170):
//! the deterministic flow plane's liveness and the landing-gate
//! metrics.
//!
//! **Liveness.** The work reconciler is the flow plane's heartbeat (a
//! 30 s deterministic pass per tick) — and nothing watched it: a
//! silent pass wedge read ok (the work#1143 wedge class, bigger blast
//! radius now that releases, lands and the `awaiting_merge` escalation
//! all ride inside the pass). This module extends the ADR-0060 health
//! facility to that server loop in the same vocabulary and the same
//! alarm shape: a verdict of `healthy` (a pass completed within the
//! declared window), `grace` (fresh startup, no pass yet) or `stalled`
//! (no pass within the window), and a trip emitting one WARN event
//! plus exactly ONE aggregated Slack notification per episode, latched
//! per component and re-armed on recovery. There is deliberately no
//! exempt arm: a reconciler always runs — a loop that stops completing
//! passes is a stall, not an exemption. The `awaiting_merge_stalled`
//! escalation runs INSIDE the reconciler pass, so the pass-age verdict
//! covers it; there is no second escalation liveness.
//!
//! The run-publish lane rides the same facility beside it
//! (denkhaus/work#2313): its scan pass stamps a second clock, and the
//! verdict adds the OWED-PUBLISH read — a succeeded run inside the
//! backlog lookback whose `run.branch_published` record is missing past
//! the settle window alarms even when the scan clock is alive (the
//! scan-runs-but-nothing-settles wedge class). The incident that asked
//! for this surface was silent for hours: zero records, zero log
//! lines, the lane dead since deploy.
//!
//! The watched loops cannot watch themselves: the checks run in their
//! own tiny spawn ([`spawn_line_health_watchdog`]) at the watched
//! loops' own cadence, reading only the in-process pass clocks, the
//! owed-publish store read and the declared thresholds — an
//! independent vantage, the same split as the scheduler's health pass.
//! The notification reuses the automation health notifier path (the
//! work#1931 wiring), so both facilities post through one Slack
//! channel and one episode-latch discipline; the component field
//! names the lane.
//!
//! **Metrics.** The four ADR-0061 landing-gate numbers (decision 7),
//! computed server-side on request from the existing tables — run
//! summaries, platform records, the claim ledger — never new state,
//! and always on NEW flow: a swept backlog never moves them.
//!
//! The facility is deliberately read-only: it surfaces and notifies,
//! nothing more (ADR-0019 — any repair is needs-user).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use chrono::{DateTime, Duration, Utc};
use fabro_api::types::{
    FlowPlaneHealth as ApiFlowPlaneHealth, FlowPlaneHealthState, LineMetrics as ApiLineMetrics,
    LineMetricsMergeLatencyP50P95Hours, PublishLaneHealth as ApiPublishLaneHealth,
    PublishLaneHealthState,
};
use fabro_store::platform_records::{
    PlatformRecord, PlatformRecordKind, PlatformRecordStore, StoredPlatformRecord,
};
use fabro_types::settings::server::ServerFlowPlaneSettings;
use fabro_types::{RunId, RunLifecycleKind, RunStatusKind};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};
use tracing::warn;

use super::AppState;
use super::run_publish::{PUBLISH_BACKLOG_LOOKBACK, PUBLISH_SCAN_INTERVAL};
use super::work_reconciler::{PASS_INTERVAL, RECONCILER_BOOT_DELAY};

/// The default stall window as a multiple of the reconciler's pass
/// interval — the declared `[server.flow_plane] stall_passes` engine
/// default. Ten passes (5 minutes at the 30 s interval) tolerates a
/// legitimate pass whose forge arms stretch minutes (tracker round
/// trips ride inside one pass) while still alarming a wedged loop
/// well inside the 2-hour `awaiting_merge` escalation bound — the
/// degraded state the wedge would otherwise hide.
pub(crate) const DEFAULT_STALL_PASSES: u32 = 10;

/// The trailing window the landing-gate metrics read. The 24 h is the
/// metric vocabulary itself (`zero_work_parks_24h`), not a knob: the
/// gate reads NEW flow, and a day is the flow unit ADR-0061 names.
const METRICS_WINDOW: Duration = Duration::hours(24);

/// The effective stall window: the declared multiple of the
/// reconciler's pass interval, or [`DEFAULT_STALL_PASSES`] passes —
/// derived from [`PASS_INTERVAL`], never a prose constant.
#[must_use]
pub(crate) fn effective_stall_window(settings: &ServerFlowPlaneSettings) -> Duration {
    let passes = settings.stall_passes.unwrap_or(DEFAULT_STALL_PASSES);
    PASS_INTERVAL * i32::try_from(passes).unwrap_or(i32::MAX)
}

/// The effective fresh-startup grace window: the declared
/// `grace_minutes`, or derived from the reconciler's own constants —
/// the boot delay (the first pass cannot precede it) plus one stall
/// window (a slow FIRST pass must not read as a stall).
#[must_use]
pub(crate) fn effective_grace(
    settings: &ServerFlowPlaneSettings,
    stall_window: Duration,
) -> Duration {
    settings
        .grace_minutes
        .map_or(RECONCILER_BOOT_DELAY + stall_window, |minutes| {
            Duration::minutes(i64::try_from(minutes).unwrap_or(i64::MAX))
        })
}

/// The server loop's pass clock: when this process booted and when the
/// loop last completed a pass. The loop stamps completions; the verdict
/// and the read door evaluate it. No stored state — a restart resets the
/// clock into grace. One clock per watched loop: the reconciler's and
/// the run-publish lane's scan ride one struct each.
#[derive(Debug)]
pub(crate) struct PassClock {
    booted_at: DateTime<Utc>,
    last_pass: Mutex<Option<DateTime<Utc>>>,
}

impl PassClock {
    #[must_use]
    pub(crate) fn new(booted_at: DateTime<Utc>) -> Self {
        Self {
            booted_at,
            last_pass: Mutex::new(None),
        }
    }

    /// Stamp one completed pass.
    pub(crate) fn record_pass(&self, at: DateTime<Utc>) {
        *self
            .last_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// The publish lane's stamp site: the scan closure's alias of the
    /// same completion event.
    pub(crate) fn record_scan(&self, at: DateTime<Utc>) {
        self.record_pass(at);
    }

    #[must_use]
    pub(crate) fn last_pass(&self) -> Option<DateTime<Utc>> {
        *self
            .last_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    fn booted_at(&self) -> DateTime<Utc> {
        self.booted_at
    }
}

/// The flow plane's liveness verdict, in the vocabulary the ADR-0060
/// facility already speaks. Two benign arms (`grace`, `healthy`), one
/// alarm arm (`stalled`). No exempt arm: the reconciler always runs —
/// keep the states honest.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::EnumString, strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum FlowPlaneHealth {
    /// Fresh startup, no pass completed yet, inside the grace window:
    /// the boot itself must never read as a stall.
    Grace,
    /// A pass completed within the declared stall window.
    Healthy,
    /// ALARM: no pass within the declared stall window (or no pass at
    /// all past the grace window) — the silent wedge.
    Stalled,
}

impl FlowPlaneHealth {
    /// Whether this verdict trips the alarm shape (exactly the one
    /// alarm arm today).
    #[must_use]
    pub(crate) fn is_alarm(self) -> bool {
        matches!(self, Self::Stalled)
    }
}

/// Evaluate the reconciler's verdict over its pass clock and the
/// declared thresholds. Priority mirrors the automation facility: a
/// completed pass decides by its age; before the first pass, the
/// grace window decides.
#[must_use]
pub(crate) fn evaluate(
    clock: &PassClock,
    settings: &ServerFlowPlaneSettings,
    now: DateTime<Utc>,
) -> FlowPlaneHealth {
    let stall_window = effective_stall_window(settings);
    if let Some(last_pass) = clock.last_pass() {
        if now - last_pass <= stall_window {
            return FlowPlaneHealth::Healthy;
        }
        return FlowPlaneHealth::Stalled;
    }
    if now - clock.booted_at() <= effective_grace(settings, stall_window) {
        return FlowPlaneHealth::Grace;
    }
    FlowPlaneHealth::Stalled
}

/// Facts about one flow-plane alarm trip, for logging and the
/// aggregated notification — the flow-plane twin of the automation
/// facility's notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlowPlaneAlarmNotice {
    pub component:            &'static str,
    pub state:                FlowPlaneHealth,
    /// When the component last completed its work, if ever.
    pub last_pass_at:         Option<DateTime<Utc>>,
    /// The declared stall window the trip names, in minutes.
    pub stall_window_minutes: i64,
    /// The last pass's age in minutes at detection, if any.
    pub pass_age_minutes:     Option<i64>,
    pub detected_at:          DateTime<Utc>,
}

/// The component the verdict watches. One server loop today; a second
/// watched loop keys its own latch beside this one.
const WATCHED_COMPONENT: &str = "work_reconciler";

/// The run-publish lane's component name (denkhaus/work#2313).
pub(crate) const PUBLISH_COMPONENT: &str = "run_publish";

/// The publish lane's stall window as a multiple of its scan interval:
/// ten missed scans (5 minutes at the 30 s interval) tolerate a slow
/// boot and a retrying worker while still alarming a dead lane minutes
/// after deploy — the same multiple-vocabulary as the reconciler's
/// `stall_passes`, derived from [`PUBLISH_SCAN_INTERVAL`], never a
/// prose constant.
pub(crate) const PUBLISH_STALL_SCANS: u32 = 10;

/// How long an owed publish may sit unsettled before the lane alarms
/// even though its scan clock is alive: four scans — a healthy lane
/// settles a candidate within one scan (enqueue → dispatch → record),
/// retries and the in-place transient window included. The wedged class
/// the incident showed (scan alive, nothing settles) trips here.
pub(crate) const PUBLISH_SETTLE_SCANS: u32 = 4;

/// The publish lane's stall window: [`PUBLISH_STALL_SCANS`] × the scan
/// interval.
#[must_use]
pub(crate) fn publish_stall_window() -> Duration {
    Duration::from_std(PUBLISH_SCAN_INTERVAL * PUBLISH_STALL_SCANS)
        .expect("the stall window fits a chrono duration")
}

/// The settle window an owed publish gets: [`PUBLISH_SETTLE_SCANS`] ×
/// the scan interval.
#[must_use]
pub(crate) fn publish_settle_window() -> Duration {
    Duration::from_std(PUBLISH_SCAN_INTERVAL * PUBLISH_SETTLE_SCANS)
        .expect("the settle window fits a chrono duration")
}

/// The publish lane's fresh-startup grace: one stall window from boot —
/// the scan fires immediately at spawn, so a slow FIRST scan is the
/// only legitimate young-lane shape (the reconciler facility's
/// derivation, without its boot delay).
#[must_use]
pub(crate) fn publish_in_grace(booted_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now - booted_at <= publish_stall_window()
}

/// Episode-latched flow-plane evaluation: one alarm per component per
/// episode — the latch re-arms when the verdict leaves the alarm (a
/// fresh pass), exactly the automation facility's discipline.
#[derive(Debug, Default)]
pub(crate) struct FlowPlaneWatchdog {
    latched: Option<FlowPlaneHealth>,
}

impl FlowPlaneWatchdog {
    /// Pure decision step. Returns the trip notice only on the
    /// transition INTO the alarm (a latch flip has no other arm to
    /// flip into today, but the transition test keeps the shape if a
    /// second alarm arm arrives). `component` names the watched lane —
    /// the reconciler's server loop and the publish lane share the
    /// latch discipline, each with its own watchdog instance.
    fn check(
        &mut self,
        component: &'static str,
        verdict: FlowPlaneHealth,
        stall_window_minutes: i64,
        last_pass_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<FlowPlaneAlarmNotice> {
        if !verdict.is_alarm() {
            self.latched = None;
            return None;
        }
        if self.latched == Some(verdict) {
            return None;
        }
        self.latched = Some(verdict);
        Some(FlowPlaneAlarmNotice {
            component,
            state: verdict,
            last_pass_at,
            stall_window_minutes,
            pass_age_minutes: last_pass_at.map(|at| (now - at).num_minutes()),
            detected_at: now,
        })
    }
}

/// Drive one flow-plane health evaluation against the live clock: the
/// pure decision step, one WARN event plus one aggregated notification
/// per episode. Returns the trip so tests can assert it without
/// scraping log output.
pub(crate) async fn check_flow_plane_health(
    state: &AppState,
    watchdog: &mut FlowPlaneWatchdog,
    now: DateTime<Utc>,
) -> Option<FlowPlaneAlarmNotice> {
    let settings = state.server_settings().server.flow_plane;
    let stall_window_minutes = effective_stall_window(&settings).num_minutes();
    let verdict = evaluate(&state.flow_plane_clock, &settings, now);
    let last_pass_at = state.flow_plane_clock.last_pass();
    let notice = watchdog.check(
        WATCHED_COMPONENT,
        verdict,
        stall_window_minutes,
        last_pass_at,
        now,
    );
    if let Some(notice) = notice.as_ref() {
        warn!(
            component = notice.component,
            state = %notice.state,
            stall_window_minutes = notice.stall_window_minutes,
            last_pass_at = ?notice.last_pass_at,
            pass_age_minutes = ?notice.pass_age_minutes,
            "Flow plane alarm: the server loop stopped completing its work \
             (denkhaus/work#2170 — no auto-repair, needs-user per ADR-0019)"
        );
        if let Some(notifier) = state.automation_health_notifier.as_ref() {
            notifier.notify_flow_plane_alarm(notice).await;
        }
    }
    notice
}

/// One publish lane's owed-publish facts at a read instant: the
/// candidates the scan would offer (succeeded runs inside the backlog
/// lookback with no `run.branch_published` record) beside the oldest
/// candidate's completion age — the settle-age the alarm reads — and
/// whether the settle check's index seek disagrees with the record table
/// itself (denkhaus/work#2313).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwedPublishFacts {
    pub candidates:              usize,
    pub oldest_age:              Option<Duration>,
    pub settle_index_divergence: bool,
}

/// Read the lane's owed-publish facts off the same query the scan
/// offers from: `completed_after` is the moving backlog lookback (a run
/// finished before it is deliberately left unpublished — never an
/// alarm). Bounded by the scan's own limit. The settle-index divergence
/// rides along: a seek path that answers from a torn index
/// phantom-settles runs while every other read surface stays truthful,
/// and the verdict must not call that healthy.
pub(crate) async fn read_owed_publish(
    state: &AppState,
    now: DateTime<Utc>,
) -> anyhow::Result<OwedPublishFacts> {
    let cutoff_ms =
        (now - Duration::from_std(PUBLISH_BACKLOG_LOOKBACK).unwrap_or_default()).timestamp_millis();
    let candidates = state
        .stores
        .run_summaries
        .list_run_publish_candidates(cutoff_ms, super::run_publish::PUBLISH_SCAN_LIMIT)
        .await
        .context("owed publish candidates read failed")?;
    let divergence = state
        .stores
        .run_summaries
        .platform_records()
        .settle_index_divergence()
        .await
        .context("settle index divergence read failed")?;
    let now_ms = now.timestamp_millis();
    let oldest_age = candidates
        .iter()
        .map(|(_, completed_at_ms)| now_ms - completed_at_ms)
        .max()
        .map(|age_ms| Duration::milliseconds(age_ms));
    Ok(OwedPublishFacts {
        candidates: candidates.len(),
        oldest_age,
        settle_index_divergence: divergence.is_some(),
    })
}

/// Evaluate the publish lane's verdict over its scan clock and the
/// owed-publish read (denkhaus/work#2313). Priority: a dead scan clock
/// past the stall window is the wedge itself; a fresh boot is grace;
/// once the lane had its chance (a scan completed, or grace is over), an
/// owed candidate past the settle window is the silent no-settle class
/// (scan alive, nothing lands — or the lane never spawned at all, the
/// deployed-build incident); anything else is healthy. No exempt arm:
/// the lane always runs.
#[must_use]
pub(crate) fn evaluate_publish_lane(
    clock: &PassClock,
    owed: &OwedPublishFacts,
    now: DateTime<Utc>,
) -> FlowPlaneHealth {
    let stall_window = publish_stall_window();
    let had_chance = clock.last_pass().is_some() || !publish_in_grace(clock.booted_at(), now);
    if let Some(last_scan) = clock.last_pass() {
        if now - last_scan > stall_window {
            return FlowPlaneHealth::Stalled;
        }
    } else if !publish_in_grace(clock.booted_at(), now) {
        return FlowPlaneHealth::Stalled;
    }
    // A settle read the table contradicts is the incident's silent
    // signature (denkhaus/work#2313): the scan ticks, nothing appears
    // owed, and the debt grows unseen. Grace does not shield it — the
    // boot heal repairs the index before the supervisors spawn, so a
    // divergence that survives into the lane's read is a live fault.
    if owed.settle_index_divergence {
        return FlowPlaneHealth::Stalled;
    }
    if had_chance {
        if let Some(oldest_age) = owed.oldest_age {
            if oldest_age > publish_settle_window() {
                return FlowPlaneHealth::Stalled;
            }
        }
    }
    if clock.last_pass().is_none() {
        return FlowPlaneHealth::Grace;
    }
    FlowPlaneHealth::Healthy
}

/// Drive one publish-lane health evaluation against the live clock and
/// the owed-publish read: the pure decision step, one WARN event plus
/// one aggregated notification per episode. Returns the trip so tests
/// can assert it without scraping log output.
pub(crate) async fn check_publish_lane_health(
    state: &AppState,
    watchdog: &mut FlowPlaneWatchdog,
    now: DateTime<Utc>,
) -> Option<FlowPlaneAlarmNotice> {
    let owed = match read_owed_publish(state, now).await {
        Ok(owed) => owed,
        Err(error) => {
            warn!(
                error = ?error,
                "publish lane health: the owed-publish read failed"
            );
            return None;
        }
    };
    let stall_window_minutes = publish_stall_window().num_minutes();
    let verdict = evaluate_publish_lane(&state.publish_lane_clock, &owed, now);
    let last_scan_at = state.publish_lane_clock.last_pass();
    let notice = watchdog.check(
        PUBLISH_COMPONENT,
        verdict,
        stall_window_minutes,
        last_scan_at,
        now,
    );
    if let Some(notice) = notice.as_ref() {
        warn!(
            component = notice.component,
            state = %notice.state,
            stall_window_minutes = notice.stall_window_minutes,
            last_scan_at = ?notice.last_pass_at,
            scan_age_minutes = ?notice.pass_age_minutes,
            owed_candidates = owed.candidates,
            oldest_owed_age_minutes = owed.oldest_age.map(|age| age.num_minutes()),
            "Publish lane alarm: succeeded runs with owed branch publishes \
             are not settling (denkhaus/work#2313 — no auto-repair, \
             needs-user per ADR-0019)"
        );
        if owed.settle_index_divergence {
            warn!(
                "Publish lane settle check: the platform_records index seek \
                 disagrees with the record table itself — runs are settled by \
                 reads the rows do not support. The boot heal REINDEXes the \
                 table; until the next restart the lane holds its work \
                 (denkhaus/work#2313)"
            );
        }
        if let Some(notifier) = state.automation_health_notifier.as_ref() {
            notifier.notify_flow_plane_alarm(notice).await;
        }
    }
    notice
}

/// The line-health watchdog loop: an independent vantage over the
/// watched loops' pass clocks (the reconciler's server loop and the
/// publish lane's scan, denkhaus/work#2170 + denkhaus/work#2313),
/// ticking at the reconciler's own cadence — the publish scan interval
/// is the same 30 s — so a wedge alarms within one window plus one
/// tick. Each check reads only in-process clocks and store reads, so
/// the loop needs no bound of its own beyond the notify.
pub(crate) fn spawn_line_health_watchdog(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let shutdown = state.shutdown_token();
        let mut flow_plane_watchdog = FlowPlaneWatchdog::default();
        let mut publish_watchdog = FlowPlaneWatchdog::default();
        let mut ticker = interval(PASS_INTERVAL.to_std().expect("pass interval is valid"));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = ticker.tick() => {}
            }
            if state.is_shutting_down() {
                return;
            }
            check_flow_plane_health(&state, &mut flow_plane_watchdog, Utc::now()).await;
            check_publish_lane_health(&state, &mut publish_watchdog, Utc::now()).await;
        }
    })
}

/// The flow-plane verdict as the read door carries it: the evaluated
/// state beside the declared windows and the pass facts a human needs
/// to read the verdict against.
#[must_use]
pub(crate) fn flow_plane_view(
    clock: &PassClock,
    settings: &ServerFlowPlaneSettings,
    now: DateTime<Utc>,
) -> ApiFlowPlaneHealth {
    let verdict = evaluate(clock, settings, now);
    let stall_window = effective_stall_window(settings);
    let last_pass_at = clock.last_pass();
    let state = match verdict {
        FlowPlaneHealth::Grace => FlowPlaneHealthState::Grace,
        FlowPlaneHealth::Healthy => FlowPlaneHealthState::Healthy,
        FlowPlaneHealth::Stalled => FlowPlaneHealthState::Stalled,
    };
    ApiFlowPlaneHealth {
        component: WATCHED_COMPONENT.to_string(),
        state,
        stall_window_seconds: stall_window.num_seconds(),
        grace_seconds: effective_grace(settings, stall_window).num_seconds(),
        last_pass_at,
        pass_age_seconds: last_pass_at.map(|at| (now - at).num_seconds()),
    }
}

/// The publish lane's read-door view (denkhaus/work#2313): the verdict
/// beside the lane's windows, the `run.branch_published` records the
/// trailing 24 h window recorded (the flow metric — a dead lane shows
/// as zero records long before a human looks at a queue), and the
/// owed-publish facts the verdict read.
pub(crate) async fn publish_lane_view(
    state: &AppState,
    now: DateTime<Utc>,
) -> anyhow::Result<ApiPublishLaneHealth> {
    let owed = read_owed_publish(state, now).await?;
    let verdict = evaluate_publish_lane(&state.publish_lane_clock, &owed, now);
    let state_arm = match verdict {
        FlowPlaneHealth::Grace => PublishLaneHealthState::Grace,
        FlowPlaneHealth::Healthy => PublishLaneHealthState::Healthy,
        FlowPlaneHealth::Stalled => PublishLaneHealthState::Stalled,
    };
    let window_start = now - METRICS_WINDOW;
    let records_24h = records_in_window(
        &state.stores.run_summaries.platform_records(),
        PlatformRecordKind::RunBranchPublished,
        window_start,
        |_| true,
    )
    .await?
    .len();
    let stall_window = publish_stall_window();
    let last_scan_at = state.publish_lane_clock.last_pass();
    Ok(ApiPublishLaneHealth {
        component: PUBLISH_COMPONENT.to_string(),
        state: state_arm,
        stall_window_seconds: stall_window.num_seconds(),
        settle_window_seconds: publish_settle_window().num_seconds(),
        last_scan_at,
        scan_age_seconds: last_scan_at.map(|at| (now - at).num_seconds()),
        records_24h: i64::try_from(records_24h).unwrap_or(i64::MAX),
        owed_candidates: i64::try_from(owed.candidates).unwrap_or(i64::MAX),
        oldest_owed_age_seconds: owed.oldest_age.map(|age| age.num_seconds()),
    })
}

/// The landing-gate metrics over the trailing [`METRICS_WINDOW`],
/// computed from the existing tables — the read door's body.
///
/// Errors are read failures (a store could not answer); the door maps
/// them to a 500 and the caller retries — nothing cached, nothing
/// stale.
pub(crate) async fn line_metrics(
    state: &AppState,
    now: DateTime<Utc>,
) -> anyhow::Result<ApiLineMetrics> {
    let window_start = now - METRICS_WINDOW;
    let records = state.stores.run_summaries.platform_records();

    // `blocked_count`: the blocked column's current size, straight off
    // the run summaries' status column.
    let blocked_count = state
        .stores
        .run_summaries
        .list_by_statuses(&[RunStatusKind::Blocked], now)
        .await
        .context("blocked column read failed")?
        .len();
    // Row counts fit an i64 by construction; the bound documents it.
    let blocked_count = i64::try_from(blocked_count).unwrap_or(i64::MAX);

    // `zero_work_parks_24h`: runs whose BLOCKED transition the window
    // recorded, minus the runs the claim ledger ever held a claim for
    // (live or terminal — a run that claimed, released and then parked
    // did work; the two stores read separately, the subtraction is the
    // join the split stores cannot express in one query).
    let parked = parked_run_ids_in_window(&records, window_start).await?;
    let claimed = state
        .work_store()
        .claimed_run_ids()
        .await
        .context("claimed run ids read failed")?;
    let zero_work_count = parked.difference(&claimed).count();
    let zero_work_parks_24h = i64::try_from(zero_work_count).unwrap_or(i64::MAX);

    // `starved_claims`: awaiting_merge claims past the escalation's
    // own bound (the declared `AWAITING_MERGE_ESCALATION_AFTER`), read
    // off the entry events — the escalation's window is the metric's
    // parameter, never a second prose copy.
    let starved_claims = state
        .work_store()
        .count_starved_awaiting_merge_claims(now - fabro_work::AWAITING_MERGE_ESCALATION_AFTER)
        .await
        .context("starved claims read failed")?
        .cast_signed();

    // `merge_latency_p50_p95_hours`: per run whose PR merged in the
    // window, PR created (the `pull_request.created` record) to PR
    // merged (the `pull_request.merged` record) — latencies from
    // timestamps, percentiles nearest-rank.
    let merged = records_in_window(
        &records,
        PlatformRecordKind::PullRequestMerged,
        window_start,
        |_| true,
    )
    .await?;
    let mut latencies_ms = Vec::with_capacity(merged.len());
    for (run_id, merged_at) in &merged {
        let created = records
            .read_kind(run_id, PlatformRecordKind::PullRequestCreated)
            .await
            .context("pull request creation records read failed")?;
        // The PR that merged is the newest creation at or before the
        // merge instant (a run may have created, closed and re-created
        // before the merge landed).
        if let Some(created_at) = created
            .iter()
            .map(record_at_ms)
            .filter(|at| *at <= *merged_at)
            .max()
        {
            latencies_ms.push(merged_at - created_at);
        }
    }
    latencies_ms.sort_unstable();
    let sample_count = latencies_ms.len();
    let merge_latency_p50_p95_hours = (!latencies_ms.is_empty()).then(|| {
        let p50 = percentile_ms(&latencies_ms, 50);
        let p95 = percentile_ms(&latencies_ms, 95);
        LineMetricsMergeLatencyP50P95Hours {
            sample_count: i64::try_from(sample_count).unwrap_or(i64::MAX),
            p50_hours:    milliseconds_to_hours(p50),
            p95_hours:    milliseconds_to_hours(p95),
        }
    });

    Ok(ApiLineMetrics {
        zero_work_parks_24h,
        starved_claims,
        merge_latency_p50_p95_hours,
        blocked_count,
    })
}

/// Milliseconds since the epoch a stored platform record was appended.
fn record_at_ms(stored: &StoredPlatformRecord) -> i64 {
    stored.recorded_at.cast_signed()
}

fn milliseconds_to_hours(milliseconds: i64) -> f64 {
    milliseconds as f64 / 3_600_000.0
}

/// Nearest-rank percentile over a sorted ascending sample.
fn percentile_ms(sorted_ascending: &[i64], percentile: u32) -> i64 {
    let total = sorted_ascending.len();
    let rank = u64::from(percentile.clamp(1, 100));
    let total = u64::try_from(total).unwrap_or(u64::MAX);
    // The 1-based nearest rank: ceil(rank/100 × n); rank ≥ 1 and
    // n ≥ 1 keep it at 1.
    let one_based = (rank * total).div_ceil(100);
    let index = usize::try_from(one_based).unwrap_or(usize::MAX).max(1) - 1;
    sorted_ascending[index.min(sorted_ascending.len() - 1)]
}

/// The `(run id, append instant)` pairs of one record kind inside the
/// window, newest first, paged until the page reaches past the window
/// start; `predicate` narrows within the kind (the page filter is the
/// kind, the predicate is the metric's). The page bound is the
/// resource guard: 200 pages of 500 records is two orders of
/// magnitude past a day of line flow, and a page entirely older than
/// the window stops the walk first.
async fn records_in_window<P>(
    records: &PlatformRecordStore,
    kind: PlatformRecordKind,
    window_start: DateTime<Utc>,
    mut predicate: P,
) -> anyhow::Result<Vec<(RunId, i64)>>
where
    P: FnMut(&PlatformRecord) -> bool,
{
    const PAGE: usize = 500;
    const MAX_PAGES: usize = 200;
    let window_start_ms = window_start.timestamp_millis();
    let mut matched = Vec::new();
    let mut offset = 0usize;
    loop {
        let (rows, _) = records
            .read_kind_global(kind, true, PAGE, offset, None, None, None, None)
            .await
            .context("platform records page read failed")?;
        let mut reached_past = rows.is_empty();
        for (run_id, stored) in &rows {
            let at = record_at_ms(stored);
            if at < window_start_ms {
                reached_past = true;
                continue;
            }
            if predicate(&stored.record) {
                matched.push((*run_id, at));
            }
        }
        offset += PAGE;
        if reached_past || rows.len() < PAGE || offset >= PAGE * MAX_PAGES {
            return Ok(matched);
        }
    }
}

/// The runs whose BLOCKED transition (the park) the window recorded —
/// the park population's entry events, deduped per run.
async fn parked_run_ids_in_window(
    records: &PlatformRecordStore,
    window_start: DateTime<Utc>,
) -> anyhow::Result<HashSet<RunId>> {
    let transitions = records_in_window(
        records,
        PlatformRecordKind::RunLifecycle,
        window_start,
        |record| {
            matches!(
                record,
                PlatformRecord::RunLifecycle(lifecycle)
                    if lifecycle.transition == RunLifecycleKind::Blocked
            )
        },
    )
    .await?;
    Ok(transitions.into_iter().map(|(run_id, _)| run_id).collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{Duration, TimeZone, Utc};
    use fabro_types::settings::server::ServerFlowPlaneSettings;

    use super::{
        DEFAULT_STALL_PASSES, FlowPlaneHealth, FlowPlaneWatchdog, PassClock, effective_grace,
        effective_stall_window, evaluate,
    };
    use crate::server::work_reconciler::{PASS_INTERVAL, RECONCILER_BOOT_DELAY};

    /// A fixed evaluation instant: the boundary assertions pin one
    /// `now`, the same discipline the automation facility's tests use
    /// (two live `Utc::now()` reads differ by microseconds and flip an
    /// at-or-inside boundary).
    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 12, 9, 15, 0).unwrap()
    }

    fn clock_booted(minutes_ago: i64) -> PassClock {
        PassClock::new(now() - Duration::minutes(minutes_ago))
    }

    fn settings() -> ServerFlowPlaneSettings {
        ServerFlowPlaneSettings::default()
    }

    /// The declared windows derive from the reconciler's own
    /// constants: the default stall window is
    /// `DEFAULT_STALL_PASSES × PASS_INTERVAL`, the default grace the
    /// boot delay plus one stall window — no prose copies.
    #[test]
    fn the_declared_windows_derive_from_the_reconcilers_constants() {
        let stall_window = effective_stall_window(&settings());
        let default_passes = i32::try_from(DEFAULT_STALL_PASSES).expect("default passes fit i32");
        assert_eq!(
            stall_window,
            PASS_INTERVAL * default_passes,
            "stall window = default passes × the pass interval"
        );
        assert_eq!(
            effective_grace(&settings(), stall_window),
            RECONCILER_BOOT_DELAY + stall_window,
            "grace = boot delay + one stall window"
        );

        // A declaration replaces the derivation, never adds to it.
        let declared = ServerFlowPlaneSettings {
            stall_passes:  Some(2),
            grace_minutes: Some(3),
        };
        assert_eq!(effective_stall_window(&declared), PASS_INTERVAL * 2);
        assert_eq!(
            effective_grace(&declared, stall_window),
            Duration::minutes(3)
        );
    }

    /// BENIGN: fresh startup with no pass yet is grace — the boot
    /// (whose first pass waits out the reconciler's boot delay) must
    /// never read as a stall; past the grace window with still no pass
    /// it alarms.
    #[test]
    fn a_fresh_boot_is_grace_until_the_window_passes() {
        let stall_window = effective_stall_window(&settings());
        let grace = effective_grace(&settings(), stall_window);
        let young = clock_booted(0);
        assert_eq!(evaluate(&young, &settings(), now()), FlowPlaneHealth::Grace);

        // At the boundary the grace still holds (at-or-inside).
        let at_boundary = PassClock::new(now() - grace);
        assert_eq!(
            evaluate(&at_boundary, &settings(), now()),
            FlowPlaneHealth::Grace
        );

        let past = PassClock::new(now() - grace - Duration::seconds(1));
        assert_eq!(
            evaluate(&past, &settings(), now()),
            FlowPlaneHealth::Stalled,
            "no first pass past the grace window is the silent wedge"
        );
    }

    /// BENIGN: a fresh pass is healthy whatever the boot age; ALARM:
    /// the pass clock frozen past the stall window reads stalled — the
    /// wedge the verdict exists to name.
    #[test]
    fn the_pass_clock_decides_healthy_versus_stalled() {
        let stall_window = effective_stall_window(&settings());
        let old_boot = clock_booted(RECONCILER_BOOT_DELAY.num_minutes() * 10);
        old_boot.record_pass(now() - stall_window);
        assert_eq!(
            evaluate(&old_boot, &settings(), now()),
            FlowPlaneHealth::Healthy,
            "at the boundary the pass is still fresh (at-or-inside)"
        );

        old_boot.record_pass(now() - stall_window - Duration::seconds(1));
        assert_eq!(
            evaluate(&old_boot, &settings(), now()),
            FlowPlaneHealth::Stalled
        );

        // Grace never masks a recorded pass: the clock decides.
        let young = clock_booted(0);
        young.record_pass(now() - stall_window - Duration::seconds(1));
        assert_eq!(
            evaluate(&young, &settings(), now()),
            FlowPlaneHealth::Stalled
        );
    }

    /// The stall window is a declaration: a tighter `stall_passes`
    /// stalls where the default still tolerates.
    #[test]
    fn the_stall_window_is_declared() {
        let declared = ServerFlowPlaneSettings {
            stall_passes:  Some(2),
            grace_minutes: None,
        };
        let clock = clock_booted(RECONCILER_BOOT_DELAY.num_minutes() * 10);
        clock.record_pass(now() - PASS_INTERVAL * 3);
        assert_eq!(
            evaluate(&clock, &declared, now()),
            FlowPlaneHealth::Stalled,
            "3 passes old is past the declared 2-pass window"
        );
        assert_eq!(
            evaluate(&clock, &settings(), now()),
            FlowPlaneHealth::Healthy,
            "the default 10-pass window still tolerates it"
        );
    }

    /// Exactly one arm is the alarm.
    #[test]
    fn exactly_the_stalled_arm_is_an_alarm() {
        assert!(!FlowPlaneHealth::Grace.is_alarm());
        assert!(!FlowPlaneHealth::Healthy.is_alarm());
        assert!(FlowPlaneHealth::Stalled.is_alarm());
        assert_eq!(FlowPlaneHealth::Stalled.to_string(), "stalled");
        assert_eq!(FlowPlaneHealth::Grace.to_string(), "grace");
        assert_eq!(FlowPlaneHealth::Healthy.to_string(), "healthy");
    }

    /// The alarm shape (red-first, the facility-level pin): the first
    /// stalled pass trips ONCE, repeat evaluations stay silent for the
    /// episode, a fresh pass re-arms the latch, and a later wedge trips
    /// again.
    #[test]
    fn one_alarm_per_episode_and_the_latch_re_arms() {
        let stall_window = effective_stall_window(&settings());
        let clock = clock_booted(RECONCILER_BOOT_DELAY.num_minutes() * 10);
        clock.record_pass(now() - stall_window - Duration::seconds(1));
        let last_pass = clock.last_pass();
        let now = now();

        let mut watchdog = FlowPlaneWatchdog::default();
        let stall_window_minutes = stall_window.num_minutes();
        let first = watchdog.check(
            super::WATCHED_COMPONENT,
            evaluate(&clock, &settings(), now),
            stall_window_minutes,
            last_pass,
            now,
        );
        assert!(first.is_some(), "the wedge trips");
        assert_eq!(first.expect("tripped").state, FlowPlaneHealth::Stalled);

        assert!(
            watchdog
                .check(
                    super::WATCHED_COMPONENT,
                    evaluate(&clock, &settings(), now),
                    stall_window_minutes,
                    last_pass,
                    now,
                )
                .is_none(),
            "one alarm per episode"
        );

        // Recovery re-arms: a fresh pass, then the wedge again.
        clock.record_pass(now);
        let fresh = clock.last_pass();
        assert!(
            watchdog
                .check(
                    super::WATCHED_COMPONENT,
                    evaluate(&clock, &settings(), now),
                    stall_window_minutes,
                    fresh,
                    now,
                )
                .is_none(),
            "recovery is silent"
        );
        let wedged_again = now + stall_window + Duration::seconds(1);
        let second = watchdog.check(
            super::WATCHED_COMPONENT,
            evaluate(&clock, &settings(), wedged_again),
            stall_window_minutes,
            fresh,
            wedged_again,
        );
        assert!(second.is_some(), "the latch re-armed on recovery");
    }

    /// The read-door view carries the evaluated state beside the
    /// declared windows and the pass facts.
    #[test]
    fn the_view_names_the_verdict_and_the_declared_windows() {
        let settings = settings();
        let stall_window = effective_stall_window(&settings);
        let clock = clock_booted(RECONCILER_BOOT_DELAY.num_minutes() * 10);
        clock.record_pass(now() - Duration::seconds(1));
        let view = super::flow_plane_view(&clock, &settings, now());
        assert_eq!(view.component, "work_reconciler");
        assert_eq!(view.state, fabro_api::types::FlowPlaneHealthState::Healthy);
        assert_eq!(view.stall_window_seconds, stall_window.num_seconds());
        assert_eq!(
            view.grace_seconds,
            effective_grace(&settings, stall_window).num_seconds()
        );
        assert!(view.last_pass_at.is_some());
        assert!(view.pass_age_seconds.is_some());
    }

    /// The watchdog spawn is shutdown-aware: cancelling the token
    /// returns the task. (The loop body's liveness is the facility
    /// suite's; the spawn is wiring.)
    #[tokio::test]
    async fn the_watchdog_spawn_shuts_down() {
        let state = crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .build();
        let handle = super::spawn_line_health_watchdog(Arc::clone(&state));
        state.shutdown_token().cancel();
        let _ = handle.await;
    }

    // ── The publish lane's liveness (denkhaus/work#2313) ──────────

    /// The windows derive from the scan interval, never prose copies.
    #[test]
    fn the_publish_lane_windows_derive_from_the_scan_interval() {
        let interval_secs = super::PUBLISH_SCAN_INTERVAL.as_secs().cast_signed();
        assert_eq!(
            super::publish_stall_window().num_seconds(),
            interval_secs * i64::from(super::PUBLISH_STALL_SCANS)
        );
        assert_eq!(
            super::publish_settle_window().num_seconds(),
            interval_secs * i64::from(super::PUBLISH_SETTLE_SCANS)
        );
    }

    /// A fresh boot (no scan yet, inside the grace window) is grace —
    /// the boot itself must never read as a stall.
    #[test]
    fn a_fresh_publish_lane_boot_is_grace() {
        let clock = PassClock::new(now());
        let owed = super::OwedPublishFacts {
            candidates:              0,
            oldest_age:              None,
            settle_index_divergence: false,
        };
        assert_eq!(
            super::evaluate_publish_lane(&clock, &owed, now()),
            FlowPlaneHealth::Grace
        );
    }

    /// BENIGN: a fresh scan with nothing owed is healthy. ALARM arms:
    /// the scan clock frozen past the stall window (the dead lane), and
    /// a live clock with an owed candidate past its settle window (the
    /// scan-runs-but-nothing-settles wedge).
    #[test]
    fn the_publish_lane_verdict_names_the_wedge_arms() {
        let settle_window = super::publish_settle_window();
        let stall_window = super::publish_stall_window();

        // Healthy: the scan ran, the settle window is clean.
        let alive = PassClock::new(now() - Duration::hours(1));
        alive.record_scan(now() - super::PUBLISH_SCAN_INTERVAL);
        let owed_none = super::OwedPublishFacts {
            candidates:              0,
            oldest_age:              None,
            settle_index_divergence: false,
        };
        assert_eq!(
            super::evaluate_publish_lane(&alive, &owed_none, now()),
            FlowPlaneHealth::Healthy
        );

        // ALARM arm 1: no scan within the stall window — the dead lane.
        let dead = PassClock::new(now() - Duration::hours(1));
        dead.record_scan(now() - stall_window - Duration::seconds(1));
        assert_eq!(
            super::evaluate_publish_lane(&dead, &owed_none, now()),
            FlowPlaneHealth::Stalled,
            "a lane that stopped scanning is the wedge"
        );

        // ALARM arm 2: the scan is alive but an owed candidate sits
        // past its settle window — the silent no-settle class.
        let owed_old = super::OwedPublishFacts {
            candidates:              1,
            oldest_age:              Some(settle_window + Duration::seconds(1)),
            settle_index_divergence: false,
        };
        assert_eq!(
            super::evaluate_publish_lane(&alive, &owed_old, now()),
            FlowPlaneHealth::Stalled,
            "scan alive, nothing settles — the incident's signature"
        );

        // At the boundary the owed candidate is still tolerated
        // (at-or-inside), and an empty debt never alarms.
        let owed_boundary = super::OwedPublishFacts {
            candidates:              1,
            oldest_age:              Some(settle_window),
            settle_index_divergence: false,
        };
        assert_eq!(
            super::evaluate_publish_lane(&alive, &owed_boundary, now()),
            FlowPlaneHealth::Healthy
        );
    }

    /// A settle read the record table contradicts is the wedge itself
    /// (denkhaus/work#2313): the scan ticks, nothing appears owed, and the
    /// debt grows unseen behind phantom settles. The verdict stalls — grace
    /// does not shield it, because the boot heal repairs the index before
    /// the lane's first scan.
    #[test]
    fn a_diverging_settle_index_stalls_the_lane_over_grace() {
        let diverged = super::OwedPublishFacts {
            candidates:              0,
            oldest_age:              None,
            settle_index_divergence: true,
        };

        let alive = PassClock::new(now() - Duration::hours(1));
        alive.record_scan(now() - super::PUBLISH_SCAN_INTERVAL);
        assert_eq!(
            super::evaluate_publish_lane(&alive, &diverged, now()),
            FlowPlaneHealth::Stalled,
            "a live scan over phantom settles is not healthy"
        );

        let young = PassClock::new(now() - Duration::seconds(10));
        assert_eq!(
            super::evaluate_publish_lane(&young, &diverged, now()),
            FlowPlaneHealth::Stalled,
            "grace never shields a settle read the table contradicts"
        );
    }

    /// Grace covers the boot: a lane with no scan yet and old owed debt
    /// (a restart adopting a backlog) reads grace, not stalled — until
    /// grace ends, when the never-spawned class alarms.
    #[test]
    fn grace_shields_the_owed_read_until_the_lane_had_its_chance() {
        let owed_old = super::OwedPublishFacts {
            candidates:              1,
            oldest_age:              Some(Duration::minutes(90)),
            settle_index_divergence: false,
        };
        let young = PassClock::new(now() - Duration::seconds(10));
        assert_eq!(
            super::evaluate_publish_lane(&young, &owed_old, now()),
            FlowPlaneHealth::Grace,
            "the boot has not had its chance to scan yet"
        );
        let past_grace =
            PassClock::new(now() - super::publish_stall_window() - Duration::seconds(1));
        assert_eq!(
            super::evaluate_publish_lane(&past_grace, &owed_old, now()),
            FlowPlaneHealth::Stalled,
            "grace over with still no scan and debt on the books — alarm"
        );
    }

    /// Seed one succeeded repository run into the test store, its view
    /// committed exactly as the projector commits it.
    async fn seed_publish_candidate(
        state: &crate::server::AppState,
        run_id: fabro_types::RunId,
        completed_at: chrono::DateTime<Utc>,
    ) {
        use fabro_types::{
            Conclusion, RunDiff, RunStatus, RunTiming, StageOutcome, SuccessReason,
            test_support as types_support,
        };

        let mut spec = types_support::test_run_spec();
        spec.settings.run.run_branch.push = false;
        spec.git = Some(fabro_types::GitContext {
            origin_url: "https://github.com/acme/widgets.git".to_string(),
            branch:     "main".to_string(),
            sha:        None,
            dirty:      fabro_types::DirtyStatus::Clean,
        });
        let mut projection =
            fabro_types::RunProjection::new(format!("run-{run_id}"), spec, completed_at);
        projection.status = RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        };
        projection.conclusion = Some(Conclusion {
            timestamp:            completed_at,
            status:               StageOutcome::Succeeded,
            timing:               RunTiming::wall_only(1_000),
            failure:              None,
            final_git_commit_sha: Some("abc123".to_string()),
            stages:               Vec::new(),
            usage:                None,
            total_retries:        0,
            diff:                 RunDiff {
                patch:   Some("diff --git a/x b/x".to_string()),
                summary: None,
            },
        });
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
            &projection,
        )
        .await
        .expect("run row seed");
        let projection_json = serde_json::to_string(&projection).expect("projection json");
        sqlx::query(
            "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
             positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
             ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
        )
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");
    }

    /// THE SIGNAL (denkhaus/work#2313 arm 3): a live scan clock with an
    /// owed succeeded run past its settle window trips the alarm — the
    /// stopped-worker class — and the notice names the lane. A clean
    /// store reports green (no trip).
    #[tokio::test]
    async fn a_stopped_publish_worker_trips_the_owed_alarm() {
        let state = crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .build();
        let run_id = fabro_types::RunId::new();
        let completed_at = now() - super::publish_settle_window() - Duration::minutes(5);
        seed_publish_candidate(&state, run_id, completed_at).await;

        // The lane had its chance: a scan completed recently, yet the
        // candidate sits unsettled past the settle window.
        state.publish_lane_clock.record_scan(now());

        let mut watchdog = FlowPlaneWatchdog::default();
        let trip = super::check_publish_lane_health(&state, &mut watchdog, now()).await;
        let trip = trip.expect("the stopped worker trips the signal");
        assert_eq!(trip.component, super::PUBLISH_COMPONENT);
        assert_eq!(trip.state, FlowPlaneHealth::Stalled);

        // One alarm per episode: the next check stays silent.
        assert!(
            super::check_publish_lane_health(&state, &mut watchdog, now())
                .await
                .is_none(),
            "one alarm per episode"
        );
    }

    /// The green arm (the control): a live lane with nothing owed
    /// reports no trip.
    #[tokio::test]
    async fn a_healthy_publish_lane_reports_green() {
        let state = crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .build();
        state.publish_lane_clock.record_scan(now());
        let mut watchdog = FlowPlaneWatchdog::default();
        assert!(
            super::check_publish_lane_health(&state, &mut watchdog, now())
                .await
                .is_none(),
            "nothing owed, the scan alive — no alarm"
        );
    }

    /// The read-door view carries the verdict, the 24 h record flow and
    /// the owed facts: a settled run counts in records_24h, an owed run
    /// shows in the candidates with its age.
    #[tokio::test]
    async fn the_publish_lane_view_reports_flow_and_owed() {
        let state = crate::test_support::TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .build();
        let owed_id = fabro_types::RunId::new();
        seed_publish_candidate(&state, owed_id, now()).await;
        // A second run settles with a skipped outcome record: the flow
        // metric counts it.
        let settled_id = fabro_types::RunId::new();
        seed_publish_candidate(&state, settled_id, now()).await;
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &settled_id,
                &fabro_store::platform_records::PlatformRecord::RunBranchPublished(
                    fabro_store::platform_records::RunBranchPublishedRecord {
                        run_branch: "fabro/run/01TEST".to_string(),
                        head_sha:   "abc123".to_string(),
                        outcome:
                            fabro_store::platform_records::RunBranchPublishOutcome::Skipped {
                                reason: "run_branch_push_disabled".to_string(),
                            },
                    },
                ),
                None,
            )
            .await
            .expect("the settled run's outcome record stores");

        state.publish_lane_clock.record_scan(now());
        let view = super::publish_lane_view(&state, now())
            .await
            .expect("the view reads");
        assert_eq!(view.component, super::PUBLISH_COMPONENT);
        assert_eq!(
            view.state,
            fabro_api::types::PublishLaneHealthState::Healthy,
            "the owed candidate is young — inside the settle window"
        );
        assert_eq!(view.records_24h, 1);
        assert_eq!(view.owed_candidates, 1);
        assert!(view.oldest_owed_age_seconds.is_some());
        assert!(view.last_scan_at.is_some());
    }
}
