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
//! The watched loop cannot watch itself: the check runs in its own
//! tiny spawn ([`spawn_flow_plane_watchdog`]) at the reconciler's own
//! cadence, reading only the in-process pass clock and the declared
//! thresholds — an independent vantage, the same split as the
//! scheduler's health pass. The notification reuses the automation
//! health notifier path (the work#1931 wiring), so both facilities
//! post through one Slack channel and one episode-latch discipline.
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
    LineMetricsMergeLatencyP50P95Hours,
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
/// reconciler last completed a pass. The reconciler stamps
/// completions; the verdict and the read door evaluate it. No stored
/// state — a restart resets the clock into grace.
#[derive(Debug)]
pub(crate) struct ReconcilerPassClock {
    booted_at: DateTime<Utc>,
    last_pass: Mutex<Option<DateTime<Utc>>>,
}

impl ReconcilerPassClock {
    #[must_use]
    pub(crate) fn new(booted_at: DateTime<Utc>) -> Self {
        Self {
            booted_at,
            last_pass: Mutex::new(None),
        }
    }

    /// Stamp one completed reconciler pass.
    pub(crate) fn record_pass(&self, at: DateTime<Utc>) {
        *self
            .last_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    #[must_use]
    fn last_pass(&self) -> Option<DateTime<Utc>> {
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
    clock: &ReconcilerPassClock,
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
    /// second alarm arm arrives).
    fn check(
        &mut self,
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
            component: WATCHED_COMPONENT,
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
    let notice = watchdog.check(verdict, stall_window_minutes, last_pass_at, now);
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

/// The flow-plane watchdog loop: an independent vantage over the
/// reconciler's pass clock, ticking at the watched loop's own cadence
/// (the pass interval) so a wedge alarms within one window plus one
/// tick. The check reads only in-process state and the notifier, so
/// the loop needs no bound of its own beyond the notify.
pub(crate) fn spawn_flow_plane_watchdog(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let shutdown = state.shutdown_token();
        let mut watchdog = FlowPlaneWatchdog::default();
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
            check_flow_plane_health(&state, &mut watchdog, Utc::now()).await;
        }
    })
}

/// The flow-plane verdict as the read door carries it: the evaluated
/// state beside the declared windows and the pass facts a human needs
/// to read the verdict against.
#[must_use]
pub(crate) fn flow_plane_view(
    clock: &ReconcilerPassClock,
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
        DEFAULT_STALL_PASSES, FlowPlaneHealth, FlowPlaneWatchdog, ReconcilerPassClock,
        effective_grace, effective_stall_window, evaluate,
    };
    use crate::server::work_reconciler::{PASS_INTERVAL, RECONCILER_BOOT_DELAY};

    /// A fixed evaluation instant: the boundary assertions pin one
    /// `now`, the same discipline the automation facility's tests use
    /// (two live `Utc::now()` reads differ by microseconds and flip an
    /// at-or-inside boundary).
    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 12, 9, 15, 0).unwrap()
    }

    fn clock_booted(minutes_ago: i64) -> ReconcilerPassClock {
        ReconcilerPassClock::new(now() - Duration::minutes(minutes_ago))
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
        let at_boundary = ReconcilerPassClock::new(now() - grace);
        assert_eq!(
            evaluate(&at_boundary, &settings(), now()),
            FlowPlaneHealth::Grace
        );

        let past = ReconcilerPassClock::new(now() - grace - Duration::seconds(1));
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
        let handle = super::spawn_flow_plane_watchdog(Arc::clone(&state));
        state.shutdown_token().cancel();
        let _ = handle.await;
    }
}
