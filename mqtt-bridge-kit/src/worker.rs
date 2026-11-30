//! The device worker (Bridge Runtime spec §5; lifted from mqtt_ac's `coolmaster.rs` — catch-up,
//! `DeviceOutage`, `command_failed`, paced reconnects — and mqtt_lutron's probe accounting).
//!
//! It owns the driver and calls it one operation at a time, each under its deadline: an overrun,
//! a `LinkError` or a helper's `link_lost` is a lost link, never a hang. The link goes
//! `Connecting` → `Proving` (connected, awaiting the first good read or probe) → `Up`, or `Down`;
//! `Down` retries after the pacing interval — at most one connect per `retry`, after a failed
//! connect and after a lost link alike (no-hang 3b: a device that accepts and drops was reconnected
//! to in a loop). Entering `Up` runs the catch-up: the proving read, the outage conflict rule over
//! what was held, then the held state applied. The outage is one episode in the log: INFO
//! `device_connection_lost` on its first failure, DEBUG retries, one WARN `device_unreachable` past
//! the threshold, INFO `device_recovered` once the catch-up is done — never on a bare connect.
//!
//! It waits on nothing but the driver (bounded), its mailbox and its pacing: what it reports goes
//! to [`Reports`], which never waits, so a stalled broker holds up none of its work.
//!
//! The worker runs on a thread of its own, on a single-threaded runtime (`spawn`): the driver's
//! futures need not be `Send`, and a driver that blocks its thread holds up only itself — never the
//! MQTT side or the stop.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{oneshot, watch};
use tracing::{debug, error, info, warn, Instrument, Span};

use crate::driver::{DeviceDriver, DriverInfo, FailureClass, Feedback, LinkError, OpError, PropertyMap, Scope, Writes};
use crate::generations::{ContextualState, RequestContext, RequestKind, RequestPolicy};
use crate::link::{Abandoned, LinkContext, LinkHandle, OpClock};
use crate::mailbox::{Held, Mailbox, ReadKey, Resolution, StateValue, Unanswered, Work};
use crate::replies::{reply_payload, Answer, ReplyTo};
use crate::reports::{LinkStatus, Outbound, Reports};
use crate::wire::{Conflict, ErrorReport, Reason};

/// While the worker writes to a `Writes::Unacknowledged` device without a pause, it still probes at
/// least this often, so what it wrote is proven taken — or the device found gone — within this and
/// the probe's deadline (mqtt_lutron's `BUSY_PROBE`).
pub const BUSY_PROBE: Duration = Duration::from_secs(2);

/// The bound on `disconnect` at shutdown.
pub const DISCONNECT_BOUND: Duration = Duration::from_secs(2);

/// The device's reachability as the worker sees it. The worker outlives every link, so an outage
/// is one episode however many attempts it takes (the logging policy, and the owner's device-down
/// policy).
struct DeviceOutage {
    warn_after: Duration,
    /// A recovered link that lasts this long ends the outage.
    stable: Duration,
    current: Option<Episode>,
}

struct Episode {
    since: Instant,
    attempts: u32,
    warned: bool,
    /// What the catch-ups of the episode applied, refused and dropped, for its recovery line.
    applied: usize,
    refused: u32,
    expired: u32,
    /// When the link now on trial recovered: the outage ends once it has lasted `stable`.
    on_trial: Option<Instant>,
}

impl DeviceOutage {
    fn new(warn_after: Duration, stable: Duration) -> DeviceOutage {
        DeviceOutage { warn_after, stable, current: None }
    }

    /// The link was lost, or an attempt to connect (or prove) failed. A link on trial lost is one
    /// more attempt of its outage.
    fn failed(&mut self, error: &LinkError) {
        let Some(episode) = &mut self.current else {
            self.current =
                Some(Episode { since: Instant::now(), attempts: 1, warned: false, applied: 0, refused: 0, expired: 0, on_trial: None });
            info!(kind = "device_connection_lost", error = %error, "Device unreachable; retrying");
            return;
        };
        episode.on_trial = None;
        episode.attempts += 1;
        let down_for_ms = episode.since.elapsed().as_millis() as u64;
        if !episode.warned && episode.since.elapsed() >= self.warn_after {
            episode.warned = true;
            warn!(kind = "device_unreachable", error = %error, attempts = episode.attempts, down_for_ms, "Device unreachable; still retrying");
        } else {
            debug!(error = %error, attempts = episode.attempts, down_for_ms, "Device still unreachable");
        }
    }

    /// Proven alive, with the state held meanwhile applied. Outside an outage that is all; during
    /// one, the link is on trial until it has lasted `stable` ([`stable`](Self::stable)).
    fn recovered(&mut self, applied: usize, refused: u32, expired: u32) {
        match &mut self.current {
            Some(episode) => {
                episode.applied += applied;
                episode.refused += refused;
                episode.expired += expired;
                episode.on_trial = Some(Instant::now());
                debug!(attempts = episode.attempts, "Device proven alive; the outage ends once the link lasts");
            }
            None => info!(applied, "Connected to the device"),
        }
    }

    /// When the link on trial will have lasted `stable`, if one is on trial.
    fn stable_at(&self) -> Option<Instant> {
        self.current.as_ref().and_then(|e| e.on_trial).map(|at| at + self.stable)
    }

    /// The link on trial has lasted: the outage is over — one INFO with its length, up to that
    /// link's recovery, and what its catch-ups did.
    fn stable(&mut self) {
        let Some(on_trial) = self.current.as_ref().and_then(|e| e.on_trial) else {
            return;
        };
        if on_trial.elapsed() < self.stable {
            return;
        }
        if let Some(episode) = self.current.take() {
            info!(
                kind = "device_recovered",
                down_for_ms = on_trial.saturating_duration_since(episode.since).as_millis() as u64,
                attempts = episode.attempts,
                applied = episode.applied,
                refused = episode.refused,
                expired = episode.expired,
                "Device reachable again"
            );
        }
    }
}

/// One driver operation, under `bound` and the link's `link_lost`: an overrun or a lost link is a
/// `LinkError`. An operation is not started on a link already lost (review R6). One admitted while
/// the link was live and completed wins over a loss noticed at the same moment — its result is what
/// the device did; the loss is seen at the worker's next step.
async fn op<T>(
    handle: &LinkHandle,
    bound: Duration,
    what: &str,
    operation: impl Future<Output = Result<T, OpError>>,
) -> Result<T, OpError> {
    if let Some(lost) = handle.loss() {
        return Err(OpError::Link(lost));
    }
    let deadline = Instant::now() + bound;
    handle.set_deadline(Some(deadline));
    // WAIT: device-op
    let result = tokio::select! {
        biased;
        done = tokio::time::timeout_at(deadline.into(), crate::link::under_deadline(deadline, operation)) => match done {
            Ok(result) => result,
            Err(_) => Err(OpError::Link(LinkError::new(format!("{what} missed its deadline ({} ms)", bound.as_millis())))),
        },
        lost = handle.lost() => Err(OpError::Link(lost)),
    };
    handle.set_deadline(None);
    result
}

/// Sleep until `at`, or for good when there is none.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        // WAIT: worker-up
        None => std::future::pending::<()>().await,
    }
}

fn batch_context(original: &RequestContext, values: &[StateValue]) -> RequestContext {
    original.clone().bounded_deadline(values.iter().filter_map(|value| value.deadline).min())
}

/// How the outage conflict rule decides a checked value (Store kit spec §4.5): against the
/// device's current value (`None`: the device did not say) and the last value the bridge saw
/// before the outage (`None`: none, a first install). The first row that holds decides:
/// 1. the current value known and the requested one → nothing to write;
/// 2. no before value → applied: nothing can have changed;
/// 3. the current value unknown → under `DeviceWins` not applied on a guess (review M6), under
///    `RequestWins` applied;
/// 4. changed since before → `DeviceWins` supersedes, `RequestWins` applies;
/// 5. otherwise → applied.
fn resolve(value: &StateValue, current: Option<&Value>, before: Option<&Value>) -> Resolution {
    resolve_by(value, current, before, crate::default_state_values_equal)
}

fn resolve_by(value: &StateValue, current: Option<&Value>, before: Option<&Value>, equal: impl Fn(&Value, &Value) -> bool) -> Resolution {
    if current.is_some_and(|current| equal(current, &value.value)) {
        return Resolution::Satisfied;
    }
    let Some(before) = before else {
        return Resolution::Apply;
    };
    let Some(current) = current else {
        return match value.conflict {
            Conflict::DeviceWins => Resolution::Unknown,
            Conflict::RequestWins => Resolution::Apply,
        };
    };
    if equal(before, current) {
        return Resolution::Apply;
    }
    match value.conflict {
        Conflict::DeviceWins => Resolution::Superseded,
        Conflict::RequestWins => Resolution::Apply,
    }
}

/// Values by target and property, for the conflict rule.
type Values = HashMap<(String, String), Value>;

/// The conflict rule's "before" values, each with when it was taken.
struct Befores {
    /// What the bridge knew of the device when its outage began (the read-back before any).
    device: (Instant, Values),
    /// What the bridge knew when it stopped listening to the broker (the read-back in the
    /// process's first session).
    broker: (Instant, Values),
}

impl Befores {
    /// A checked value's "before" value (review B1): a replayed one's is what the bridge knew when
    /// it stopped listening; a held one's, what it knew of the device when its outage began; one
    /// both replayed and held takes the older of the two first, and the other where the older
    /// lacks the key.
    fn of<'a>(&'a self, value: &'a StateValue) -> Option<&'a Value> {
        let key = (value.target.clone(), value.property.clone());
        // A replay's basis was captured when it arrived (re-gate R2); one without falls back to
        // the snapshot now.
        let broker = value.basis.as_ref().map(|b| (b.at, b.before.as_ref())).unwrap_or_else(|| (self.broker.0, self.broker.1.get(&key)));
        let mut sources: Vec<(Instant, Option<&Value>)> = Vec::new();
        if value.check.replayed {
            sources.push(broker);
        }
        if value.check.held {
            sources.push((self.device.0, self.device.1.get(&key)));
        }
        sources.sort_by_key(|(at, _)| *at);
        sources.into_iter().find_map(|(_, before)| before)
    }
}

fn index_map(map: &BTreeMap<String, PropertyMap>, into: &mut Values) {
    for (target, values) in map {
        for (property, value) in values {
            into.insert((target.clone(), property.clone()), value.clone());
        }
    }
}

/// What the Up loop does next.
enum Step {
    PolicyChanged,
    /// The link on trial has lasted: the outage ends.
    Stable,
    Probe,
    Poll,
    Work(Work),
}

// Only a field present in the read may supply conflict evidence. Resolve its value
// against the live model after all intervening validation and driver awaits.
type Observations = BTreeMap<String, (RequestContext, BTreeSet<String>)>;

/// See the module documentation.
pub(crate) struct Worker<D: DeviceDriver> {
    pub(crate) driver: D,
    info: DriverInfo,
    instance: String,
    mailbox: Arc<Mailbox>,
    reports: Arc<Reports>,
    abandoned: Arc<Abandoned>,
    /// The running operation's deadline, for the watchdog on the MQTT side.
    clock: Arc<OpClock>,
    outage: DeviceOutage,
    generation: u64,
    last_heard: Instant,
    /// When the last connect began: the next waits out `retry` from it.
    last_attempt: Option<Instant>,
    /// What the bridge knew of the device when a link that had recovered (its catch-up done) was
    /// last lost, and when: the conflict rule's "before" values for a device outage. Before any,
    /// the read-back stands for it. A link lost before its catch-up is done leaves it as it is
    /// (review M1: retaken from the proving read's values, it forgot a change at the wall).
    before: Option<(Instant, BTreeMap<String, PropertyMap>)>,
    before_policy: Option<RequestPolicy>,
    /// Whether the current link has recovered: proven, and its catch-up done.
    recovered: bool,
    /// The config `configure` last took for each target on this link: one identical is not handed
    /// over again while the link stays up (every reconnect replays the retained configs; review
    /// MINOR 5). Forgotten when the link is lost — the device may have lost its setup with it.
    configured: HashMap<String, (RequestContext, Option<Value>)>,
    recovery_epoch: u64,
    /// Whether the driver's `Unsupported` probe was said (once per process).
    unsupported_probe_said: bool,
    /// The stop, once the worker runs on its thread: asked, no more work is taken.
    stopping: Option<watch::Receiver<bool>>,
}

impl<D: DeviceDriver> Worker<D> {
    pub(crate) fn new(driver: D, info: DriverInfo, instance: &str, mailbox: Arc<Mailbox>, reports: Arc<Reports>) -> Worker<D> {
        Worker {
            driver,
            outage: DeviceOutage::new(info.timing.outage_warn, info.timing.stable),
            info,
            instance: instance.to_owned(),
            mailbox,
            reports,
            abandoned: Arc::new(Abandoned::default()),
            clock: Arc::new(OpClock::new()),
            generation: 0,
            last_heard: Instant::now(),
            last_attempt: None,
            before: None,
            before_policy: None,
            recovered: false,
            configured: HashMap::new(),
            recovery_epoch: 0,
            unsupported_probe_said: false,
            stopping: None,
        }
    }

    /// Whether the stop has been asked: no more work is taken.
    fn stopping(&self) -> bool {
        self.stopping.as_ref().is_some_and(|stop| *stop.borrow())
    }

    /// A probe or read proved every write made before it: the unproven ones, and their assumptions.
    fn proven(&self) {
        let proven = self.mailbox.proven();
        self.reports.assumptions_proven(&proven);
    }

    /// The clock the watchdog on the MQTT side reads.
    pub(crate) fn clock(&self) -> Arc<OpClock> {
        self.clock.clone()
    }

    /// The blocking calls' count, which the watchdog reads too: a cap that stays full is a dead
    /// worker.
    pub(crate) fn abandoned(&self) -> Arc<Abandoned> {
        self.abandoned.clone()
    }

    /// The worker's life: link after link. It never returns; the stop cancels it.
    pub(crate) async fn run(&mut self) {
        self.reports.status(LinkStatus::Connecting);
        loop {
            if let Some(at) = self.last_attempt {
                let resume = at + self.info.timing.retry;
                loop {
                    let mailbox = self.mailbox.clone();
                    // WAIT: worker-retry
                    tokio::select! {
                        () = tokio::time::sleep_until(resume.into()) => break,
                        () = mailbox.policy_changed() => self.retire_cached(),
                    }
                }
            }
            self.retire_cached();
            self.last_attempt = Some(Instant::now());
            self.generation += 1;
            let mut ctx =
                LinkContext::new(self.generation, &self.instance, self.reports.clone(), self.abandoned.clone(), self.clock.clone());
            let handle = ctx.handle();
            let error = self.link(&mut ctx, &handle).await;
            self.down(ctx, error).await;
        }
    }

    /// One link, from its connect until it is lost.
    async fn link(&mut self, ctx: &mut LinkContext, handle: &LinkHandle) -> LinkError {
        let timing = self.info.timing;
        let driver = &mut self.driver;
        // WAIT: device-op
        if let Err(e) = op(handle, timing.connect, "connect", async { driver.connect(ctx).await.map_err(OpError::Link) }).await {
            return link_error(e);
        }
        let read = match self.prove(handle).await {
            Ok(read) => read,
            Err(e) => return e,
        };
        let refused = self.mailbox.connected();
        self.reports.status(LinkStatus::Connected);
        let applied = match self.catch_up(handle, read).await {
            Ok(applied) => applied,
            Err(e) => return e,
        };
        self.recovered = true;
        self.outage.recovered(applied, refused, self.mailbox.take_expired());
        self.serve(handle).await
    }

    /// Proof of life: the first good read — or, for a driver that cannot read, probe. A device
    /// that answers with something unusable has answered: that proves it alive too.
    async fn prove(&mut self, handle: &LinkHandle) -> Result<Option<Observations>, LinkError> {
        let timing = self.info.timing;
        let observation = self.reports.observation(&RequestContext::default());
        // WAIT: device-op
        match op(handle, timing.operation, "read_state", self.driver.read_state_with_context(Scope::All)).await {
            Ok(states) => {
                self.proven();
                Ok(Some(self.fold(states, &observation)))
            }
            Err(OpError::Link(e)) => Err(e),
            // WAIT: device-op
            Err(OpError::Unsupported(_)) => match op(handle, timing.probe_deadline, "probe", self.driver.probe()).await {
                Err(OpError::Link(e)) => Err(e),
                Err(OpError::Unsupported(message)) => {
                    self.unsupported_probe(&message);
                    Ok(None)
                }
                _ => Ok(None),
            },
            Err(other) => {
                debug!(error = %other, "The device answered the proving read with something unusable");
                Ok(None)
            }
        }
    }

    /// The conflict rule's "before" values, for each way a value can be checked (Store kit spec
    /// §4.5): see [`Befores::of`].
    fn befores(&self) -> Befores {
        let (device_at, mut device) = self.before.clone().unwrap_or_else(|| self.reports.read_back_before());
        if let Some(RequestPolicy::Fenced(current)) = self.reports.current_policy() {
            if self.before.is_some() {
                match &self.before_policy {
                    Some(RequestPolicy::Fenced(saved)) => device.retain(|target, _| {
                        current.targets.contains_key(target) && current.targets.get(target) == saved.targets.get(target)
                    }),
                    _ => device.clear(),
                }
            }
        }
        let (broker_at, broker) = self.reports.broker_before();
        let (mut device_values, mut broker_values) = (HashMap::new(), HashMap::new());
        index_map(&device, &mut device_values);
        index_map(&broker, &mut broker_values);
        Befores { device: (device_at, device_values), broker: (broker_at, broker_values) }
    }

    /// Entering `Up`: what was held while the device was down, decided by the conflict rule
    /// against the proving read — a target it did not give is read on its own — then applied a
    /// target at a time; then, for an unacknowledged device, a probe proves it taken. Returns how
    /// many values were written.
    async fn catch_up(&mut self, handle: &LinkHandle, read: Option<Observations>) -> Result<usize, LinkError> {
        let proving = read.unwrap_or_default();
        let mut applied = 0;
        // A target's setup first, then the held values.
        while let Some((target, config, context)) = self.mailbox.take_held_config_with_context() {
            let span = context.operation_span(handle.instance(), "configure");
            self.configure(handle, &target, config, context).instrument(span).await?;
        }
        // Nothing more is taken once the stop is asked (re-gate 4 minor 1).
        while !self.stopping() {
            match self.mailbox.take_held() {
                None => break,
                Some(Held::Config { target, config, context }) => {
                    let span = context.operation_span(handle.instance(), "configure");
                    self.configure(handle, &target, config, context).instrument(span).await?;
                }
                Some(Held::Values(held)) => {
                    let span =
                        held.values.last().map(|value| value.context.operation_span(handle.instance(), "apply")).unwrap_or_else(Span::none);
                    let operation = async {
                        let apply = self.decide(handle, &held.target, held.values, &proving).await?;
                        self.write_values(handle, &held.target, apply).await
                    };
                    // WAIT: device-op
                    applied += operation.instrument(span).await?;
                }
            }
        }
        self.abandon(std::iter::empty());
        if self.info.writes == Writes::Unacknowledged && self.mailbox.unproven_since().is_some() {
            self.probe(handle).await?;
        }
        Ok(applied)
    }

    /// Requests a change at the device won (`unknown`: whose current value is unknown, under
    /// `DeviceWins`): dropped, each reported on `Error`.
    fn superseded(&self, values: &[StateValue], unknown: bool) {
        let message = if unknown {
            "the device's current value is unknown; under DeviceWins a request is not applied on a guess"
        } else {
            "the device was changed during the outage; the change at the device wins"
        };
        for value in values {
            info!(target = %value.target, property = %value.property, unknown, "A held request was superseded by a change at the device");
            self.reports.request_error(
                ErrorReport::new(Reason::Superseded, message).context(&value.context).target(Some(&value.target)).property(&value.property),
            );
        }
    }

    /// Writes held again before proof that leave unapplied — superseded, failed, or (from the
    /// mailbox) expired: the device may never have taken them, so their assumed values are
    /// withdrawn (second final gate, Claude's minor 1). A value never held again has nothing to
    /// withdraw.
    fn abandon<'a>(&self, values: impl Iterator<Item = &'a StateValue>) {
        let expired = self.mailbox.take_abandoned_with_context();
        let gone = values.filter(|v| v.reheld).map(|v| (v.target.clone(), v.property.clone(), v.context.clone()));
        for (target, property, context) in gone.chain(expired) {
            self.reports.assumption_abandoned_with_context(&target, &property, &context);
        }
    }

    fn retire_cached(&mut self) {
        let reports = &self.reports;
        if let Some(seed) = reports.recovery_cache(self.recovery_epoch) {
            self.recovery_epoch = seed.epoch;
            self.configured = seed
                .configurations
                .into_iter()
                .map(|(target, config)| {
                    let context = RequestContext::new(&seed.generations.targets[&target]).expect("validated recovery setup generation");
                    (target, (context, Some(config)))
                })
                .collect();
            self.before = Some((Instant::now(), seed.states));
            self.before_policy = Some(RequestPolicy::Fenced(seed.generations));
            return;
        }
        self.configured.retain(|target, (context, _)| reports.context_is_current(Some(target), context));
        if let (Some((_, values)), Some(RequestPolicy::Fenced(saved)), Some(RequestPolicy::Fenced(current))) =
            (&mut self.before, &self.before_policy, reports.current_policy())
        {
            values.retain(|target, _| current.targets.contains_key(target) && current.targets.get(target) == saved.targets.get(target));
        }
    }

    /// Fold a read into the retained model.
    fn fold(&self, states: Vec<ContextualState>, observation: &RequestContext) -> Observations {
        let mut observed = Observations::new();
        for sample in states {
            let Some(context) = sample.context.sample_under(observation) else { continue };
            let target = sample.state.target;
            let fields: Vec<_> = sample.state.values.keys().filter(|f| crate::topics::valid_segment(f)).cloned().collect();
            if self.reports.merge_report(&target, sample.state.values, false, &context) {
                let (source, previous) = observed.entry(target).or_insert_with(|| (context.clone(), BTreeSet::new()));
                if *source != context && self.reports.fenced() {
                    previous.clear();
                }
                *source = context;
                previous.extend(fields);
            }
        }
        observed
    }

    /// Pure driver admission runs under the operation clock, before cached or
    /// conflict-based acceptance as well as before dispatch.
    async fn validate(
        &self,
        handle: &LinkHandle,
        target: Option<&str>,
        context: &RequestContext,
        kind: RequestKind<'_>,
        mutation: bool,
    ) -> Result<(), OpError> {
        // Pure validation is polled only inside the bounded op below.
        op(handle, self.info.timing.operation, "validate_request", async {
            if mutation && !self.reports.context_is_current(target, context) {
                return Err(OpError::Rejected(crate::mailbox::Refusal::StaleGeneration.as_str().into()));
            }
            self.driver.validate_request(target, context, kind).map_err(|error| match error {
                OpError::Partial(_) => OpError::Rejected("driver validation must reject the complete request".into()),
                error => error,
            })
        })
        .await
    }

    fn rejected_values(&self, values: &[StateValue], error: &OpError) {
        let (reason, message) = classify(error);
        for value in values {
            self.reports.request_error(
                ErrorReport::new(reason, message).context(&value.context).target(Some(&value.target)).property(&value.property),
            );
        }
        self.mailbox.failed();
        self.abandon(values.iter());
    }

    /// Apply one target's values together. A failure of the request alone is reported and the
    /// request passed over; only a lost link is an error.
    async fn write_values(&mut self, handle: &LinkHandle, target: &str, values: Vec<StateValue>) -> Result<usize, LinkError> {
        if values.is_empty() {
            self.mailbox.failed();
            return Ok(0);
        }
        let map: PropertyMap = values.iter().map(|v| (v.property.clone(), v.value.clone())).collect();
        let context = batch_context(&values.last().expect("nonempty values").context, &values);
        let observation = self.reports.observation(&context);
        match self.validate(handle, Some(target), &observation, RequestKind::Apply(&map), true).await {
            Ok(()) => {}
            Err(OpError::Link(error)) => return Err(error),
            Err(error) => {
                self.rejected_values(&values, &error);
                return Ok(0);
            }
        }
        let values = self.mailbox.revalidate(values);
        if values.is_empty() {
            return Ok(0);
        }
        let map: PropertyMap = values.iter().map(|v| (v.property.clone(), v.value.clone())).collect();
        let feedback = self.mailbox.feedback(target, self.info.feedback);
        let context = batch_context(&values.last().expect("revalidated nonempty values").context, &values).observing(&observation);
        let span = context.operation_span(handle.instance(), "apply");
        let operation = async {
            let reported_before = self.reports.reports_for(target);
            let timing = self.info.timing;
            // WAIT: device-op
            match op(handle, timing.operation, "apply", self.driver.apply_with_context(target, &map, &context)).await {
                Ok(()) => {
                    self.mailbox.applied(self.info.writes == Writes::Unacknowledged);
                    if self.info.writes == Writes::Acknowledged {
                        // What the device acknowledged is what the bridge knows (the lead's F2).
                        self.reports.written_with_context(target, &map, reported_before, &context);
                    }
                    if feedback == Feedback::Assumed {
                        self.reports.assume_after_write(target, map, &context, reported_before, self.info.writes == Writes::Unacknowledged);
                    }
                    Ok(values.len())
                }
                Err(OpError::Link(e)) => Err(e),
                Err(OpError::Partial(failures)) => {
                    // Every value it does not name was applied; those it names failed, each said.
                    let failed = |v: &StateValue| failures.iter().any(|f| f.property == v.property);
                    self.abandon(values.iter().filter(|v| failed(v)));
                    self.mailbox.retain_in_flight(|v| !failed(v));
                    self.mailbox.applied(self.info.writes == Writes::Unacknowledged);
                    let applied: PropertyMap = map
                        .iter()
                        .filter(|(property, _)| !failures.iter().any(|f| f.property == **property))
                        .map(|(property, value)| (property.clone(), value.clone()))
                        .collect();
                    let count = applied.len();
                    if self.info.writes == Writes::Acknowledged {
                        self.reports.written_with_context(target, &applied, reported_before, &context);
                    }
                    if feedback == Feedback::Assumed {
                        self.reports.assume_after_write(
                            target,
                            applied,
                            &context,
                            reported_before,
                            self.info.writes == Writes::Unacknowledged,
                        );
                    }
                    for failure in &failures {
                        let reason = match failure.class {
                            FailureClass::Rejected => Reason::Rejected,
                            FailureClass::Unusable => Reason::Unusable,
                            FailureClass::Unsupported => Reason::Unsupported,
                        };
                        if reason == Reason::Rejected {
                            warn!(kind = "command_rejected", target, property = %failure.property, error = %failure.error, "The device rejected a property of a request");
                        } else {
                            info!(target, property = %failure.property, error = %failure.error, ?reason, "A property of a request failed");
                        }
                        if let Some(value) = values.iter().find(|value| value.property == failure.property) {
                            self.reports.request_error(
                                ErrorReport::new(reason, failure.error.clone())
                                    .context(&value.context)
                                    .target(Some(target))
                                    .property(&failure.property),
                            );
                        }
                    }
                    Ok(count)
                }
                Err(failure) => {
                    self.mailbox.failed();
                    self.abandon(values.iter());
                    let properties: Vec<&str> = values.iter().map(|v| v.property.as_str()).collect();
                    let (reason, message) = classify(&failure);
                    match reason {
                        Reason::Rejected => {
                            warn!(kind = "command_rejected", target, ?properties, error = message, "The device rejected a request")
                        }
                        Reason::Unsupported => {
                            info!(target, ?properties, error = message, "A request named something the device does not support")
                        }
                        _ => debug!(target, ?properties, error = message, "The device's answer to a request was unusable; passed over"),
                    }
                    for value in &values {
                        self.reports.request_error(
                            ErrorReport::new(reason, message).context(&value.context).target(Some(target)).property(&value.property),
                        );
                    }
                    Ok(0)
                }
            }
        };
        // WAIT: device-op
        operation.instrument(span).await
    }

    /// Hand a target its setup — unless `configure` took the same one on this link already.
    async fn configure(
        &mut self,
        handle: &LinkHandle,
        target: &str,
        config: Option<Value>,
        context: RequestContext,
    ) -> Result<(), LinkError> {
        match self.validate(handle, Some(target), &context, RequestKind::Configure(config.as_ref()), true).await {
            Ok(()) => {}
            Err(OpError::Link(error)) => return Err(error),
            Err(error) => {
                let (reason, message) = classify(&error);
                self.reports.request_error(ErrorReport::new(reason, message).context(&context).target(Some(target)));
                self.mailbox.failed();
                return Ok(());
            }
        }
        if self.configured.get(target).is_some_and(|(original, previous)| *original == context && *previous == config) {
            debug!(target, "A config identical to the one this link has already taken; not handed over again");
            self.mailbox.configured_with_context(target, config.as_ref(), &context);
            return Ok(());
        }
        let timing = self.info.timing;
        // WAIT: device-op
        match op(handle, timing.operation, "configure", self.driver.configure_with_context(target, config.as_ref(), &context)).await {
            Ok(()) => {
                if self.mailbox.configured_with_context(target, config.as_ref(), &context) {
                    self.configured.insert(target.to_owned(), (context, config));
                }
                Ok(())
            }
            Err(OpError::Link(e)) => Err(e),
            Err(failure) => {
                self.mailbox.failed();
                let (reason, message) = classify(&failure);
                if reason == Reason::Rejected {
                    warn!(kind = "command_rejected", target, error = message, "The device rejected a target's configuration");
                }
                self.reports
                    .request_error(ErrorReport::new(reason, format!("configuration: {message}")).context(&context).target(Some(target)));
                Ok(())
            }
        }
    }

    /// A probe: proves every unproven write, or finds the link lost.
    async fn probe(&mut self, handle: &LinkHandle) -> Result<(), LinkError> {
        let timing = self.info.timing;
        // WAIT: device-op
        let probed = op(handle, timing.probe_deadline, "probe", self.driver.probe()).await;
        match probed {
            Err(OpError::Link(e)) => Err(e),
            // An answer, even an unusable one, was written after every unproven write. An
            // `Unsupported` one sent nothing, so it proves nothing — but a driver that cannot probe
            // leaves nothing better to wait for, and waiting would be a probe hot loop: its writes
            // are taken as proven, and the contract violation said once (review C11b).
            other => {
                if let Err(OpError::Unsupported(message)) = other {
                    self.unsupported_probe(&message);
                }
                self.proven();
                Ok(())
            }
        }
    }

    /// A probe answered `Unsupported`: for a driver with unacknowledged writes, which must prove
    /// them, a contract violation — ERROR `driver_contract_violation`, once per process.
    fn unsupported_probe(&mut self, message: &str) {
        if self.info.writes == Writes::Unacknowledged && !std::mem::replace(&mut self.unsupported_probe_said, true) {
            error!(
                kind = "driver_contract_violation",
                error = message,
                "A driver with unacknowledged writes cannot probe: its writes are taken as proven without proof"
            );
        }
    }

    /// When the next probe falls due, for an unacknowledged device: at once when something
    /// written waits for proof and nothing else waits, `BUSY_PROBE` after the oldest unproven write
    /// while work waits, else once the device has been quiet for the probe interval.
    fn probe_due(&self, last_heard: Instant) -> Option<Instant> {
        if self.info.writes != Writes::Unacknowledged {
            return None;
        }
        Some(match self.mailbox.unproven_since() {
            Some(_) if !self.mailbox.waiting() => Instant::now(),
            Some(since) => since + BUSY_PROBE.min(self.info.timing.probe_interval),
            None => last_heard + self.info.timing.probe_interval,
        })
    }

    /// `Up`: the mailbox, polls and probes, until the link is lost. A poll is due an interval after
    /// the last one ended, and one waiting request is served after each poll.
    async fn serve(&mut self, handle: &LinkHandle) -> LinkError {
        let timing = self.info.timing;
        let mut last_read = Instant::now();
        self.last_heard = Instant::now();
        let mailbox = self.mailbox.clone();
        loop {
            let poll_at = timing.poll.map(|p| last_read + p);
            let probe_at = self.probe_due(self.last_heard);
            let stable_at = self.outage.stable_at();
            // WAIT: worker-up
            let step = tokio::select! {
                biased;
                lost = handle.lost() => return lost,
                () = mailbox.policy_changed() => Step::PolicyChanged,
                () = sleep_until(stable_at) => Step::Stable,
                () = sleep_until(probe_at) => Step::Probe,
                () = sleep_until(poll_at) => Step::Poll,
                work = mailbox.take(), if !self.stopping() => Step::Work(work),
            };
            let outcome = match step {
                Step::PolicyChanged => {
                    self.retire_cached();
                    Ok(())
                }
                Step::Stable => {
                    self.outage.stable();
                    Ok(())
                }
                Step::Probe => self.probe(handle).await.map(|()| self.last_heard = Instant::now()),
                Step::Poll => {
                    let observation = self.reports.observation(&RequestContext::default());
                    // WAIT: device-op
                    let polled = match op(handle, timing.operation, "read_state", self.driver.read_state_with_context(Scope::All)).await {
                        Ok(states) => {
                            self.last_heard = Instant::now();
                            self.proven();
                            self.fold(states, &observation);
                            Ok(())
                        }
                        Err(OpError::Link(e)) => Err(e),
                        Err(other) => {
                            debug!(error = %other, "A poll's answer was unusable");
                            Ok(())
                        }
                    };
                    // The next poll is due an interval after this one ended, and the mailbox is
                    // served before it, whatever is due: a poll slower than its interval would
                    // otherwise be due at once, every time, and starve every write (review C4).
                    last_read = Instant::now();
                    // A poll that lost the link takes nothing off the mailbox: what waits there is
                    // the disconnect's to hold or refuse, and answer (review R4).
                    match polled {
                        Ok(()) => match (!self.stopping()).then(|| self.mailbox.try_take()).flatten() {
                            Some(work) => self.work(handle, work).await,
                            None => Ok(()),
                        },
                        Err(e) => Err(e),
                    }
                }
                Step::Work(work) => self.work(handle, work).await,
            };
            self.abandon(std::iter::empty());
            if let Err(e) = outcome {
                return e;
            }
        }
    }

    async fn work(&mut self, handle: &LinkHandle, work: Work) -> Result<(), LinkError> {
        let (context, operation) = match &work {
            Work::Answer { .. } => (None, "answer"),
            Work::Apply { values, .. } => (values.last().map(|value| &value.context), "apply_dispatch"),
            Work::Configure { context, .. } => (Some(context), "configure"),
            Work::Execute { context, call, .. } => (Some(context), call.command.as_str()),
            Work::Read { context, .. } => (Some(context), "read"),
            Work::Expired { context, .. } => (Some(context), "expired"),
            Work::ReadExpired { expired } => (expired.last().map(|value| &value.context), "read_expired"),
        };
        let span = context.map(|context| context.operation_span(handle.instance(), operation)).unwrap_or_else(Span::none);
        self.work_inner(handle, work).instrument(span).await
    }
    async fn work_inner(&mut self, handle: &LinkHandle, work: Work) -> Result<(), LinkError> {
        let timing = self.info.timing;
        match work {
            Work::Answer { target, authority, answered } => {
                let context = authority.context();
                if self.reports.model_authority(&target, &context).is_some() {
                    let scope = Scope::Target(target.clone());
                    // WAIT: device-op
                    let read =
                        op(handle, timing.operation, "answer read", self.driver.read_state_with_request_context(scope, &context)).await;
                    let states = match read {
                        Ok(states) => {
                            self.last_heard = Instant::now();
                            self.proven();
                            states
                        }
                        Err(OpError::Link(error)) => return Err(error),
                        Err(_) => Vec::new(),
                    };
                    self.reports.fold_answer(
                        &target,
                        states,
                        &context,
                        answered.iter().map(|(field, r)| (field.as_str(), r.request_id.as_str(), Some(&r.authority))),
                    );
                }
                self.mailbox.answered(&target);
                Ok(())
            }
            Work::Apply { target, values } => {
                let values = self.decide(handle, &target, values, &BTreeMap::new()).await?;
                self.write_values(handle, &target, values).await.map(drop)
            }
            Work::Configure { target, config, context } => self.configure(handle, &target, config, context).await,
            Work::Expired { target, call, reply, context } => {
                let message = "the command reached its expiry while it waited for the device; not executed";
                debug!(target = target.as_deref(), command = %call.command, "A command expired while it waited");
                report_refused(
                    &self.reports,
                    vec![Unanswered {
                        context,
                        ran: false,
                        target,
                        command: call.command,
                        momentary: true,
                        replies: reply.into_iter().collect(),
                    }],
                    message,
                );
                Ok(())
            }
            Work::Execute { target, call, reply, context } => {
                let result = match self.validate(handle, target.as_deref(), &context, RequestKind::Command(&call), true).await {
                    Err(error) => Err(error),
                    Ok(()) => {
                        // WAIT: device-op
                        let execution = self.driver.execute_with_context(target.as_deref(), &call, &context);
                        // WAIT: device-op
                        let committing = crate::completion::under_completion(self.mailbox.command_completion(), execution);
                        op(handle, timing.operation, "execute", committing).await
                    }
                };
                self.answer_once(target.as_deref(), &call.command, result, reply.into_iter().collect(), &context)
            }
            Work::ReadExpired { expired } => {
                report_refused(&self.reports, expired, READ_EXPIRED);
                Ok(())
            }
            Work::Read { key: ReadKey::Refresh(target), replies, expired, context, .. } => {
                report_refused(&self.reports, expired, READ_EXPIRED);
                let scope = target.clone().map_or(Scope::All, Scope::Target);
                let observation = self.reports.observation(&context);
                // WAIT: device-op
                let result = op(handle, timing.operation, "read_state", self.driver.read_state_with_request_context(scope, &observation))
                    .await
                    .map(|states| {
                        self.proven();
                        self.fold(states, &observation);
                        None
                    });
                // A failure goes to Error too, as every command's does (review C13).
                self.answer_once(target.as_deref(), "refresh", result, replies, &context)
            }
            Work::Read { key: ReadKey::Command { target, command }, call, replies, expired, context } => {
                report_refused(&self.reports, expired, READ_EXPIRED);
                let call = call.unwrap_or_else(|| crate::driver::CommandCall { command: command.clone(), params: PropertyMap::new() });
                let result = match self.validate(handle, target.as_deref(), &context, RequestKind::Command(&call), false).await {
                    Err(error) => Err(error),
                    Ok(()) => {
                        // WAIT: device-op
                        let execution = self.driver.execute_with_context(target.as_deref(), &call, &context);
                        op(handle, timing.operation, "execute", execution).await
                    }
                };
                self.answer_once(target.as_deref(), &command, result, replies, &context)
            }
        }
    }

    /// The outage conflict rule over a target's values (Store kit spec §4.5); returns what to
    /// apply, the rest out of the in-flight set and reported. A value not checked is applied as it
    /// is. The current values: for a target with assumed feedback, what the bridge believes — the
    /// model (review MINOR 7: a device that cannot be read gave nothing, and a replay was sent
    /// again); otherwise the proving read's, or — a target it did not give — a read of the target
    /// on its own (review M6). After that read's wait, what was retracted, replaced or expired
    /// meanwhile is dropped (review C8).
    async fn decide(
        &mut self,
        handle: &LinkHandle,
        target: &str,
        values: Vec<StateValue>,
        proving: &Observations,
    ) -> Result<Vec<StateValue>, LinkError> {
        let values = self.mailbox.revalidate(values);
        let Some(first) = values.first() else {
            return Ok(values);
        };
        let map = values.iter().map(|value| (value.property.clone(), value.value.clone())).collect();
        let context = batch_context(&first.context, &values);
        match self.validate(handle, Some(target), &context, RequestKind::Apply(&map), true).await {
            Ok(()) => {}
            Err(OpError::Link(error)) => return Err(error),
            Err(error) => {
                self.rejected_values(&values, &error);
                return Ok(Vec::new());
            }
        }
        if !values.iter().any(|v| v.check.any()) {
            return Ok(values);
        }
        let timing = self.info.timing;
        let assumed = self.mailbox.feedback(target, self.info.feedback) == Feedback::Assumed;
        let mut direct = Observations::new();
        let requested = first.context.clone();
        let matches = |(context, _): &&(RequestContext, BTreeSet<String>)| !self.reports.fenced() || context == &requested;
        let mut evidence = proving.get(target).filter(matches);
        if !assumed && evidence.is_none() {
            let context = values.first().map(|value| batch_context(&value.context, &values)).unwrap_or_default();
            let context = self.reports.observation(&context);
            // WAIT: device-op
            match op(
                handle,
                timing.operation,
                "read_state",
                self.driver.read_state_with_request_context(Scope::Target(target.to_owned()), &context),
            )
            .await
            {
                Ok(states) => {
                    self.proven();
                    direct = self.fold(states, &context);
                }
                Err(OpError::Link(e)) => return Err(e),
                Err(other) => debug!(target, error = %other, "The conflict read was unusable"),
            }
            evidence = direct.get(target).filter(matches);
        }
        // The table or driver phase may have changed while a read was awaited.
        let values = self.mailbox.revalidate(values);
        if let Some(first) = values.first() {
            let map = values.iter().map(|value| (value.property.clone(), value.value.clone())).collect();
            let context = batch_context(&first.context, &values);
            match self.validate(handle, Some(target), &context, RequestKind::Apply(&map), true).await {
                Ok(()) => {}
                Err(OpError::Link(error)) => return Err(error),
                Err(error) => {
                    self.rejected_values(&values, &error);
                    return Ok(Vec::new());
                }
            }
        }
        let befores = self.befores();
        let current_values = || {
            if assumed {
                self.reports.values_of(target)
            } else {
                evidence.and_then(|(context, fields)| self.reports.winning_values(target, context, fields))
            }
        };
        let mut current = current_values();
        let (values, decisions) = if let Some(equal) = self.driver.state_comparator() {
            if let Some(lost) = handle.loss() {
                return Err(lost);
            }
            // Keep retries under one watchdog and release the model lock before calling the driver.
            let deadline = tokio::time::Instant::now() + timing.operation;
            let mut values = values;
            let comparison = async {
                while tokio::time::Instant::now() < deadline {
                    let decisions: BTreeMap<_, _> = values
                        .iter()
                        .filter(|value| value.check.any())
                        .map(|value| {
                            let observed = current.as_ref().and_then(|fields| fields.get(&value.property));
                            let decision = resolve_by(value, observed, befores.of(value), |left, right| {
                                equal(&value.target, &value.property, left, right)
                            });
                            (value.property.clone(), decision)
                        })
                        .collect();
                    // All outcomes, including satisfaction, require live request ownership.
                    values = self.mailbox.revalidate(std::mem::take(&mut values));
                    let latest = current_values();
                    let changed = values.iter().filter(|value| value.check.any()).any(|value| {
                        let previous = current.as_ref().and_then(|fields| fields.get(&value.property));
                        let winning = latest.as_ref().and_then(|fields| fields.get(&value.property));
                        // JSON equality hides distinctions such as the sign of zero.
                        previous.map(Value::to_string) != winning.map(Value::to_string)
                    });
                    if !changed {
                        return Some(decisions);
                    }
                    current = latest;
                    // Let the operation timeout or link loss take effect if observations keep changing.
                    tokio::task::yield_now().await;
                }
                None
            };
            handle.set_deadline(Some(deadline.into_std()));
            // WAIT: device-op
            let result = tokio::select! {
                biased;
                done = tokio::time::timeout_at(deadline, crate::link::under_deadline(deadline.into_std(), comparison)) => Ok(done.ok().flatten()),
                lost = handle.lost() => Err(lost),
            };
            handle.set_deadline(None);
            match result? {
                Some(decisions) if tokio::time::Instant::now() < deadline => (values, Some(decisions)),
                _ => {
                    let (checked, live) = self.mailbox.claim_comparison_expired(values);
                    #[cfg(test)]
                    if let Some(retire) = tests::AFTER_COMPARISON_EXPIRY_REVALIDATION.with(|hook| hook.take()) {
                        retire();
                    }
                    for value in &checked {
                        self.reports.request_error(
                            ErrorReport::new(Reason::Superseded, "the device's state did not stabilize before the comparison deadline")
                                .context(&value.context)
                                .target(Some(&value.target))
                                .property(&value.property),
                        );
                    }
                    self.abandon(checked.iter());
                    (live, None)
                }
            }
        } else {
            (values, None)
        };
        let (mut apply, mut superseded, mut unknown, mut satisfied) = (Vec::new(), Vec::new(), Vec::new(), 0);
        for value in values {
            if !value.check.any() {
                // A live value, taken with a checked one: applied as it is (review MINOR 3).
                apply.push(value);
                continue;
            }
            let decision = match &decisions {
                Some(decisions) => decisions[&value.property],
                None => resolve(&value, current.as_ref().and_then(|c| c.get(&value.property)), befores.of(&value)),
            };
            match decision {
                Resolution::Apply => apply.push(value),
                Resolution::Satisfied => satisfied += 1,
                Resolution::Superseded => superseded.push(value),
                Resolution::Unknown => unknown.push(value),
            }
        }
        if satisfied > 0 {
            debug!(target, satisfied, "Checked requests the device already has");
        }
        self.mailbox.retain_in_flight(|v| apply.iter().any(|a| a.target == v.target && a.property == v.property));
        self.superseded(&superseded, false);
        self.superseded(&unknown, true);
        self.abandon(superseded.iter().chain(&unknown));
        Ok(apply)
    }

    /// The outcome of the command the worker took: answered if it is still the worker's to answer
    /// ([`Mailbox::command_done_then`]) — exactly one answer per command, queued in the same step
    /// that ends its flight, so a stop's flush cannot refuse what waits and take the reports
    /// between the two (re-gate 5 minor 4) — and a lost link returned either way.
    fn answer_once(
        &self,
        target: Option<&str>,
        command: &str,
        result: Result<Option<Value>, OpError>,
        replies: Vec<ReplyTo>,
        context: &RequestContext,
    ) -> Result<(), LinkError> {
        let mut result = Some(result);
        let mut outcome = None;
        let answered = self.mailbox.command_done_then(|| {
            if let Some(result) = result.take() {
                outcome = Some(self.answered(target, command, result, replies, true, context));
            }
        });
        if let (true, Some(outcome)) = (answered, outcome) {
            return outcome;
        }
        let Some(result) = result else {
            return Ok(());
        };
        debug!(target, command, "A command answered as cut off finished after all; not answered again");
        match result {
            Err(OpError::Link(e)) => Err(e),
            _ => Ok(()),
        }
    }

    /// A command's outcome: replied to, a failure reported on `Error` (`error_lane`), and a lost
    /// link returned.
    fn answered(
        &self,
        target: Option<&str>,
        command: &str,
        result: Result<Option<Value>, OpError>,
        replies: Vec<ReplyTo>,
        error_lane: bool,
        context: &RequestContext,
    ) -> Result<(), LinkError> {
        let (answer, lost) = match result {
            Ok(value) => (Answer::Done(value), None),
            Err(failure) => {
                let (reason, message) = match &failure {
                    OpError::Link(_) => (Reason::LinkLost, "the device link was lost while the command ran; it is not retried"),
                    other => classify(other),
                };
                if reason == Reason::Rejected {
                    warn!(kind = "command_rejected", target, command, error = message, "The device rejected a command");
                }
                if error_lane {
                    self.reports.request_error(ErrorReport::new(reason, message).context(context).target(target).command(command));
                }
                let answer = Answer::Failed { reason, error: message.to_owned() };
                let lost = match failure {
                    OpError::Link(e) => Some(e),
                    _ => None,
                };
                (answer, lost)
            }
        };
        for reply in replies {
            self.reports.event(Outbound {
                context: reply.context(context),
                topic: Some(reply.topic),
                payload: reply_payload(target, command, &answer),
                correlation: reply.correlation,
            });
        }
        match lost {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// The link is lost: its helpers cancelled, the driver told (bounded), what the device may not
    /// have taken held again, the momentary commands waiting refused, the outage episode advanced.
    async fn down(&mut self, ctx: LinkContext, error: LinkError) {
        drop(ctx);
        self.configured.clear();
        if std::mem::take(&mut self.recovered) {
            let (values, policy) = self.reports.snapshot_with_policy();
            self.before = Some((Instant::now(), values));
            self.before_policy = policy;
        }
        // Watched like an operation: a disconnect that blocks the thread is a dead worker too. Its
        // blocking calls are held to its bound, as an operation's.
        let deadline = Instant::now() + self.info.timing.operation;
        self.clock.set(Some(deadline));
        // WAIT: device-disconnect, device-disconnect
        let _ = tokio::time::timeout_at(deadline.into(), crate::link::under_deadline(deadline, self.driver.disconnect())).await;
        self.clock.set(None);
        let unanswered = self.mailbox.disconnected();
        report_disconnect(&self.reports, unanswered, LINK_LOST_BEFORE);
        self.reports.status(LinkStatus::Unreachable);
        self.outage.failed(&error);
    }
}

/// What a disconnect refuses: a command the device never took.
pub(crate) const LINK_LOST_BEFORE: &str = "the device link was lost before it ran";

/// What a command the worker was running, and was cut off from answering, is told.
const CUT_OFF: &str = "the command was cut off while it ran: the device may or may not have done it";

/// What a read's caller past its deadline is told.
const READ_EXPIRED: &str = "the command reached its expiry while it waited for the device; not executed";

/// Submit the entire disconnect outcome before the caller seals or flushes output.
pub(crate) fn report_disconnect(reports: &Reports, outcome: crate::mailbox::DisconnectOutcome, message: &str) {
    let (mut errors, replies) = refusals(outcome.unanswered, message);
    errors.extend(outcome.displaced);
    reports.refused(errors, replies);
}

/// What a disconnect refused, or what expired: each command on `Error`, and every reply waited for.
pub(crate) fn report_refused(reports: &Reports, unanswered: Vec<Unanswered>, message: &str) {
    let (errors, replies) = refusals(unanswered, message);
    reports.refused(errors, replies);
}

/// The same, as the messages themselves — for the stop's flush, which publishes them directly
/// rather than through the reports' capped queues: one command executing and 64 waiting are 65
/// refusals, and the queues would drop the oldest (Codex final gate 2).
pub(crate) fn refusals(unanswered: Vec<Unanswered>, message: &str) -> (Vec<ErrorReport>, Vec<Outbound>) {
    let (mut errors, mut replies) = (Vec::new(), Vec::new());
    for u in unanswered {
        // One the worker was running was cut off, not refused before it ran (re-gate 3 S3).
        let message = if u.ran { CUT_OFF } else { message };
        // A read refused is a failure too: on Error, as every command's (review C13).
        errors.push(ErrorReport::new(Reason::Refused, message).context(&u.context).target(u.target.as_deref()).command(&u.command));
        let answer = Answer::Failed { reason: Reason::Refused, error: message.to_owned() };
        for reply in u.replies {
            replies.push(Outbound {
                context: reply.context(&u.context),
                topic: Some(reply.topic),
                payload: reply_payload(u.target.as_deref(), &u.command, &answer),
                correlation: reply.correlation,
            });
        }
    }
    (errors, replies)
}

/// A connect's error as the link's.
fn link_error(e: OpError) -> LinkError {
    match e {
        OpError::Link(e) => e,
        other => LinkError::new(other.to_string()),
    }
}

/// A request's failure: its `Error` reason and message.
fn classify(failure: &OpError) -> (Reason, &str) {
    match failure {
        OpError::Rejected(m) => (Reason::Rejected, m),
        OpError::Unusable(m) => (Reason::Unusable, m),
        OpError::Unsupported(m) => (Reason::Unsupported, m),
        OpError::Link(e) => (Reason::LinkLost, e.reason()),
        // A partial outcome means something only for `apply`; elsewhere it is a refusal.
        OpError::Partial(failures) => (Reason::Rejected, failures.first().map_or("a partial outcome", |f| f.error.as_str())),
    }
}

/// How the worker thread ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkerEnd {
    /// Asked to stop.
    Stopped,
    /// A panic (the driver's, or the runtime's), or its runtime could not be built.
    Died(String),
}

/// Start the worker on a thread of its own with a single-threaded runtime, until `stop` turns
/// true: then the driver is disconnected (within [`DISCONNECT_BOUND`]) and the thread ends. Its
/// end is sent on the returned channel — also a panic's.
pub(crate) fn spawn<D: DeviceDriver>(
    worker: Worker<D>,
    mut stop: watch::Receiver<bool>,
    span: Span,
) -> std::io::Result<oneshot::Receiver<WorkerEnd>> {
    let (tx, rx) = oneshot::channel();
    let clock = worker.clock();
    std::thread::Builder::new().name("bridge-worker".into()).spawn(move || {
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| format!("its runtime: {e}"))?;
            let mut worker = worker;
            // Helpers run here too, on this runtime's local set: they need not be `Send`.
            let local = tokio::task::LocalSet::new();
            // WAIT: worker-thread
            local.block_on(
                &runtime,
                async {
                    // The heartbeat the watchdog reads: a blocked thread stops it (re-gate R1).
                    tokio::task::spawn_local(heartbeat(clock));
                    // The stop first: once it is asked, nothing more is started (re-gate 4 minor 1).
                    worker.stopping = Some(stop.clone());
                    // WAIT: worker-stop
                    tokio::select! {
                        biased;
                        _ = stop.wait_for(|stop| *stop) => {}
                        () = worker.run() => {}
                    }
                    // WAIT: device-disconnect
                    let _ = tokio::time::timeout(DISCONNECT_BOUND, worker.driver.disconnect()).await;
                }
                .instrument(span),
            );
            runtime.shutdown_timeout(Duration::from_millis(200));
            Ok::<(), String>(())
        }));
        let end = match ran {
            Ok(Ok(())) => WorkerEnd::Stopped,
            Ok(Err(e)) => WorkerEnd::Died(e),
            Err(panic) => WorkerEnd::Died(panic_message(&panic)),
        };
        let _ = tx.send(end);
    })?;
    Ok(rx)
}

/// How often the worker's runtime says it runs.
pub(crate) const HEARTBEAT_TICK: Duration = Duration::from_millis(250);

/// The worker runtime's heartbeat, until the runtime ends: a ticker on the worker's own thread, so
/// any block of the thread — a helper's synchronous read, a driver's sleep — stops it.
pub(crate) async fn heartbeat(clock: Arc<OpClock>) {
    loop {
        clock.beat();
        tokio::time::sleep(HEARTBEAT_TICK).await;
    }
}

/// A panic's payload, as text.
fn panic_message(panic: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        format!("panicked: {s}")
    } else if let Some(s) = panic.downcast_ref::<String>() {
        format!("panicked: {s}")
    } else {
        "panicked".to_owned()
    }
}

#[cfg(test)]
mod tests;
