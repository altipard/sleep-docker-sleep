//! The per-group state machine.
//!
//! ```text
//!            wake                 healthy                idle / sleep
//!  Stopped ───────► Starting ──────────────► Running ─────────────────► Stopping
//!     ▲                │ start failed            │ member died              │
//!     │                ▼                         ▼                          │
//!     │             Failed ──wake (≥10s later)──► Starting                   │
//!     └────────────────────────────────── stopped ◄─────────────────────────┘
//!                                         (wake pending? → Starting again)
//! ```
//!
//! Long operations (`docker start` + health probing, `docker stop`) run in a separate task
//! so the actor keeps reacting to signals and container events meanwhile.
//!
//! Reconciliation inspects the containers in a separate task as well. Its result never
//! overrides what a container event reported after the inspection began, and a start or stop
//! discards an inspection in flight; in both cases the actor inspects again.
//!
//! While the group runs, its resource usage is measured every [`MEASURE_INTERVAL`], also in a
//! separate task. A measurement belongs to one uninterrupted run of the containers: every
//! state change drops it, so its values never leak into the next run.
//!
//! Inputs are lossless by construction: the desired [`GroupSpec`] arrives through a
//! `watch` channel (latest value wins), wake and sleep are flags on [`Signals`], and
//! shutdown is a [`CancellationToken`]. Policy such as the retry pause after a failed start
//! lives here, not in the callers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::FAILED_RETRY_INTERVAL;
use super::activity::Activity;
use super::events::{EventBus, EventKind, SdsEvent};
use super::handle::GroupHandle;
use super::health::{Probe, probe};
use super::signals::Signals;
use super::snapshot::{GroupSnapshot, MemberSnapshot, StateKind};
use super::time::{epoch_ms, mono_ms, mono_to_epoch_ms};
use super::usage::{Reading, Sample, Usage, measure};
use crate::config::GroupSettings;
use crate::docker::{Backend, BackendError, ContainerEvent, EventAction, GroupSpec, HealthState, MemberSpec};

const PROBE_INTERVAL: Duration = Duration::from_millis(500);
/// Upper bound for one `inspect` during reconciliation, so a hanging daemon does not end it
/// for good.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra time granted to a running `docker stop` when the actor is shut down.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const MEASURE_INTERVAL: Duration = Duration::from_secs(15);
/// Upper bound for one container's stats; well below [`MEASURE_INTERVAL`].
const STATS_TIMEOUT: Duration = Duration::from_secs(5);
/// Network/API budget after Docker's own stop grace period. Short in tests to keep the
/// hanging-backend regression fast.
#[cfg(not(test))]
const DOCKER_NETWORK_GRACE: Duration = Duration::from_secs(5);
#[cfg(test)]
const DOCKER_NETWORK_GRACE: Duration = Duration::from_millis(50);

/// Loop timing; the defaults are production values, tests shorten them.
#[derive(Debug, Clone, Copy)]
pub(super) struct Timing {
    pub tick: Duration,
    pub reconcile_every_ticks: u32,
    pub measure_interval: Duration,
    pub stats_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            reconcile_every_ticks: 10,
            measure_interval: MEASURE_INTERVAL,
            stats_timeout: STATS_TIMEOUT,
        }
    }
}

#[derive(Debug)]
enum Transition {
    /// All listed container ids were started and the group is healthy.
    Started(Vec<String>),
    StartFailed(String),
    /// All listed container ids were stopped.
    Stopped(Vec<String>),
    StopFailed(String),
}

/// The newest command that could not be carried out right away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Awake,
    Asleep,
}

/// Running and health of a container, or why that is unknown.
type Seen = Result<(bool, HealthState), String>;

/// What Docker says about the containers of a group, by container id.
struct Inspection {
    started: Instant,
    seen: Vec<(String, Seen)>,
}

#[derive(Debug, Clone)]
struct MemberStatus {
    spec: MemberSpec,
    running: bool,
    health: HealthState,
    /// Last container event; an inspection that began earlier is outdated.
    event_at: Option<Instant>,
    /// Last counters, the baseline for the next measurement.
    sample: Option<Sample>,
    usage: Option<Usage>,
}

/// Everything the registry keeps per actor.
pub(super) struct ActorLink {
    pub handle: Arc<GroupHandle>,
    pub spec_tx: watch::Sender<GroupSpec>,
    pub cancel: CancellationToken,
    pub task: JoinHandle<()>,
}

pub(super) struct GroupActor {
    spec: GroupSpec,
    spec_rx: watch::Receiver<GroupSpec>,
    backend: Arc<dyn Backend>,
    activity: Arc<Activity>,
    signals: Arc<Signals>,
    cancel: CancellationToken,
    bus: Arc<EventBus>,
    state_tx: watch::Sender<GroupSnapshot>,
    container_events: broadcast::Receiver<ContainerEvent>,
    http: reqwest::Client,
    timing: Timing,
    state: StateKind,
    state_since_ms: u64,
    state_since_mono_ms: u64,
    members: Vec<MemberStatus>,
    wakes: u64,
    sleeps: u64,
    last_error: Option<String>,
    /// Monotonic ms of the last failed start; the retry pause is anchored here and survives
    /// a cleanup stop (`Failed` → `Stopping` → `Stopped`). Cleared by the next attempt.
    failed_at_mono_ms: Option<u64>,
    /// Monotonic ms since the group has been "asleep but with members running" (after a
    /// failed/partial start, an external start or a failed stop). Cleanup waits
    /// `idle_timeout` from here, so a failing `docker stop` is retried with backoff instead
    /// of every tick.
    partial_since_mono_ms: Option<u64>,
    /// After a failed `docker stop`, no automatic stop before this monotonic ms.
    stop_backoff_until_mono_ms: Option<u64>,
    /// Decided once the stop or the inspection in flight is done. The newest command replaces
    /// it, but a sleep never replaces a wake that requests wait for. Every state change clears
    /// it: it was about the state before.
    wanted: Option<Wanted>,
    /// On hold: wakes are ignored until released. Owned by the registry, which passes it
    /// to a respawned actor so a group recreated by Compose stays on hold.
    held: bool,
    transition: Option<JoinHandle<Transition>>,
    /// A failed start or stop. The group stays `Starting` or `Stopping` until the containers
    /// were inspected, so nobody sees or acts on a guess.
    failure: Option<Transition>,
    /// The inspection in flight; at most one, and never during a transition.
    inspection: Option<JoinHandle<Inspection>>,
    /// Inspect as soon as neither a transition nor an inspection is in flight.
    inspection_due: bool,
    /// The measurement in flight; at most one.
    measurement: Option<JoinHandle<Vec<Reading>>>,
    /// Monotonic ms of the last measurement started in this run of the containers.
    measure_started_mono_ms: Option<u64>,
    /// Start of the measurement that read the current baselines.
    baseline_started_mono_ms: Option<u64>,
    /// Starts of the two measurements behind the current rates, if every container has one;
    /// `None` after a failure.
    measured_window: Option<(u64, u64)>,
    measure_error: Option<String>,
    last_usage: Option<Usage>,
    /// Monotonic ms of the last measured load; only set with `busy_check`.
    last_busy_mono_ms: Option<u64>,
}

/// Spawn the actor for `spec`.
pub(super) fn spawn(
    spec: GroupSpec,
    backend: Arc<dyn Backend>,
    bus: Arc<EventBus>,
    container_events: broadcast::Receiver<ContainerEvent>,
    http: reqwest::Client,
    timing: Timing,
    held: bool,
) -> ActorLink {
    let activity = Arc::new(Activity::default());
    let signals = Arc::new(Signals::default());
    let cancel = CancellationToken::new();
    let (spec_tx, spec_rx) = watch::channel(spec.clone());
    let members: Vec<MemberStatus> = spec
        .members
        .iter()
        .cloned()
        .map(|spec| MemberStatus {
            spec,
            running: false,
            health: HealthState::None,
            event_at: None,
            sample: None,
            usage: None,
        })
        .collect();
    let mut actor = GroupActor {
        spec,
        spec_rx,
        backend,
        activity: Arc::clone(&activity),
        signals: Arc::clone(&signals),
        cancel: cancel.clone(),
        bus,
        // Placeholder; replaced with the real initial snapshot right below.
        state_tx: watch::channel(GroupSnapshot::placeholder()).0,
        container_events,
        http,
        timing,
        state: StateKind::Stopped,
        state_since_ms: epoch_ms(),
        state_since_mono_ms: mono_ms(),
        members,
        wakes: 0,
        sleeps: 0,
        last_error: None,
        failed_at_mono_ms: None,
        partial_since_mono_ms: None,
        stop_backoff_until_mono_ms: None,
        wanted: None,
        held,
        transition: None,
        failure: None,
        inspection: None,
        inspection_due: false,
        measurement: None,
        measure_started_mono_ms: None,
        baseline_started_mono_ms: None,
        measured_window: None,
        measure_error: None,
        last_usage: None,
        last_busy_mono_ms: None,
    };
    let (state_tx, state_rx) = watch::channel(actor.snapshot());
    actor.state_tx = state_tx;
    let handle = Arc::new(GroupHandle::new(actor.spec.name.clone(), activity, state_rx, signals));
    let task = tokio::spawn(async move { actor.run().await });
    ActorLink { handle, spec_tx, cancel, task }
}

impl GroupActor {
    async fn run(mut self) {
        let signals = Arc::clone(&self.signals);
        let cancel = self.cancel.clone();
        // The only inspection the loop waits for: there is no last known state yet, so a sleep
        // or hold would find nothing to stop and a wake would start a running group.
        let first = inspect(Arc::clone(&self.backend), self.member_specs());
        let Some(first) = cancel.run_until_cancelled(first).await else {
            return;
        };
        self.on_inspected(Some(first));
        self.publish();
        let mut tick = tokio::time::interval(self.timing.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ticks: u32 = 0;
        let mut events_open = true;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = signals.notified() => {
                    let pending = signals.take();
                    // Hold first: a wake that raced with it must already see the hold.
                    if let Some(held) = pending.hold {
                        self.on_hold(held);
                    }
                    if pending.sleep {
                        self.on_sleep(true);
                    }
                    if pending.force_wake {
                        self.on_wake(true);
                    } else if pending.wake {
                        self.on_wake(false);
                    }
                }
                changed = self.spec_rx.changed() => match changed {
                    Ok(()) => {
                        let spec = self.spec_rx.borrow_and_update().clone();
                        self.on_update(spec);
                    }
                    // The registry dropped us without cancelling: treat it as shutdown.
                    Err(_) => break,
                },
                ev = self.container_events.recv(), if events_open => match ev {
                    Ok(ev) => self.on_container_event(ev),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // A restart may be among the lost events: its counters start over.
                        self.reset_measurement();
                        self.request_inspection();
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // No more events: periodic reconciliation is the only observation left.
                        tracing::warn!(group = %self.spec.name, "container event stream closed; relying on reconciliation");
                        events_open = false;
                    }
                },
                result = join_task(&mut self.transition), if self.transition.is_some() => {
                    self.transition = None;
                    match result {
                        Ok(t) => self.on_transition(t),
                        Err(e) => self.on_transition(Transition::StartFailed(format!("internal task failed: {e}"))),
                    }
                }
                result = join_task(&mut self.inspection), if self.inspection.is_some() => {
                    self.inspection = None;
                    if let Err(e) = &result {
                        tracing::warn!(group = %self.spec.name, "inspection task failed: {e}");
                    }
                    self.on_inspected(result.ok());
                }
                result = join_task(&mut self.measurement), if self.measurement.is_some() => {
                    self.measurement = None;
                    self.on_measured(result);
                }
                _ = tick.tick() => {
                    ticks = ticks.wrapping_add(1);
                    self.check_idle();
                    self.begin_measurement();
                    if ticks.is_multiple_of(self.timing.reconcile_every_ticks)
                        && self.transition.is_none()
                        && self.inspection.is_none()
                    {
                        self.inspection_due = true;
                    }
                }
            }
            self.begin_inspection();
            self.publish();
        }
        self.finish().await;
    }

    /// Let a running `docker stop` finish; abandon a start (its containers stay as they are).
    async fn finish(mut self) {
        self.reset_measurement();
        self.discard_inspection();
        let Some(task) = self.transition.take() else {
            return;
        };
        if self.state == StateKind::Stopping {
            let budget = self.spec.settings.stop_timeout + SHUTDOWN_GRACE;
            if tokio::time::timeout(budget, task).await.is_err() {
                tracing::warn!(group = %self.spec.name, "stop did not finish within {budget:?} at shutdown");
            }
        } else {
            task.abort();
        }
    }

    // ----- commands ---------------------------------------------------------------------

    fn on_wake(&mut self, force: bool) {
        if self.held {
            tracing::debug!(group = %self.spec.name, "wake ignored: group is on hold");
            return;
        }
        match self.state {
            StateKind::Stopped | StateKind::Failed => {
                let since_failure = self.failed_at_mono_ms.map(|t| Duration::from_millis(mono_ms().saturating_sub(t)));
                match since_failure {
                    Some(ago) if !force && ago < FAILED_RETRY_INTERVAL => {
                        tracing::debug!(group = %self.spec.name, "wake ignored: start failed {ago:?} ago");
                    }
                    _ => self.begin_start(),
                }
            }
            StateKind::Stopping => self.wanted = Some(Wanted::Awake),
            // The start has failed already; traffic would run into the retry pause.
            StateKind::Starting if force && self.failure.is_some() => self.wanted = Some(Wanted::Awake),
            StateKind::Starting | StateKind::Running => {}
        }
    }

    fn on_sleep(&mut self, manual: bool) {
        if self.wanted == Some(Wanted::Awake) && self.activity.waiters() > 0 {
            self.emit(EventKind::Warning, "sleep requested while requests wait for the group; ignored");
            return;
        }
        match self.state {
            StateKind::Running => self.begin_stop(manual),
            // A failed or partial start may have left members running: a sleep cleans up.
            StateKind::Stopped | StateKind::Failed if self.any_running() => self.begin_stop(manual),
            // The inspection in flight shows what there is to stop.
            _ if self.inspection.is_some() => self.wanted = Some(Wanted::Asleep),
            StateKind::Starting => {
                self.emit(EventKind::Warning, "sleep requested while starting; ignored");
            }
            StateKind::Stopped | StateKind::Stopping | StateKind::Failed => self.wanted = None,
        }
    }

    fn on_hold(&mut self, held: bool) {
        if held == self.held {
            return;
        }
        self.held = held;
        self.wanted = None;
        if !held {
            self.emit(EventKind::Released, "released: the next request wakes the group");
            return;
        }
        self.emit(EventKind::Held, "on hold: requests no longer wake the group");
        // A start in progress is stopped as soon as it has finished (see `on_transition` and
        // `on_inspected`).
        if self.state != StateKind::Starting {
            self.on_sleep(true);
        }
    }

    fn on_update(&mut self, spec: GroupSpec) {
        let members_changed = spec.members != self.spec.members;
        if members_changed || spec.settings != self.spec.settings {
            self.reset_measurement();
        }
        self.spec = spec;
        if !self.spec.settings.busy_check {
            self.last_busy_mono_ms = None;
        }
        if !members_changed {
            return;
        }
        let old: Vec<MemberStatus> = std::mem::take(&mut self.members);
        self.members = self
            .spec
            .members
            .iter()
            .cloned()
            .map(|m| {
                let known = old.iter().find(|o| o.spec.id == m.id);
                MemberStatus {
                    spec: m,
                    // A member we have not seen yet (container recreated by Compose) is
                    // assumed to share the group's state until an inspection confirms it, so
                    // a daemon that is unreachable right now does not flap a Running group.
                    running: known.map_or(self.state == StateKind::Running, |k| k.running),
                    health: known.map(|k| k.health).unwrap_or_default(),
                    event_at: known.and_then(|k| k.event_at),
                    sample: None,
                    usage: None,
                }
            })
            .collect();
        // During a transition the result handler notices the changed member list itself.
        if self.transition.is_none() {
            self.request_inspection();
        }
    }

    // ----- transitions ------------------------------------------------------------------

    fn begin_start(&mut self) {
        // Count the attempt first: waiters resolve on `wakes_total > before`, also when the
        // attempt fails right here.
        self.wakes += 1;
        self.failed_at_mono_ms = None;
        self.discard_inspection();
        if self.members.is_empty() {
            self.last_error = Some("no containers in this group".into());
            self.set_state(StateKind::Failed);
            self.emit(EventKind::StartFailed, "cannot wake: no containers in this group");
            return;
        }
        self.set_state(StateKind::Starting);
        self.emit(EventKind::Waking, format!("starting {} container(s)", self.members.len()));
        let backend = Arc::clone(&self.backend);
        let members = self.member_specs();
        let settings = self.spec.settings.clone();
        let http = self.http.clone();
        self.transition = Some(tokio::spawn(start_group(backend, members, settings, http)));
    }

    fn begin_stop(&mut self, manual: bool) {
        self.sleeps += 1;
        self.discard_inspection();
        self.partial_since_mono_ms = None;
        let why = if self.held {
            "put on hold".to_owned()
        } else if manual {
            "sleep requested".to_owned()
        } else if self.state == StateKind::Running {
            format!("idle for {}", humantime::format_duration(self.spec.settings.idle_timeout))
        } else {
            "containers left running by a failed or partial start".to_owned()
        };
        self.set_state(StateKind::Stopping);
        self.emit(EventKind::Sleeping, format!("stopping {} container(s): {why}", self.members.len()));
        let backend = Arc::clone(&self.backend);
        let members = self.member_specs();
        let timeout = self.spec.settings.stop_timeout;
        self.transition = Some(tokio::spawn(stop_group(backend, members, timeout)));
    }

    fn on_transition(&mut self, t: Transition) {
        match t {
            Transition::Started(ids) => {
                for m in &mut self.members {
                    if ids.contains(&m.spec.id) {
                        m.running = true;
                    }
                }
                self.last_error = None;
                self.failed_at_mono_ms = None;
                self.activity.mark();
                if self.all_running() {
                    self.set_state(StateKind::Running);
                    self.emit(EventKind::Running, "ready, forwarding traffic");
                    if self.held {
                        // Put on hold while starting.
                        self.begin_stop(true);
                    }
                } else if self.held {
                    self.begin_stop(true);
                } else {
                    // The member list changed while we were starting (container recreated).
                    self.emit(EventKind::Waking, "members changed during start; starting again");
                    self.begin_start();
                }
            }
            Transition::Stopped(ids) => {
                self.stop_backoff_until_mono_ms = None;
                self.last_error = None;
                for m in &mut self.members {
                    if ids.contains(&m.spec.id) {
                        m.running = false;
                        m.health = HealthState::None;
                    }
                }
                let wanted = self.wanted;
                self.set_state(StateKind::Stopped);
                self.emit(EventKind::Stopped, "asleep");
                if self.members.iter().any(|m| !ids.contains(&m.spec.id)) {
                    // Members changed while stopping: look at the ones we did not touch. A
                    // pending wake waits for that, they may be running.
                    self.wanted = wanted;
                    self.request_inspection();
                } else {
                    self.carry_out(wanted);
                }
            }
            Transition::StartFailed(_) | Transition::StopFailed(_) => {
                self.failure = Some(t);
                self.request_inspection();
            }
        }
    }

    /// Carry out a command that had to wait for a stop or an inspection.
    fn carry_out(&mut self, wanted: Option<Wanted>) {
        match wanted {
            Some(Wanted::Awake) => {
                if self.state == StateKind::Stopped {
                    self.emit(EventKind::Waking, "request arrived while stopping; waking again");
                }
                self.on_wake(true);
            }
            Some(Wanted::Asleep) => self.on_sleep(true),
            None => {}
        }
    }

    fn check_idle(&mut self) {
        if self.transition.is_some() || self.activity.inflight() > 0 || self.wanted == Some(Wanted::Awake) {
            return;
        }
        let limit = u64::try_from(self.spec.settings.idle_timeout.as_millis()).unwrap_or(u64::MAX);
        let now = mono_ms();
        if self.stop_backoff_until_mono_ms.is_some_and(|until| now < until) {
            return;
        }
        match self.state {
            StateKind::Running => {
                // Without any request yet, measure from the moment the group became running.
                let last_request = self.activity.last_mono_ms().unwrap_or(self.state_since_mono_ms);
                let last_active = last_request.max(self.last_busy_mono_ms.unwrap_or(0));
                if now.saturating_sub(last_active) >= limit && self.measured_idle(last_request, now) {
                    self.begin_stop(false);
                }
            }
            // Asleep on paper, but members are running (failed/partial start, external
            // start of one member, failed stop): clean up once this has lasted idle_timeout.
            StateKind::Stopped | StateKind::Failed if self.any_running() => {
                let since = *self.partial_since_mono_ms.get_or_insert(now);
                if now.saturating_sub(since) >= limit {
                    self.begin_stop(false);
                }
            }
            StateKind::Stopped | StateKind::Failed | StateKind::Starting | StateKind::Stopping => {
                self.partial_since_mono_ms = None;
            }
        }
    }

    /// Whether the resource usage allows an automatic stop. With `busy_check` that takes a
    /// recent measurement without load. The rates are averages, so the whole time they cover
    /// must lie after the last request: otherwise the quiet time before it hides the work it
    /// began.
    fn measured_idle(&self, last_request: u64, now: u64) -> bool {
        if !self.spec.settings.busy_check {
            return true;
        }
        let max_age = u64::try_from(self.timing.measure_interval.as_millis()).unwrap_or(u64::MAX);
        self.busy().is_none()
            && self.measured_window.is_some_and(|(from, to)| from >= last_request && now.saturating_sub(to) <= max_age)
    }

    // ----- measurement ------------------------------------------------------------------

    /// Start a measurement of the running group unless one is in flight or not due yet.
    fn begin_measurement(&mut self) {
        let interval = u64::try_from(self.timing.measure_interval.as_millis()).unwrap_or(u64::MAX);
        let now = mono_ms();
        if self.state != StateKind::Running
            || self.measurement.is_some()
            || self.measure_started_mono_ms.is_some_and(|at| now.saturating_sub(at) < interval)
        {
            return;
        }
        self.measure_started_mono_ms = Some(now);
        let members = self.member_specs();
        self.measurement = Some(tokio::spawn(measure(Arc::clone(&self.backend), members, self.timing.stats_timeout)));
    }

    fn on_measured(&mut self, result: Result<Vec<Reading>, tokio::task::JoinError>) {
        let mut readings = match result {
            Ok(readings) => readings,
            Err(e) => {
                let reason = format!("internal task failed: {e}");
                self.members.iter().map(|m| (m.spec.id.clone(), Err(reason.clone()))).collect()
            }
        };
        let mut errors = Vec::new();
        for m in &mut self.members {
            let reading = readings.iter().position(|(id, _)| *id == m.spec.id).map(|i| readings.swap_remove(i).1);
            let sample = match reading {
                Some(Ok(sample)) => Some(sample),
                Some(Err(e)) => {
                    errors.push(format!("container `{}`: {e}", m.spec.name));
                    None
                }
                None => None,
            };
            // A failed reading also drops the baseline: an average over the gap could hide
            // current load.
            m.usage = sample.zip(m.sample).and_then(|(now, before)| now.usage_since(&before));
            m.sample = sample;
        }
        let usage = self.usage();
        self.last_usage = usage.or(self.last_usage);
        self.measured_window = usage.and(self.baseline_started_mono_ms.zip(self.measure_started_mono_ms));
        self.baseline_started_mono_ms = self.measure_started_mono_ms;
        if self.busy().is_some() {
            self.last_busy_mono_ms = Some(mono_ms());
        }
        let error = (!errors.is_empty()).then(|| errors.join("; "));
        if let Some(e) = &error {
            if self.spec.settings.busy_check && self.measure_error.is_none() {
                tracing::warn!(group = %self.spec.name, "busy check failed, group stays awake: {e}");
            } else {
                tracing::debug!(group = %self.spec.name, "measurement failed: {e}");
            }
        }
        self.measure_error = error;
    }

    /// Forget everything measured in this run of the containers, including a measurement in
    /// flight. `last_usage` stays.
    fn reset_measurement(&mut self) {
        if let Some(task) = self.measurement.take() {
            task.abort();
        }
        self.measure_started_mono_ms = None;
        self.baseline_started_mono_ms = None;
        self.measured_window = None;
        self.measure_error = None;
        for m in &mut self.members {
            m.sample = None;
            m.usage = None;
        }
    }

    /// Usage of the whole group; `None` until every container has been measured.
    fn usage(&self) -> Option<Usage> {
        self.members.iter().map(|m| m.usage).reduce(|a, b| Some(a?.plus(b?))).flatten()
    }

    /// Which container keeps the group busy, and why. Always `None` without `busy_check`.
    fn busy(&self) -> Option<String> {
        let settings = &self.spec.settings;
        if !settings.busy_check {
            return None;
        }
        self.members.iter().find_map(|m| Some(format!("{}: {}", m.spec.name, m.usage?.busy_reason(settings)?)))
    }

    // ----- observation ------------------------------------------------------------------

    fn on_container_event(&mut self, ev: ContainerEvent) {
        let Some(member) = self.members.iter_mut().find(|m| m.spec.id == ev.id) else {
            return;
        };
        match ev.action {
            EventAction::Start => member.running = true,
            EventAction::Die | EventAction::Stop => {
                member.running = false;
                member.health = HealthState::None;
            }
            EventAction::Health(h) => member.health = h,
            EventAction::Create | EventAction::Destroy | EventAction::Rename | EventAction::Other(_) => return,
        }
        member.event_at = Some(Instant::now());
        let name = member.spec.name.clone();
        if !matches!(ev.action, EventAction::Health(_)) {
            // Restarted, possibly without an observed state change: its counters start over.
            self.reset_measurement();
        }
        self.settle(&format!("container `{name}`"));
    }

    fn member_specs(&self) -> Vec<MemberSpec> {
        self.members.iter().map(|m| m.spec.clone()).collect()
    }

    /// Have the containers inspected after now; an inspection in flight may have missed what
    /// this call is about. One that a failure waits for goes on nevertheless, so that
    /// `Starting` and `Stopping` end within [`INSPECT_TIMEOUT`].
    fn request_inspection(&mut self) {
        if self.failure.is_none() {
            self.discard_inspection();
        }
        self.inspection_due = true;
    }

    /// Drop an inspection in flight and make up for it later.
    fn discard_inspection(&mut self) {
        if let Some(task) = self.inspection.take() {
            task.abort();
            self.inspection_due = true;
        }
    }

    fn begin_inspection(&mut self) {
        if !self.inspection_due || self.transition.is_some() || self.inspection.is_some() {
            return;
        }
        self.inspection_due = false;
        self.inspection = Some(tokio::spawn(inspect(Arc::clone(&self.backend), self.member_specs())));
    }

    /// Align the state with reality: missed events, restarts, containers recreated by Compose.
    /// After a failed start or stop this is also where the failure takes effect. `None` if
    /// the inspection itself failed.
    fn on_inspected(&mut self, inspection: Option<Inspection>) {
        let mut wanted = self.wanted;
        let failure = self.failure.take();
        match &failure {
            Some(Transition::StartFailed(reason)) => {
                self.last_error = Some(reason.clone());
                self.failed_at_mono_ms = Some(mono_ms());
                self.set_state(StateKind::Failed);
                self.emit(EventKind::StartFailed, format!("wake-up failed: {reason}"));
                if self.held {
                    // Put on hold while starting.
                    wanted = Some(Wanted::Asleep);
                }
            }
            Some(Transition::StopFailed(reason)) => {
                self.last_error = Some(reason.clone());
                self.set_state(StateKind::Stopped);
                self.emit(EventKind::StopFailed, format!("stop failed: {reason}"));
                // The next automatic stop waits a full idle_timeout (backoff, not a hot loop).
                let backoff = u64::try_from(self.spec.settings.idle_timeout.as_millis()).unwrap_or(u64::MAX);
                self.stop_backoff_until_mono_ms = Some(mono_ms().saturating_add(backoff));
            }
            Some(Transition::Started(_) | Transition::Stopped(_)) | None => {}
        }
        if let Some(inspection) = inspection {
            self.apply_inspection(inspection);
        }
        // Leaves `Failed` alone: "running but never became healthy" must stay Failed.
        self.settle("reconciliation");
        if failure.is_some() {
            // Members left running are stopped by the idle check later.
            self.partial_since_mono_ms = self.any_running().then(mono_ms);
        }
        if failure.is_some() && self.inspection_due {
            // Something changed during this inspection; the next one decides.
            self.wanted = wanted;
        } else {
            self.wanted = None;
            self.carry_out(wanted);
        }
    }

    /// Update the member flags only. A member without a current answer keeps its flags and is
    /// inspected again; one whose `inspect` failed keeps them until the next reconciliation.
    fn apply_inspection(&mut self, Inspection { started, seen }: Inspection) {
        for m in &mut self.members {
            let current = m.event_at.is_none_or(|at| at < started);
            match seen.iter().find(|(id, _)| current && *id == m.spec.id) {
                Some((_, Ok((running, health)))) => {
                    m.running = *running;
                    m.health = *health;
                }
                Some((_, Err(e))) => {
                    tracing::warn!(group = %self.spec.name, container = %m.spec.name, "inspect failed, keeping last known state: {e}");
                }
                None => self.inspection_due = true,
            }
        }
    }

    /// Derive the group state from what the members do, unless a transition is in flight.
    fn settle(&mut self, source: &str) {
        if self.transition.is_some() || self.failure.is_some() {
            return;
        }
        match (self.state, self.all_running()) {
            (StateKind::Running, false) => {
                self.set_state(StateKind::Stopped);
                self.emit(EventKind::External, format!("{source}: not all containers running; group is asleep"));
            }
            (StateKind::Stopped | StateKind::Starting | StateKind::Stopping, true) => {
                // `last_error` is kept: a failed stop stays visible while the group runs on.
                self.failed_at_mono_ms = None;
                self.partial_since_mono_ms = None;
                self.activity.mark();
                self.set_state(StateKind::Running);
                self.emit(EventKind::External, format!("{source}: containers are running; group is awake"));
            }
            // "Running" is not "healthy": a group whose start failed stays Failed until a new
            // start attempt has probed it, however its containers look meanwhile.
            (StateKind::Failed, true) => {}
            // A transition ended without a verdict (e.g. task failure): settle on Stopped.
            (StateKind::Starting | StateKind::Stopping, false) => self.set_state(StateKind::Stopped),
            (StateKind::Running, true) | (StateKind::Stopped | StateKind::Failed, false) => {}
        }
    }

    fn all_running(&self) -> bool {
        !self.members.is_empty() && self.members.iter().all(|m| m.running)
    }

    fn any_running(&self) -> bool {
        self.members.iter().any(|m| m.running)
    }

    fn set_state(&mut self, state: StateKind) {
        if self.state != state {
            self.reset_measurement();
            self.wanted = None;
            self.state = state;
            self.state_since_ms = epoch_ms();
            self.state_since_mono_ms = mono_ms();
        }
    }

    fn emit(&self, kind: EventKind, message: impl Into<String>) {
        self.bus.emit(SdsEvent::new(self.spec.name.clone(), kind, message));
    }

    fn snapshot(&self) -> GroupSnapshot {
        let mut warnings = self.spec.warnings.clone();
        if self.spec.settings.busy_check
            && let Some(e) = &self.measure_error
        {
            warnings.push(format!("busy check failed, group stays awake: {e}"));
        }
        GroupSnapshot {
            name: self.spec.name.clone(),
            state: self.state,
            held: self.held,
            state_since_ms: self.state_since_ms,
            state_since_mono_ms: self.state_since_mono_ms,
            failed_at_mono_ms: self.failed_at_mono_ms,
            last_activity_ms: self.activity.last_mono_ms().map(mono_to_epoch_ms),
            inflight: self.activity.inflight(),
            requests_total: self.activity.requests_total(),
            wakes_total: self.wakes,
            sleeps_total: self.sleeps,
            members: self
                .members
                .iter()
                .map(|m| MemberSnapshot {
                    name: m.spec.name.clone(),
                    id: m.spec.id.chars().take(12).collect(),
                    running: m.running,
                    health: m.health,
                    usage: m.usage,
                })
                .collect(),
            usage: self.usage(),
            last_usage: self.last_usage,
            busy: self.busy(),
            last_busy_ms: self.last_busy_mono_ms.map(mono_to_epoch_ms),
            last_error: self.last_error.clone(),
            warnings,
            source: self.spec.source,
            settings: self.spec.settings.clone(),
        }
    }

    fn publish(&self) {
        let snapshot = self.snapshot();
        self.state_tx.send_if_modified(|current| {
            if *current == snapshot {
                false
            } else {
                *current = snapshot;
                true
            }
        });
    }
}

/// Resolve a running task, or pend forever when there is none (the `select!` arm is
/// disabled in that case anyway).
async fn join_task<T>(task: &mut Option<JoinHandle<T>>) -> Result<T, tokio::task::JoinError> {
    match task.as_mut() {
        Some(t) => t.await,
        None => std::future::pending().await,
    }
}

/// Inspect every member, in parallel and each bounded by [`INSPECT_TIMEOUT`].
///
/// Only `NotFound` means "not running". Any other error (daemon unreachable, timeout) keeps
/// the previous knowledge; a Docker API blip must not put a busy group to sleep.
async fn inspect(backend: Arc<dyn Backend>, members: Vec<MemberSpec>) -> Inspection {
    let started = Instant::now();
    let lookups = members.into_iter().map(|m| {
        let backend = Arc::clone(&backend);
        async move {
            let seen = match tokio::time::timeout(INSPECT_TIMEOUT, backend.inspect(&m.id)).await {
                Ok(Ok(info)) => Ok((info.running, info.health)),
                Ok(Err(BackendError::NotFound(_))) => Ok((false, HealthState::None)),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("timed out".to_owned()),
            };
            (m.id, seen)
        }
    });
    Inspection { started, seen: futures_util::future::join_all(lookups).await }
}

async fn start_group(
    backend: Arc<dyn Backend>,
    members: Vec<MemberSpec>,
    settings: GroupSettings,
    http: reqwest::Client,
) -> Transition {
    let timeout = settings.start_timeout;
    match tokio::time::timeout(timeout, start_group_inner(backend, members, settings, http)).await {
        Ok(transition) => transition,
        Err(_) => Transition::StartFailed(format!(
            "not ready after {}: Docker operation or health check exceeded the deadline",
            humantime::format_duration(timeout)
        )),
    }
}

async fn start_group_inner(
    backend: Arc<dyn Backend>,
    members: Vec<MemberSpec>,
    settings: GroupSettings,
    http: reqwest::Client,
) -> Transition {
    for m in &members {
        if let Err(e) = backend.start(&m.id).await {
            return Transition::StartFailed(format!("docker start `{}`: {e}", m.name));
        }
    }
    let started = Instant::now();
    let mut last_reason;
    loop {
        match probe(&backend, &members, &settings, started, &http).await {
            Ok((Probe::Ready, _)) => return Transition::Started(members.into_iter().map(|m| m.id).collect()),
            Ok((Probe::Crashed(reason), _)) => return Transition::StartFailed(reason),
            Ok((Probe::NotYet(reason), _)) => last_reason = reason,
            Err(e) => last_reason = e,
        }
        if started.elapsed() >= settings.start_timeout {
            return Transition::StartFailed(format!(
                "not ready after {}: {last_reason}",
                humantime::format_duration(settings.start_timeout)
            ));
        }
        tokio::time::sleep(PROBE_INTERVAL).await;
    }
}

async fn stop_group(backend: Arc<dyn Backend>, members: Vec<MemberSpec>, timeout: Duration) -> Transition {
    let request_timeout = timeout.saturating_add(DOCKER_NETWORK_GRACE);
    let results = futures_util::future::join_all(members.iter().map(|m| {
        let backend = Arc::clone(&backend);
        async move {
            match tokio::time::timeout(request_timeout, backend.stop(&m.id, timeout)).await {
                Ok(result) => result.map_err(|e| format!("docker stop `{}`: {e}", m.name)),
                Err(_) => Err(format!("docker stop `{}`: timed out after {:?}", m.name, request_timeout)),
            }
        }
    }))
    .await;
    let errors: Vec<String> = results.into_iter().filter_map(Result::err).collect();
    if errors.is_empty() {
        Transition::Stopped(members.into_iter().map(|m| m.id).collect())
    } else {
        Transition::StopFailed(errors.join("; "))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures_util::StreamExt;
    use tokio::sync::Semaphore;

    use super::*;
    use crate::controller::WakeOutcome;
    use crate::docker::{ContainerInfo, ContainerStats, GroupSource};

    /// In-memory backend: containers flip state on start/stop; optional failure injection.
    #[derive(Default)]
    pub struct MockBackend {
        pub containers: Mutex<HashMap<String, ContainerInfo>>,
        pub fail_start: Mutex<Option<String>>,
        /// When set, `inspect` fails with `Unreachable` (simulates a daemon hiccup).
        pub fail_inspect: Mutex<Option<String>>,
        pub fail_stop: Mutex<Option<String>>,
        pub hang_start: bool,
        pub hang_stop: bool,
        pub hang_inspect: bool,
        /// While set, `inspect` reads the container but answers only with a permit.
        inspect_gate: Gate,
        inspect_calls: AtomicUsize,
        /// While set, `stop` waits for a permit.
        stop_gate: Gate,
        pub start_calls: Mutex<Vec<String>>,
        pub stop_calls: Mutex<Vec<String>>,
        pub events: Mutex<Option<broadcast::Sender<ContainerEvent>>>,
        /// Load of every container, as counters that grow with time.
        load: Mutex<Load>,
        pub fail_stats: Mutex<Option<String>>,
        pub hang_stats: bool,
        pub stats_calls: Mutex<Vec<String>>,
    }

    type Gate = Mutex<Option<Arc<Semaphore>>>;

    /// Close `gate` for the calls from now on; the returned semaphore lets them pass.
    fn close(gate: &Gate) -> Arc<Semaphore> {
        let semaphore = Arc::new(Semaphore::new(0));
        *gate.lock().unwrap() = Some(Arc::clone(&semaphore));
        semaphore
    }

    async fn pass(gate: &Gate) {
        let semaphore = gate.lock().unwrap().clone();
        if let Some(semaphore) = semaphore {
            semaphore.acquire().await.unwrap().forget();
        }
    }

    #[derive(Default)]
    struct Load {
        millicores: u64,
        since_ms: u64,
        cpu_ns: u64,
    }

    impl MockBackend {
        pub fn with(names: &[&str], running: bool) -> Arc<Self> {
            let backend = Self::default();
            for n in names {
                backend.add(n, running);
            }
            Arc::new(backend)
        }

        pub fn add(&self, name: &str, running: bool) {
            self.containers.lock().unwrap().insert(
                format!("id-{name}"),
                ContainerInfo {
                    id: format!("id-{name}"),
                    name: name.to_owned(),
                    labels: HashMap::new(),
                    running,
                    status: if running { "running".into() } else { "exited".into() },
                    health: HealthState::None,
                    has_healthcheck: false,
                },
            );
        }

        pub fn set_load(&self, millicores: u64) {
            self.advance_load();
            self.load.lock().unwrap().millicores = millicores;
        }

        pub fn set_cpu_counter(&self, cpu_ns: u64) {
            self.advance_load();
            self.load.lock().unwrap().cpu_ns = cpu_ns;
        }

        fn advance_load(&self) -> u64 {
            let mut load = self.load.lock().unwrap();
            let now = mono_ms();
            load.cpu_ns += (now - load.since_ms) * 1_000 * load.millicores;
            load.since_ms = now;
            load.cpu_ns
        }

        pub fn set_running(&self, name: &str, running: bool) {
            let mut c = self.containers.lock().unwrap();
            if let Some(info) = c.get_mut(&format!("id-{name}")) {
                info.running = running;
                info.status = if running { "running".into() } else { "exited".into() };
            }
        }
    }

    #[async_trait]
    impl Backend for MockBackend {
        fn describe(&self) -> String {
            "mock".into()
        }
        async fn ping(&self) -> Result<String, BackendError> {
            Ok("mock".into())
        }
        async fn list(&self) -> Result<Vec<ContainerInfo>, BackendError> {
            Ok(self.containers.lock().unwrap().values().cloned().collect())
        }
        async fn inspect(&self, id: &str) -> Result<ContainerInfo, BackendError> {
            if self.hang_inspect {
                std::future::pending().await
            }
            if let Some(msg) = self.fail_inspect.lock().unwrap().clone() {
                return Err(BackendError::Unreachable(msg));
            }
            let info = self.containers.lock().unwrap().get(id).cloned();
            self.inspect_calls.fetch_add(1, Ordering::SeqCst);
            pass(&self.inspect_gate).await;
            info.ok_or_else(|| BackendError::NotFound(id.into()))
        }
        async fn stats(&self, id: &str) -> Result<ContainerStats, BackendError> {
            self.stats_calls.lock().unwrap().push(id.to_owned());
            if self.hang_stats {
                std::future::pending().await
            }
            if let Some(msg) = self.fail_stats.lock().unwrap().clone() {
                return Err(BackendError::Unreachable(msg));
            }
            Ok(ContainerStats { cpu_ns: self.advance_load(), memory_bytes: 1024, net_bytes: Some(0) })
        }
        async fn start(&self, id: &str) -> Result<(), BackendError> {
            self.start_calls.lock().unwrap().push(id.to_owned());
            if self.hang_start {
                std::future::pending().await
            }
            if let Some(msg) = self.fail_start.lock().unwrap().clone() {
                return Err(BackendError::Other(msg));
            }
            let mut c = self.containers.lock().unwrap();
            let info = c.get_mut(id).ok_or_else(|| BackendError::NotFound(id.into()))?;
            info.running = true;
            info.status = "running".into();
            Ok(())
        }
        async fn stop(&self, id: &str, _timeout: Duration) -> Result<(), BackendError> {
            self.stop_calls.lock().unwrap().push(id.to_owned());
            if self.hang_stop {
                std::future::pending().await
            }
            pass(&self.stop_gate).await;
            if let Some(msg) = self.fail_stop.lock().unwrap().clone() {
                return Err(BackendError::Other(msg));
            }
            let mut c = self.containers.lock().unwrap();
            let info = c.get_mut(id).ok_or_else(|| BackendError::NotFound(id.into()))?;
            info.running = false;
            info.status = "exited".into();
            Ok(())
        }
        fn events(&self) -> futures_util::stream::BoxStream<'static, Result<ContainerEvent, BackendError>> {
            let (tx, rx) = broadcast::channel(16);
            *self.events.lock().unwrap() = Some(tx);
            tokio_stream_from(rx).boxed()
        }
    }

    fn tokio_stream_from(
        rx: broadcast::Receiver<ContainerEvent>,
    ) -> impl futures_util::Stream<Item = Result<ContainerEvent, BackendError>> + Send {
        futures_util::stream::unfold(rx, |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => return Some((Ok(ev), rx)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
    }

    pub fn spec(names: &[&str], settings: GroupSettings) -> GroupSpec {
        GroupSpec {
            name: "g".into(),
            members: names
                .iter()
                .map(|n| MemberSpec { id: format!("id-{n}"), name: (*n).to_owned(), compose_service: None })
                .collect(),
            settings,
            source: GroupSource::Labels,
            warnings: Vec::new(),
        }
    }

    pub fn fast_settings() -> GroupSettings {
        GroupSettings {
            idle_timeout: Duration::from_millis(1500),
            start_timeout: Duration::from_secs(5),
            stop_timeout: Duration::from_secs(1),
            start_grace: Duration::from_millis(50),
            hold_timeout: Duration::from_secs(5),
            ..GroupSettings::default()
        }
    }

    const FAST_TIMING: Timing = Timing {
        tick: Duration::from_millis(100),
        reconcile_every_ticks: 3,
        measure_interval: Duration::from_millis(400),
        stats_timeout: Duration::from_secs(30),
    };

    async fn wait_state(handle: &GroupHandle, state: StateKind) -> GroupSnapshot {
        let mut rx = handle.subscribe();
        tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|s| s.state == state))
            .await
            .expect("timed out waiting for state")
            .expect("actor gone")
            .clone()
    }

    type TestActor = (ActorLink, Arc<EventBus>, broadcast::Sender<ContainerEvent>);

    fn setup(backend: Arc<MockBackend>, spec: GroupSpec) -> TestActor {
        setup_with(backend, spec, FAST_TIMING)
    }

    fn setup_with(backend: Arc<MockBackend>, spec: GroupSpec, timing: Timing) -> TestActor {
        let bus = Arc::new(EventBus::new(50));
        let (ev_tx, ev_rx) = broadcast::channel(16);
        let backend: Arc<dyn Backend> = backend;
        let link = spawn(spec, backend, Arc::clone(&bus), ev_rx, reqwest::Client::new(), timing, false);
        (link, bus, ev_tx)
    }

    #[tokio::test]
    async fn start_timeout_bounds_a_hanging_docker_start() {
        let mut backend = MockBackend::default();
        backend.add("app", false);
        backend.hang_start = true;
        let backend: Arc<dyn Backend> = Arc::new(backend);
        let settings = GroupSettings { start_timeout: Duration::from_millis(50), ..fast_settings() };
        let members = spec(&["app"], settings.clone()).members;
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            start_group(backend, members, settings, reqwest::Client::new()),
        )
        .await
        .expect("docker start escaped start_timeout");
        assert!(matches!(result, Transition::StartFailed(reason) if reason.contains("not ready after")));
    }

    #[tokio::test]
    async fn start_timeout_bounds_a_hanging_health_inspect() {
        let mut backend = MockBackend::default();
        backend.add("app", false);
        backend.hang_inspect = true;
        let backend: Arc<dyn Backend> = Arc::new(backend);
        let settings = GroupSettings { start_timeout: Duration::from_millis(50), ..fast_settings() };
        let members = spec(&["app"], settings.clone()).members;
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            start_group(backend, members, settings, reqwest::Client::new()),
        )
        .await
        .expect("health inspect escaped start_timeout");
        assert!(matches!(result, Transition::StartFailed(_)));
    }

    #[tokio::test]
    async fn stop_has_a_network_deadline_beyond_the_container_grace_period() {
        let mut backend = MockBackend::default();
        backend.add("app", true);
        backend.hang_stop = true;
        let backend: Arc<dyn Backend> = Arc::new(backend);
        let members = spec(&["app"], fast_settings()).members;
        let result = tokio::time::timeout(Duration::from_secs(1), stop_group(backend, members, Duration::ZERO))
            .await
            .expect("docker stop escaped its network deadline");
        assert!(matches!(result, Transition::StopFailed(reason) if reason.contains("timed out")));
    }

    #[tokio::test]
    async fn wake_starts_all_members_and_becomes_running() {
        let backend = MockBackend::with(&["app", "db"], false);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app", "db"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        assert_eq!(handle.ensure_ready().await, WakeOutcome::Ready);
        let snap = handle.snapshot();
        assert_eq!(snap.state, StateKind::Running);
        assert_eq!(snap.wakes_total, 1);
        assert_eq!(backend.start_calls.lock().unwrap().len(), 2);
        assert!(snap.members.iter().all(|m| m.running));
    }

    #[tokio::test]
    async fn idle_group_is_stopped_and_can_wake_again() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        let snap = wait_state(handle, StateKind::Stopped).await;
        assert_eq!(snap.sleeps_total, 1);
        assert_eq!(backend.stop_calls.lock().unwrap().as_slice(), ["id-app"]);
        assert_eq!(handle.ensure_ready().await, WakeOutcome::Ready);
    }

    #[tokio::test]
    async fn open_connections_keep_the_group_awake() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        let guard = handle.begin_inflight();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(handle.snapshot().state, StateKind::Running);
        drop(guard);
        wait_state(handle, StateKind::Stopped).await;
    }

    #[tokio::test]
    async fn start_failure_is_reported_and_rate_limited_in_the_actor() {
        let backend = MockBackend::with(&["app"], false);
        *backend.fail_start.lock().unwrap() = Some("boom".into());
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        match handle.ensure_ready().await {
            WakeOutcome::Failed(reason) => assert!(reason.contains("boom"), "{reason}"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(handle.snapshot().state, StateKind::Failed);
        let calls = backend.start_calls.lock().unwrap().len();
        // Traffic from any path (handle fast path or a raw wake) does not hit Docker again…
        assert!(matches!(handle.ensure_ready().await, WakeOutcome::Failed(_)));
        handle.request_wake();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(backend.start_calls.lock().unwrap().len(), calls);
        // …but an operator wake does.
        *backend.fail_start.lock().unwrap() = None;
        assert_eq!(handle.wake_and_wait().await, WakeOutcome::Ready);
        assert_eq!(backend.start_calls.lock().unwrap().len(), calls + 1);
    }

    #[tokio::test]
    async fn external_stop_and_start_are_tracked_via_events() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        backend.set_running("app", false);
        ev.send(ContainerEvent { id: "id-app".into(), name: Some("app".into()), action: EventAction::Die }).unwrap();
        wait_state(handle, StateKind::Stopped).await;
        backend.set_running("app", true);
        ev.send(ContainerEvent { id: "id-app".into(), name: Some("app".into()), action: EventAction::Start }).unwrap();
        wait_state(handle, StateKind::Running).await;
    }

    #[tokio::test]
    async fn wake_during_stop_restarts_afterwards() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        handle.request_sleep();
        // Stopping is near-instant with the mock, so send the wake right behind the sleep.
        handle.request_wake();
        let mut rx = handle.subscribe();
        let snap = tokio::time::timeout(
            Duration::from_secs(10),
            rx.wait_for(|s| s.state == StateKind::Running && s.sleeps_total == 1),
        )
        .await
        .expect("timed out")
        .expect("actor gone")
        .clone();
        assert_eq!(snap.wakes_total, 1);
        assert_eq!(backend.stop_calls.lock().unwrap().len(), 1);
        assert_eq!(backend.start_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn hold_stops_the_group_and_blocks_every_wake_until_released() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        handle.hold();
        let snap = wait_state(handle, StateKind::Stopped).await;
        assert!(snap.held);
        assert_eq!(backend.stop_calls.lock().unwrap().len(), 1);
        // Neither traffic nor an operator wake starts a held group.
        assert_eq!(handle.ensure_ready().await, WakeOutcome::Held);
        assert_eq!(handle.wake_and_wait().await, WakeOutcome::Held);
        handle.request_wake();
        handle.force_wake();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(backend.start_calls.lock().unwrap().is_empty());
        // Release does not start anything by itself; the next request does.
        handle.release();
        let mut rx = handle.subscribe();
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| !s.held)).await.unwrap().unwrap();
        assert_eq!(handle.snapshot().state, StateKind::Stopped);
        assert_eq!(handle.ensure_ready().await, WakeOutcome::Ready);
    }

    #[tokio::test]
    async fn hold_during_start_stops_once_the_start_has_finished() {
        let backend = MockBackend::with(&["app"], false);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        handle.force_wake();
        wait_state(handle, StateKind::Starting).await;
        handle.hold();
        let mut rx = handle.subscribe();
        let snap = tokio::time::timeout(
            Duration::from_secs(10),
            rx.wait_for(|s| s.state == StateKind::Stopped && s.sleeps_total == 1),
        )
        .await
        .expect("timed out")
        .expect("actor gone")
        .clone();
        assert!(snap.held);
        assert_eq!(backend.stop_calls.lock().unwrap().as_slice(), ["id-app"]);
    }

    #[tokio::test]
    async fn page_mode_returns_immediately() {
        let backend = MockBackend::with(&["app"], false);
        let settings = GroupSettings { wake: crate::config::WakeMode::Page, ..fast_settings() };
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        assert_eq!(handle.ensure_ready().await, WakeOutcome::Starting);
        wait_state(handle, StateKind::Running).await;
    }

    #[tokio::test]
    async fn spec_update_replaces_members_and_is_never_lost() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        // Flood the actor with wakes, then send the update: nothing may be dropped.
        for _ in 0..1000 {
            handle.request_wake();
        }
        link.spec_tx.send_replace(spec(&["app-v2"], fast_settings()));
        let mut rx = handle.subscribe();
        let snap = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| s.members[0].name == "app-v2"))
            .await
            .expect("update not applied")
            .unwrap()
            .clone();
        assert_eq!(snap.state, StateKind::Running);
        assert!(snap.members[0].running);
    }

    #[tokio::test]
    async fn inspect_errors_keep_the_last_known_state() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        *backend.fail_inspect.lock().unwrap() = Some("daemon hiccup".into());
        let _keep_awake = handle.begin_inflight();
        // Several reconcile rounds with a failing daemon.
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(handle.snapshot().state, StateKind::Running);
        assert!(handle.snapshot().members[0].running);
    }

    #[tokio::test]
    async fn half_running_group_is_put_to_sleep_after_idle_timeout() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("db", false);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app", "db"], fast_settings()));
        let handle = &link.handle;
        let mut rx = handle.subscribe();
        // First reconcile: half running, group reported asleep.
        let snap = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| s.members.iter().any(|m| m.running)))
            .await
            .expect("reconcile did not see the running member")
            .unwrap()
            .clone();
        assert_eq!(snap.state, StateKind::Stopped);
        tokio::time::timeout(
            Duration::from_secs(5),
            rx.wait_for(|s| {
                s.sleeps_total == 1 && s.state == StateKind::Stopped && s.members.iter().all(|m| !m.running)
            }),
        )
        .await
        .expect("partial group was not cleaned up")
        .unwrap();
        assert!(backend.stop_calls.lock().unwrap().contains(&"id-app".to_string()));
        assert!(!backend.containers.lock().unwrap()["id-app"].running);
    }

    #[tokio::test]
    async fn unhealthy_start_stays_failed_although_containers_run() {
        // `docker start` works but the health check never passes: the containers run, the
        // group must still be Failed and the waiter must get Failed, not Ready.
        let backend = MockBackend::with(&["app"], false);
        let settings = GroupSettings {
            health: crate::config::HealthSpec::Tcp("127.0.0.1:1".into()),
            start_timeout: Duration::from_millis(600),
            ..fast_settings()
        };
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        assert!(matches!(handle.ensure_ready().await, WakeOutcome::Failed(_)));
        let snap = handle.snapshot();
        assert_eq!(snap.state, StateKind::Failed);
        assert!(snap.members[0].running, "member flags are refreshed");
        assert!(snap.last_error.is_some());
        // Stays Failed across reconcile rounds and traffic wakes…
        handle.request_wake();
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(handle.snapshot().state, StateKind::Failed);
        assert_eq!(backend.start_calls.lock().unwrap().len(), 1);
        // …and the running-but-unhealthy member is cleaned up after idle_timeout.
        let mut rx = handle.subscribe();
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| s.sleeps_total == 1 && !s.members[0].running))
            .await
            .expect("unhealthy member was not stopped")
            .unwrap();
    }

    #[tokio::test]
    async fn failed_stop_is_retried_with_backoff_not_every_tick() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        *backend.fail_stop.lock().unwrap() = Some("busy".into());
        let mut rx = handle.subscribe();
        // First attempt after idle fails; the group is honestly reported running again.
        let snap = tokio::time::timeout(
            Duration::from_secs(5),
            rx.wait_for(|s| s.sleeps_total == 1 && s.last_error.is_some() && s.state == StateKind::Running),
        )
        .await
        .expect("no failed stop attempt reported")
        .unwrap()
        .clone();
        assert!(snap.last_error.as_deref().is_some_and(|e| e.contains("busy")), "{:?}", snap.last_error);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(backend.stop_calls.lock().unwrap().len(), 1, "no hot loop");
        assert_eq!(handle.snapshot().state, StateKind::Running);
        *backend.fail_stop.lock().unwrap() = None;
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| s.sleeps_total == 2 && !s.members[0].running))
            .await
            .expect("second attempt did not happen")
            .unwrap();
    }

    #[tokio::test]
    async fn waiter_joining_a_running_start_sees_its_failure() {
        let backend = MockBackend::with(&["app"], false);
        let settings = GroupSettings {
            health: crate::config::HealthSpec::Tcp("127.0.0.1:1".into()),
            start_timeout: Duration::from_millis(800),
            ..fast_settings()
        };
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        handle.request_wake();
        wait_state(handle, StateKind::Starting).await;
        // Joins the attempt in progress: must get Failed when it fails, not Timeout (5 s).
        let started = Instant::now();
        assert!(matches!(handle.ensure_ready().await, WakeOutcome::Failed(_)));
        assert!(started.elapsed() < Duration::from_secs(3), "waiter was held until hold_timeout");
    }

    #[tokio::test]
    async fn empty_group_resolves_waiters_immediately() {
        let backend = MockBackend::with(&[], false);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&[], fast_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Stopped).await;
        let started = Instant::now();
        assert!(matches!(handle.ensure_ready().await, WakeOutcome::Failed(_)));
        assert!(started.elapsed() < Duration::from_secs(2), "waiter was held until hold_timeout");
    }

    #[tokio::test]
    async fn cancel_stops_the_actor() {
        let backend = MockBackend::with(&["app"], false);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        wait_state(&link.handle, StateKind::Stopped).await;
        link.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), link.task).await.expect("actor did not exit").unwrap();
    }

    fn busy_settings() -> GroupSettings {
        GroupSettings { busy_check: true, ..fast_settings() }
    }

    async fn wait_snapshot(
        handle: &GroupHandle,
        what: &str,
        want: impl FnMut(&GroupSnapshot) -> bool,
    ) -> GroupSnapshot {
        let mut rx = handle.subscribe();
        tokio::time::timeout(Duration::from_secs(10), rx.wait_for(want)).await.expect(what).expect("actor gone").clone()
    }

    #[tokio::test]
    async fn busy_group_stays_awake_and_sleeps_a_full_timeout_after_the_load() {
        let backend = MockBackend::with(&["app"], true);
        backend.set_load(300);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], busy_settings()));
        let handle = &link.handle;
        let snap = wait_snapshot(handle, "never busy", |s| s.busy.is_some()).await;
        assert!(
            snap.busy.as_deref().is_some_and(|b| b.starts_with("app: ") && b.ends_with("% CPU")),
            "{:?}",
            snap.busy
        );
        assert!(snap.last_busy_ms.is_some());
        assert_eq!(snap.usage, snap.members[0].usage);
        let requests_until = snap.last_activity_ms.unwrap();
        // Well past idle_timeout (1.5 s) without a request.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let snap = handle.snapshot();
        assert_eq!(snap.state, StateKind::Running);
        // Load is not a request.
        assert_eq!(snap.requests_total, 0);
        assert!(snap.last_activity_ms.unwrap().abs_diff(requests_until) < 100);
        assert_eq!(snap.sleeps_in_ms(epoch_ms()), None);

        backend.set_load(0);
        let snap = wait_snapshot(handle, "still busy", |s| s.busy.is_none()).await;
        assert_eq!(snap.state, StateKind::Running);
        assert!(snap.sleeps_in_ms(epoch_ms()).unwrap() > 0, "countdown starts after the load");
        let snap = wait_state(handle, StateKind::Stopped).await;
        let quiet_ms = epoch_ms() - snap.last_busy_ms.unwrap();
        assert!(quiet_ms >= 1450, "slept {quiet_ms} ms after the last load");
        assert_eq!(snap.busy, None);
    }

    #[tokio::test]
    async fn load_does_not_matter_without_busy_check() {
        let backend = MockBackend::with(&["app"], true);
        backend.set_load(900);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        let snap = wait_snapshot(&link.handle, "not measured", |s| s.usage.is_some()).await;
        assert_eq!((snap.busy, snap.last_busy_ms), (None, None));
        wait_state(&link.handle, StateKind::Stopped).await;
    }

    #[tokio::test]
    async fn failed_measurement_without_busy_check_is_silent() {
        let backend = MockBackend::with(&["app"], true);
        *backend.fail_stats.lock().unwrap() = Some("no stats".into());
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], fast_settings()));
        wait_state(&link.handle, StateKind::Running).await;
        let snap = wait_state(&link.handle, StateKind::Stopped).await;
        assert_eq!(snap.sleeps_total, 1);
        assert!(!backend.stats_calls.lock().unwrap().is_empty());
        assert!(snap.warnings.is_empty());
        assert_eq!(snap.last_usage, None);
    }

    #[tokio::test]
    async fn failed_measurement_keeps_the_group_awake_with_a_warning() {
        let backend = MockBackend::with(&["app"], true);
        *backend.fail_stats.lock().unwrap() = Some("no stats".into());
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], busy_settings()));
        let handle = &link.handle;
        let snap = wait_snapshot(handle, "no warning", |s| !s.warnings.is_empty()).await;
        assert!(snap.warnings[0].contains("`app`") && snap.warnings[0].contains("no stats"), "{:?}", snap.warnings);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(handle.snapshot().state, StateKind::Running);
        *backend.fail_stats.lock().unwrap() = None;
        let snap = wait_snapshot(handle, "warning stays", |s| s.warnings.is_empty()).await;
        assert_eq!(snap.state, StateKind::Running, "one reading is not a measurement yet");
        wait_state(handle, StateKind::Stopped).await;
    }

    #[tokio::test]
    async fn hanging_measurement_blocks_neither_sleep_nor_wake_nor_hold() {
        let mut backend = MockBackend::default();
        backend.add("app", true);
        backend.hang_stats = true;
        let backend = Arc::new(backend);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], busy_settings()));
        let handle = &link.handle;
        let measuring = async |n: usize| {
            wait_state(handle, StateKind::Running).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while backend.stats_calls.lock().unwrap().len() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("no measurement started");
        };
        measuring(1).await;
        // Several intervals later the first one still hangs and no second one was started;
        // idle_timeout has passed, but nothing was measured.
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert_eq!(backend.stats_calls.lock().unwrap().len(), 1);
        assert_eq!(handle.snapshot().state, StateKind::Running);

        let started = Instant::now();
        handle.request_sleep();
        wait_state(handle, StateKind::Stopped).await;
        assert_eq!(handle.ensure_ready().await, WakeOutcome::Ready);
        measuring(2).await;
        handle.hold();
        assert!(wait_state(handle, StateKind::Stopped).await.held);
        // Far below `stats_timeout` (30 s).
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn counter_reset_is_not_reported_as_usage() {
        let backend = MockBackend::with(&["app"], true);
        backend.set_load(300);
        // Hours of CPU time, so the counter cannot catch up right after the reset.
        backend.set_cpu_counter(10_000_000_000_000);
        let settings = GroupSettings { idle_timeout: Duration::from_secs(60), ..busy_settings() };
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        let handle = &link.handle;
        wait_snapshot(handle, "not measured", |s| s.usage.is_some()).await;
        // Restarted unnoticed: the next round has no rate, the one after is right again.
        backend.set_cpu_counter(0);
        let snap = wait_snapshot(handle, "reset not noticed", |s| s.usage.is_none()).await;
        assert_eq!((snap.state, snap.busy), (StateKind::Running, None));
        assert!(snap.last_usage.is_some() && snap.warnings.is_empty());
        let usage = wait_snapshot(handle, "no usage after reset", |s| s.usage.is_some()).await.usage.unwrap();
        assert!((200..=400).contains(&usage.cpu_millicores), "{usage:?}");
    }

    #[tokio::test]
    async fn restart_event_drops_the_measurement() {
        let backend = MockBackend::with(&["app"], true);
        let settings = GroupSettings { idle_timeout: Duration::from_secs(60), ..busy_settings() };
        let (link, _bus, ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        wait_snapshot(&link.handle, "not measured", |s| s.usage.is_some()).await;
        // The `die` before it was missed.
        ev.send(ContainerEvent { id: "id-app".into(), name: None, action: EventAction::Start }).unwrap();
        let snap = wait_snapshot(&link.handle, "old usage kept", |s| s.usage.is_none()).await;
        assert_eq!(snap.state, StateKind::Running);
    }

    #[tokio::test]
    async fn idle_timeout_below_the_interval_waits_for_a_measurement() {
        let backend = MockBackend::with(&["app"], true);
        backend.set_load(300);
        let settings = GroupSettings { idle_timeout: Duration::from_millis(100), ..busy_settings() };
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        let handle = &link.handle;
        wait_snapshot(handle, "slept before the load was measured", |s| s.busy.is_some()).await;
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(handle.snapshot().sleeps_total, 0, "still busy in every measurement");
        backend.set_load(0);
        wait_state(handle, StateKind::Stopped).await;
    }

    #[tokio::test]
    async fn load_started_by_the_last_request_is_not_averaged_away() {
        let backend = MockBackend::with(&["app"], true);
        let settings = GroupSettings { idle_timeout: Duration::from_millis(100), ..busy_settings() };
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        // Requests keep the group awake until right before the third measurement.
        let mut second = None;
        while second.is_none_or(|at: Instant| at.elapsed() < Duration::from_millis(370)) {
            handle.touch();
            if second.is_none() && backend.stats_calls.lock().unwrap().len() >= 2 {
                second = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The last one starts a job at twice the threshold. The third measurement sees it for
        // a few ms of its 400 ms only.
        handle.touch();
        backend.set_load(100);
        let snap = wait_snapshot(handle, "neither busy nor stopped", |s| s.busy.is_some() || s.sleeps_total > 0).await;
        assert_eq!((snap.state, snap.sleeps_total), (StateKind::Running, 0));
    }

    #[tokio::test]
    async fn lost_events_drop_the_measurement() {
        let backend = MockBackend::with(&["app"], true);
        let settings = GroupSettings { idle_timeout: Duration::from_secs(60), ..busy_settings() };
        let (link, _bus, ev) = setup(Arc::clone(&backend), spec(&["app"], settings));
        wait_snapshot(&link.handle, "not measured", |s| s.usage.is_some()).await;
        // More than the channel holds, without letting the actor read in between.
        for _ in 0..40 {
            ev.send(ContainerEvent { id: "id-other".into(), name: None, action: EventAction::Start }).unwrap();
        }
        let snap = wait_snapshot(&link.handle, "old usage kept", |s| s.usage.is_none()).await;
        assert_eq!(snap.state, StateKind::Running);
    }

    #[tokio::test]
    async fn last_usage_survives_sleep() {
        let backend = MockBackend::with(&["app", "db"], true);
        backend.set_load(100);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app", "db"], fast_settings()));
        let handle = &link.handle;
        let snap = wait_snapshot(handle, "not measured", |s| s.usage.is_some()).await;
        assert_eq!(snap.usage.unwrap().memory_bytes, 2048);
        assert_eq!(snap.usage, snap.last_usage);
        handle.request_sleep();
        let snap = wait_state(handle, StateKind::Stopped).await;
        assert_eq!(snap.usage, None);
        assert!(snap.members.iter().all(|m| m.usage.is_none()));
        assert_eq!(snap.last_usage.unwrap().memory_bytes, 2048);
    }

    #[tokio::test]
    async fn switching_busy_check_off_drops_its_values() {
        let backend = MockBackend::with(&["app"], true);
        backend.set_load(300);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], busy_settings()));
        wait_snapshot(&link.handle, "never busy", |s| s.busy.is_some()).await;
        link.spec_tx.send_replace(spec(&["app"], fast_settings()));
        let snap = wait_snapshot(&link.handle, "still busy", |s| s.busy.is_none()).await;
        assert_eq!(snap.last_busy_ms, None);
        wait_state(&link.handle, StateKind::Stopped).await;
    }

    #[tokio::test]
    async fn measuring_is_bounded_by_its_timeout() {
        let backend = MockBackend { hang_stats: true, ..MockBackend::default() };
        let members = spec(&["app", "db"], fast_settings()).members;
        let started = Instant::now();
        let readings = measure(Arc::new(backend), members, Duration::from_millis(50)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(readings.len(), 2);
        assert!(readings.iter().all(|(_, r)| r.as_ref().is_err_and(|e| e.contains("timed out"))));
    }

    /// Inspections only when something asks for one, never periodically.
    const NO_PERIODIC: Timing = Timing { reconcile_every_ticks: u32::MAX, ..FAST_TIMING };

    fn awake_settings() -> GroupSettings {
        GroupSettings { idle_timeout: Duration::from_secs(60), ..fast_settings() }
    }

    async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect(what);
    }

    /// Let the next inspection hang and wait until it has begun; later ones answer again.
    async fn hang_one_inspection(backend: &MockBackend) -> Arc<Semaphore> {
        let gate = close(&backend.inspect_gate);
        let before = backend.inspect_calls.load(Ordering::SeqCst);
        eventually("no inspection", || backend.inspect_calls.load(Ordering::SeqCst) > before).await;
        *backend.inspect_gate.lock().unwrap() = None;
        gate
    }

    /// Lose events, which makes the actor inspect.
    fn lose_events(ev: &broadcast::Sender<ContainerEvent>) {
        for _ in 0..40 {
            ev.send(ContainerEvent { id: "id-other".into(), name: None, action: EventAction::Start }).unwrap();
        }
    }

    #[tokio::test]
    async fn hanging_inspection_blocks_neither_sleep_nor_wake_nor_hold_nor_shutdown() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, _ev) = setup(Arc::clone(&backend), spec(&["app"], awake_settings()));
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        // Well below INSPECT_TIMEOUT, above start_grace plus one PROBE_INTERVAL.
        let soon = Duration::from_secs(2);

        let _gate = hang_one_inspection(&backend).await;
        handle.request_sleep();
        tokio::time::timeout(soon, wait_state(handle, StateKind::Stopped)).await.expect("sleep was blocked");

        let _gate = hang_one_inspection(&backend).await;
        let woken = tokio::time::timeout(soon, handle.ensure_ready()).await.expect("wake was blocked");
        assert_eq!(woken, WakeOutcome::Ready);

        let _gate = hang_one_inspection(&backend).await;
        handle.hold();
        let snap = tokio::time::timeout(soon, wait_state(handle, StateKind::Stopped)).await.expect("hold was blocked");
        assert!(snap.held);

        // Several periods later there is still only the one that hangs.
        let gate = close(&backend.inspect_gate);
        let before = backend.inspect_calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(backend.inspect_calls.load(Ordering::SeqCst), before + 1);
        *backend.inspect_gate.lock().unwrap() = None;
        link.cancel.cancel();
        tokio::time::timeout(soon, link.task).await.expect("shutdown was blocked").unwrap();
        eventually("inspection outlived the actor", || Arc::strong_count(&gate) == 1).await;
    }

    #[tokio::test]
    async fn inspection_older_than_an_event_is_dropped_and_repeated() {
        let backend = MockBackend::with(&["app"], true);
        let (link, bus, ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        lose_events(&ev);
        // It has read "running" but not answered yet when the container dies.
        let gate = hang_one_inspection(&backend).await;
        backend.set_running("app", false);
        ev.send(ContainerEvent { id: "id-app".into(), name: None, action: EventAction::Die }).unwrap();
        wait_state(handle, StateKind::Stopped).await;
        let calls = backend.inspect_calls.load(Ordering::SeqCst);
        gate.add_permits(1);
        eventually("not inspected again", || backend.inspect_calls.load(Ordering::SeqCst) == calls + 1).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(handle.snapshot().state, StateKind::Stopped);
        assert!(!handle.snapshot().members[0].running);
        let awake = bus.recent().iter().filter(|e| e.message.contains("group is awake")).count();
        assert_eq!(awake, 1, "only the first inspection found it running");
    }

    #[tokio::test]
    async fn member_change_replaces_an_inspection_in_flight() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", false);
        let (link, _bus, ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        lose_events(&ev);
        let _gate = hang_one_inspection(&backend).await;
        link.spec_tx.send_replace(spec(&["app-v2"], awake_settings()));
        let snap = tokio::time::timeout(Duration::from_secs(2), wait_state(handle, StateKind::Stopped)).await;
        assert_eq!(snap.expect("new member was not inspected").members[0].name, "app-v2");
    }

    #[tokio::test]
    async fn sleep_during_an_inspection_stops_what_it_finds() {
        let backend = MockBackend::with(&["app"], false);
        let (link, _bus, ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        let handle = &link.handle;
        eventually("no first inspection", || backend.inspect_calls.load(Ordering::SeqCst) == 1).await;
        // Started from outside, and the event got lost.
        backend.set_running("app", true);
        lose_events(&ev);
        let gate = hang_one_inspection(&backend).await;
        handle.request_sleep();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(backend.stop_calls.lock().unwrap().is_empty());
        gate.add_permits(1);
        wait_snapshot(handle, "sleep was lost", |s| s.sleeps_total == 1 && s.state == StateKind::Stopped).await;
        assert!(!backend.containers.lock().unwrap()["id-app"].running);
    }

    #[tokio::test]
    async fn failed_stop_is_reported_after_a_look_that_does_not_block() {
        let backend = MockBackend::with(&["app"], true);
        let (link, _bus, ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        *backend.fail_stop.lock().unwrap() = Some("no".into());
        handle.request_sleep();
        let gate = hang_one_inspection(&backend).await;
        handle.hold();
        let snap = tokio::time::timeout(Duration::from_secs(2), wait_snapshot(handle, "hold", |s| s.held)).await;
        assert_eq!(snap.expect("hold was blocked").state, StateKind::Stopping);
        // Dies after the look: the flags from the event win.
        backend.set_running("app", false);
        ev.send(ContainerEvent { id: "id-app".into(), name: None, action: EventAction::Die }).unwrap();
        wait_snapshot(handle, "event was blocked", |s| !s.members[0].running).await;
        gate.add_permits(1);
        let snap = wait_snapshot(handle, "no verdict", |s| s.state != StateKind::Stopping).await;
        assert_eq!((snap.state, snap.members[0].running), (StateKind::Stopped, false));
        assert!(snap.last_error.is_some_and(|e| e.contains("no")));
    }

    #[tokio::test]
    async fn wake_during_stop_does_not_start_a_replacement_that_runs() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", true);
        let (link, _bus, _ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        let handle = &link.handle;
        wait_state(handle, StateKind::Running).await;
        let gate = close(&backend.stop_gate);
        handle.request_sleep();
        wait_state(handle, StateKind::Stopping).await;
        link.spec_tx.send_replace(spec(&["app-v2"], awake_settings()));
        wait_snapshot(handle, "no update", |s| s.members[0].name == "app-v2").await;
        handle.request_wake();
        tokio::time::sleep(Duration::from_millis(50)).await;
        gate.add_permits(1);
        let snap = wait_state(handle, StateKind::Running).await;
        assert_eq!(snap.wakes_total, 0);
        assert!(backend.start_calls.lock().unwrap().is_empty());
    }

    /// Let `gate` pass everything, also calls that have not entered yet.
    async fn open(gate: &Gate) {
        if let Some(semaphore) = gate.lock().unwrap().take() {
            semaphore.add_permits(100);
        }
        // Long enough for the actor to act on it.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    #[tokio::test]
    async fn sleep_or_hold_does_not_outlive_an_external_start() {
        for hold in [false, true] {
            let backend = MockBackend::with(&["app"], false);
            let (link, _bus, ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
            let handle = &link.handle;
            eventually("no first inspection", || backend.inspect_calls.load(Ordering::SeqCst) == 1).await;
            lose_events(&ev);
            let gate = hang_one_inspection(&backend).await;
            if hold {
                handle.hold();
                wait_snapshot(handle, "not held", |s| s.held).await;
                handle.release();
                wait_snapshot(handle, "not released", |s| !s.held).await;
            } else {
                handle.request_sleep();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            backend.set_running("app", true);
            ev.send(ContainerEvent { id: "id-app".into(), name: None, action: EventAction::Start }).unwrap();
            wait_state(handle, StateKind::Running).await;
            assert_eq!(handle.ensure_ready().await, WakeOutcome::Ready);
            gate.add_permits(1);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let snap = handle.snapshot();
            assert_eq!((snap.state, snap.sleeps_total), (StateKind::Running, 0), "hold: {hold}");
        }
    }

    /// Stop `app`, replace it by `members` meanwhile and ask for a wake. The stop still waits
    /// at `stop_gate`, and the next inspection will wait at `inspect_gate`.
    async fn wake_while_members_change_during_stop(backend: &Arc<MockBackend>, members: &[&str]) -> TestActor {
        let actor = setup_with(Arc::clone(backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        let handle = &actor.0.handle;
        wait_state(handle, StateKind::Running).await;
        close(&backend.stop_gate);
        handle.request_sleep();
        wait_state(handle, StateKind::Stopping).await;
        actor.0.spec_tx.send_replace(spec(members, awake_settings()));
        wait_snapshot(handle, "no update", |s| s.members.iter().any(|m| m.name == "app-v2")).await;
        handle.request_wake();
        tokio::time::sleep(Duration::from_millis(50)).await;
        close(&backend.inspect_gate);
        actor
    }

    #[tokio::test]
    async fn failed_stop_with_a_pending_wake_does_not_start_a_replacement_that_runs() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", true);
        *backend.fail_stop.lock().unwrap() = Some("no".into());
        let (link, _bus, _ev) = wake_while_members_change_during_stop(&backend, &["app-v2"]).await;
        open(&backend.stop_gate).await;
        open(&backend.inspect_gate).await;
        let snap = wait_state(&link.handle, StateKind::Running).await;
        assert_eq!(snap.wakes_total, 0);
        assert!(backend.start_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sleep_after_a_pending_wake_wins() {
        // While stopping, and while the replacement is inspected after the stop.
        for stopped in [false, true] {
            let backend = MockBackend::with(&["app"], true);
            backend.add("app-v2", false);
            let (link, _bus, _ev) = wake_while_members_change_during_stop(&backend, &["app-v2"]).await;
            if stopped {
                open(&backend.stop_gate).await;
            }
            link.handle.request_sleep();
            tokio::time::sleep(Duration::from_millis(50)).await;
            open(&backend.stop_gate).await;
            open(&backend.inspect_gate).await;
            let snap = link.handle.snapshot();
            assert_eq!((snap.state, snap.wakes_total), (StateKind::Stopped, 0), "stopped: {stopped}");
        }
    }

    #[tokio::test]
    async fn pending_wake_does_not_survive_a_later_stop() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", false);
        let (link, _bus, ev) = wake_while_members_change_during_stop(&backend, &["app", "app-v2"]).await;
        let handle = &link.handle;
        open(&backend.stop_gate).await;
        // Half of the group runs, so this sleep has something to stop right away.
        backend.set_running("app-v2", true);
        ev.send(ContainerEvent { id: "id-app-v2".into(), name: None, action: EventAction::Start }).unwrap();
        wait_snapshot(handle, "event not seen", |s| s.members[1].running).await;
        handle.request_sleep();
        wait_snapshot(handle, "not stopped", |s| s.sleeps_total == 2).await;
        open(&backend.inspect_gate).await;
        let snap = handle.snapshot();
        assert_eq!((snap.state, snap.wakes_total), (StateKind::Stopped, 0));
    }

    #[tokio::test]
    async fn commands_during_the_look_after_a_failed_start_are_carried_out() {
        for command in ["sleep", "hold", "wake"] {
            let backend = MockBackend::with(&["app"], false);
            let settings = GroupSettings {
                health: crate::config::HealthSpec::Tcp("127.0.0.1:1".into()),
                start_timeout: Duration::from_millis(100),
                ..awake_settings()
            };
            let (link, _bus, _ev) = setup_with(Arc::clone(&backend), spec(&["app"], settings), NO_PERIODIC);
            let handle = &link.handle;
            eventually("no first inspection", || backend.inspect_calls.load(Ordering::SeqCst) == 1).await;
            close(&backend.inspect_gate);
            handle.request_wake();
            // The health probe hangs until `start_timeout`, the look after it is the third.
            eventually("no look", || backend.inspect_calls.load(Ordering::SeqCst) == 3).await;
            match command {
                "sleep" => handle.request_sleep(),
                "hold" => handle.hold(),
                _ => handle.force_wake(),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(handle.snapshot().state, StateKind::Starting);
            open(&backend.inspect_gate).await;
            let snap = handle.snapshot();
            if command == "wake" {
                assert_eq!(snap.wakes_total, 2, "operator wake was lost");
            } else {
                assert_eq!((snap.state, snap.sleeps_total), (StateKind::Stopped, 1), "{command}");
                assert!(!backend.containers.lock().unwrap()["id-app"].running);
            }
        }
    }

    #[tokio::test]
    async fn shutdown_does_not_inspect_after_a_failing_stop() {
        let backend = MockBackend::with(&["app"], true);
        *backend.fail_stop.lock().unwrap() = Some("no".into());
        let (link, _bus, _ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        wait_state(&link.handle, StateKind::Running).await;
        close(&backend.stop_gate);
        link.handle.request_sleep();
        wait_state(&link.handle, StateKind::Stopping).await;
        close(&backend.inspect_gate);
        link.cancel.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;
        open(&backend.stop_gate).await;
        tokio::time::timeout(Duration::from_secs(1), link.task).await.expect("shutdown was blocked").unwrap();
    }

    fn spawn_waiter(link: &ActorLink) -> JoinHandle<WakeOutcome> {
        let handle = Arc::clone(&link.handle);
        tokio::spawn(async move { handle.ensure_ready_with(Some(crate::config::WakeMode::Hold)).await })
    }

    async fn outcome(waiter: JoinHandle<WakeOutcome>) -> WakeOutcome {
        // Below `hold_timeout`, after which the waiter gives up by itself.
        tokio::time::timeout(Duration::from_secs(3), waiter).await.expect("request left waiting").unwrap()
    }

    #[tokio::test]
    async fn sleep_does_not_beat_a_wake_that_requests_wait_for() {
        // While stopping, while the replacement is inspected after the stop, and then with a
        // part of the group running.
        for (phase, waiting) in [(0, true), (1, true), (2, true), (0, false)] {
            let backend = MockBackend::with(&["app"], true);
            backend.add("app-v2", false);
            let (link, bus, ev) = wake_while_members_change_during_stop(&backend, &["app", "app-v2"]).await;
            let handle = &link.handle;
            let waiter = waiting.then(|| spawn_waiter(&link));
            tokio::time::sleep(Duration::from_millis(50)).await;
            if phase > 0 {
                open(&backend.stop_gate).await;
            }
            if phase > 1 {
                backend.set_running("app-v2", true);
                ev.send(ContainerEvent { id: "id-app-v2".into(), name: None, action: EventAction::Start }).unwrap();
                wait_snapshot(handle, "event not seen", |s| s.members[1].running).await;
            }
            handle.request_sleep();
            tokio::time::sleep(Duration::from_millis(50)).await;
            open(&backend.stop_gate).await;
            open(&backend.inspect_gate).await;
            let ignored = bus.recent().iter().any(|e| e.message.contains("while requests wait"));
            assert_eq!(ignored, waiting, "phase {phase}");
            match waiter {
                Some(waiter) => assert_eq!(outcome(waiter).await, WakeOutcome::Ready, "phase {phase}"),
                None => assert_eq!((handle.snapshot().state, handle.snapshot().wakes_total), (StateKind::Stopped, 0)),
            }
        }
    }

    #[tokio::test]
    async fn hold_beats_a_wake_that_requests_wait_for() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", false);
        let (link, _bus, _ev) = wake_while_members_change_during_stop(&backend, &["app-v2"]).await;
        let waiter = spawn_waiter(&link);
        tokio::time::sleep(Duration::from_millis(50)).await;
        link.handle.hold();
        assert_eq!(outcome(waiter).await, WakeOutcome::Held);
        open(&backend.stop_gate).await;
        open(&backend.inspect_gate).await;
        assert_eq!(link.handle.snapshot().state, StateKind::Stopped);
        assert!(backend.start_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn automatic_stop_waits_for_a_pending_wake() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", false);
        let (link, _bus, ev) = wake_while_members_change_during_stop(&backend, &["app", "app-v2"]).await;
        let waiter = spawn_waiter(&link);
        open(&backend.stop_gate).await;
        let settings = GroupSettings { idle_timeout: Duration::from_millis(100), ..awake_settings() };
        link.spec_tx.send_replace(spec(&["app", "app-v2"], settings));
        ev.send(ContainerEvent { id: "id-app-v2".into(), name: None, action: EventAction::Start }).unwrap();
        // Half of the group has been running for longer than idle_timeout.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(link.handle.snapshot().sleeps_total, 1);
        open(&backend.inspect_gate).await;
        assert_eq!(outcome(waiter).await, WakeOutcome::Ready);
    }

    /// Containers start, but the group never becomes healthy.
    fn unhealthy_settings(start_timeout: Duration) -> GroupSettings {
        GroupSettings {
            health: crate::config::HealthSpec::Tcp("127.0.0.1:1".into()),
            start_timeout,
            ..awake_settings()
        }
    }

    /// A start that has failed and now hangs in the inspection after it, with a request
    /// waiting for it.
    async fn failed_start_being_inspected(backend: &Arc<MockBackend>) -> (TestActor, JoinHandle<WakeOutcome>) {
        let settings = unhealthy_settings(Duration::from_millis(100));
        let actor = setup_with(Arc::clone(backend), spec(&["app"], settings), NO_PERIODIC);
        eventually("no first inspection", || backend.inspect_calls.load(Ordering::SeqCst) == 1).await;
        close(&backend.inspect_gate);
        let waiter = spawn_waiter(&actor.0);
        // The health probe hangs until `start_timeout`, the look after it is the third.
        eventually("no look", || backend.inspect_calls.load(Ordering::SeqCst) == 3).await;
        (actor, waiter)
    }

    #[tokio::test]
    async fn request_learns_of_the_failure_when_a_sleep_follows_at_once() {
        let backend = MockBackend::with(&["app"], false);
        let ((link, _bus, _ev), waiter) = failed_start_being_inspected(&backend).await;
        let handle = &link.handle;
        handle.request_sleep();
        tokio::time::sleep(Duration::from_millis(50)).await;
        open(&backend.inspect_gate).await;
        let result = outcome(waiter).await;
        assert!(matches!(&result, WakeOutcome::Failed(e) if e.contains("not ready")), "{result:?}");
        assert_eq!(wait_state(handle, StateKind::Stopped).await.sleeps_total, 1);
        // That failure is not the result of the next attempt.
        link.spec_tx.send_replace(spec(&["app"], awake_settings()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(handle.wake_and_wait().await, WakeOutcome::Ready);
    }

    #[tokio::test]
    async fn changes_do_not_prolong_the_look_after_a_failed_start() {
        let backend = MockBackend::with(&["app"], false);
        let ((link, _bus, ev), waiter) = failed_start_being_inspected(&backend).await;
        let look = backend.inspect_gate.lock().unwrap().clone().unwrap();
        // Any later inspection hangs on its own.
        close(&backend.inspect_gate);
        lose_events(&ev);
        tokio::time::sleep(Duration::from_millis(50)).await;
        backend.add("app-v2", true);
        link.spec_tx.send_replace(spec(&["app-v2"], awake_settings()));
        wait_snapshot(&link.handle, "no update", |s| s.members[0].name == "app-v2").await;
        look.add_permits(100);
        assert!(matches!(outcome(waiter).await, WakeOutcome::Failed(_)));
        assert!(!link.handle.snapshot().members[0].running);
        open(&backend.inspect_gate).await;
        assert!(link.handle.snapshot().members[0].running, "replacement was not inspected");
    }

    #[tokio::test]
    async fn replacement_during_the_look_after_a_failed_stop_is_not_started() {
        let backend = MockBackend::with(&["app"], true);
        backend.add("app-v2", true);
        *backend.fail_stop.lock().unwrap() = Some("no".into());
        let (link, _bus, _ev) = setup_with(Arc::clone(&backend), spec(&["app"], awake_settings()), NO_PERIODIC);
        wait_state(&link.handle, StateKind::Running).await;
        let calls = backend.inspect_calls.load(Ordering::SeqCst);
        close(&backend.inspect_gate);
        link.handle.request_sleep();
        eventually("no look", || backend.inspect_calls.load(Ordering::SeqCst) > calls).await;
        link.spec_tx.send_replace(spec(&["app-v2"], awake_settings()));
        let waiter = spawn_waiter(&link);
        tokio::time::sleep(Duration::from_millis(50)).await;
        open(&backend.inspect_gate).await;
        assert_eq!(outcome(waiter).await, WakeOutcome::Ready);
        assert!(backend.start_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hold_during_a_start_that_fails_stops_what_it_left_running() {
        let backend = MockBackend::with(&["app"], false);
        let settings = unhealthy_settings(Duration::from_millis(300));
        let (link, _bus, _ev) = setup_with(Arc::clone(&backend), spec(&["app"], settings), NO_PERIODIC);
        let waiter = spawn_waiter(&link);
        wait_state(&link.handle, StateKind::Starting).await;
        link.handle.hold();
        assert_eq!(outcome(waiter).await, WakeOutcome::Held);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let snap = link.handle.snapshot();
        assert_eq!((snap.state, snap.sleeps_total), (StateKind::Stopped, 1));
        assert!(!backend.containers.lock().unwrap()["id-app"].running);
    }
}
