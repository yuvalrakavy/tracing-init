//! The device's mailbox (the owner's device-down policy, 2026-10-02; lifted from mqtt_ac's
//! `mailbox.rs`, mqtt_lutron's `hwi_mailbox.rs` and mqtt_ynca's connection mailbox).
//!
//! The MQTT session posts here and never waits; only the device worker takes, and only while the
//! device is connected. A bounded queue in its place parked the session once it was full while the
//! device was down — and the session is what reads the broker's CONNACK, so a broker blip during a
//! device outage left the bridge deaf (no-hang 3b, review B3).
//!
//! Each request is one of four kinds:
//! - **State** (a property's requested value), keyed by (target, property). A post replaces a
//!   waiting value with the same key and moves it to the back, so the device receives the latest
//!   value per key, in the order the values were last set. Held while the device is down, until
//!   the request's deadline (its MQTT message expiry): a value past it is dropped, never applied.
//!   The worker takes a target's waiting values together, for one atomic `apply`.
//! - **Config** (a target's setup), the latest per target; held while the device is down. A
//!   target's setup comes before its values: every held config is taken before any held value,
//!   and while up a waiting config of a target is taken before that target's values (review M4).
//!   Its `feedback` override takes effect once `configure` has taken it.
//! - **Momentary** (a command that acts once): queued in order while the device is connected, at
//!   most [`MOMENTARY_CAP`] (past it, refused); refused at once while it is down — by the time it
//!   is back the command would mean nothing — and refused if the device drops before taking it.
//!   One still waiting at its expiry is handed over as expired, to be reported, never executed.
//! - **Read** (`refresh`, or a read-class command): coalesced per key and moved to the back;
//!   dropped while the device is down — its return reads everything anyway.
//!
//! **Held state and its conflict check.** A value posted while the device is down, a value the
//! broker replayed as retained (made while the bridge was not listening), and a value held again
//! are *checked*: before it is applied the worker reads the device and the outage conflict rule
//! decides it (Store kit spec §4.5). Each value says why ([`Check`]): the rule's "before" values
//! depend on it, and a live value taken together with a checked one is not checked for its
//! company (review MINOR 3). Held values are taken first when the device is back, one target at
//! a time ([`Mailbox::take_held`]), and stay in the mailbox until then — so a value set meanwhile
//! replaces its held one, which is never applied (mqtt_ac re-review C3).
//!
//! **Unproven writes** (`Writes::Unacknowledged`): an applied value is kept until a later
//! successful probe or read proves the device took it ([`Mailbox::proven`]) — by order, never by
//! time: the worker calls the driver one operation at a time, so any read that succeeds after the
//! `apply` returned was answered after the device had the value (mqtt_ynca, 3b round 3). A value
//! written into a link that dies before that is held again at the disconnect, unless a newer value
//! waits (mqtt_lutron, F5).
//!
//! A target-level Desired applies its fields together and earns one Answer when its target is quiet.
//! An Answer stays at its queue position until served or the device disconnects.
//!
//! Nothing waits under the lock and nothing is logged under it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use lock_order::sync::Mutex;
use serde_json::Value;
use tokio::sync::Notify;
use tracing::{debug, info};

use crate::driver::{CommandCall, Feedback};
use crate::generations::{AuthorityLease, RequestContext, TargetGenerations};
use crate::replies::ReplyTo;
use crate::wire::{Conflict, ErrorReport, Reason};

/// Momentary commands that may wait for a connected device; past it, one is refused.
pub const MOMENTARY_CAP: usize = 64;

/// How long the property copies of a target-level write are expected after it: a copy arriving
/// later is a request of its own.
pub const COPY_WINDOW: Duration = Duration::from_secs(60);

#[cfg(test)]
type AdmissionHook = Option<Box<dyn FnMut()>>;
#[cfg(test)]
thread_local! {
    // A test-only scheduling seam immediately after the authority check.
    // It is absent from production; tests can pause here across a table swap.
    static AFTER_GENERATION_CHECK: std::cell::RefCell<AdmissionHook> = const { std::cell::RefCell::new(None) };
}

/// A property's requested value.
#[derive(Debug, Clone, PartialEq)]
pub struct StateValue {
    /// The original packet's mapping generation, never refreshed while queued.
    pub context: RequestContext,
    /// The target the value is for.
    pub target: String,
    /// The property.
    pub property: String,
    /// The requested value.
    pub value: Value,
    /// When it is dropped if not yet applied.
    pub deadline: Option<Instant>,
    /// The policy for the outage conflict rule: what to do if the device changed meanwhile.
    pub conflict: Conflict,
    /// Why the outage conflict rule decides it, if it does; the mailbox sets it when the value is
    /// posted, and when it is held again.
    pub check: Check,
    /// For a value the broker replayed: its "before" value, captured when it arrived — or, for a
    /// replay of a value already replayed, the one captured then — and kept through reads,
    /// re-holds and later disconnects (re-gate R2, R12).
    pub basis: Option<Basis>,
    /// A write the device had not proven taken, held again when the link was lost: a retraction —
    /// the Store confirming the assumed `State` it published — does not drop it, nor settle its
    /// assumption; it stays until a probe or read proves it, or a newer request replaces it
    /// (Codex final gate 5: the re-hold made it an ordinary waiting value, and a delayed
    /// confirmation deleted it).
    pub reheld: bool,
}

/// A replayed value's "before" basis: the bridge's knowledge of the key when it stopped listening
/// to the broker before the value's first replay — the read-back in the process's first session.
#[derive(Debug, Clone, PartialEq)]
pub struct Basis {
    /// As of when.
    pub at: Instant,
    /// The key's value then; `None`, none.
    pub before: Option<Value>,
}

/// Why a value is checked by the outage conflict rule — which decides its "before" values (Store
/// kit spec §4.5). Neither: a live request to a connected device, applied as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Check {
    /// The broker replayed it as retained: made while the bridge was not listening. Its "before"
    /// values are what the bridge knew when it stopped listening.
    pub replayed: bool,
    /// Posted, or held again, while the device was down. Its "before" values are what the bridge
    /// knew of the device when its outage began.
    pub held: bool,
}

impl Check {
    /// Whether the conflict rule decides the value at all.
    pub fn any(self) -> bool {
        self.replayed || self.held
    }
}

impl StateValue {
    fn same_key(&self, other: &StateValue) -> bool {
        self.target == other.target && self.property == other.property
    }

    fn is_key(&self, target: &str, property: &str) -> bool {
        self.target == target && self.property == property
    }

    fn terminal(&self, reason: Reason, message: &str) -> ErrorReport {
        ErrorReport::new(reason, message).context(&self.context).target(Some(&self.target)).property(&self.property)
    }

    fn displaced_by(&self, newer: &Self) -> Option<ErrorReport> {
        if self.context.request_id().is_some() && self.context.request_id() == newer.context.request_id() {
            None
        } else {
            Some(self.terminal(Reason::Superseded, "a newer request replaced this value"))
        }
    }

    fn expired(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|d| now >= d)
    }
}

/// What a read coalesces by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReadKey {
    /// `refresh`: one target, or (`None`) all.
    Refresh(Option<String>),
    /// A read-class command.
    Command {
        /// The command's target, or `None` for one that names none.
        target: Option<String>,
        /// The command's name.
        command: String,
    },
}

impl ReadKey {
    /// The target and the command it reads for.
    fn names(&self) -> (Option<String>, String) {
        match self {
            ReadKey::Refresh(target) => (target.clone(), "refresh".to_owned()),
            ReadKey::Command { target, command } => (target.clone(), command.clone()),
        }
    }
}

/// Verified at fold against the authority captured at request admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwedRequest {
    pub(crate) request_id: String,
    seq: u64,
    pub(crate) authority: AuthorityLease,
}

type AnsweredFields = BTreeMap<String, OwedRequest>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingAnswer {
    target: String,
    authority: AuthorityLease,
    answered: AnsweredFields,
}

#[derive(Debug, Clone)]
enum Entry {
    Answer(PendingAnswer),
    State { value: StateValue, held: bool },
    Config { target: String, config: Option<Value>, context: RequestContext, held: bool },
    Momentary { target: Option<String>, call: CommandCall, reply: Option<ReplyTo>, deadline: Option<Instant>, context: RequestContext },
    Read { key: ReadKey, call: Option<CommandCall>, callers: Vec<Caller>, context: RequestContext },
}

/// One caller of a coalesced read: its response topic, if it named one, and its deadline.
#[derive(Debug, Clone)]
struct Caller {
    reply: Option<ReplyTo>,
    deadline: Option<Instant>,
    context: RequestContext,
}

impl Entry {
    fn target(&self) -> Option<&str> {
        match self {
            Entry::Answer(answer) => Some(&answer.target),
            Entry::State { value, .. } => Some(&value.target),
            Entry::Config { target, .. } => Some(target),
            Entry::Momentary { target, .. } => target.as_deref(),
            Entry::Read { key: ReadKey::Refresh(target), .. } | Entry::Read { key: ReadKey::Command { target, .. }, .. } => {
                target.as_deref()
            }
        }
    }
}

/// What the worker takes.
#[derive(Debug, Clone, PartialEq)]
pub enum Work {
    /// Read and reassert the current model after a group of target-level writes.
    Answer {
        /// Target that became quiet.
        target: String,
        /// Original authority with the observation lease captured at dispatch.
        authority: AuthorityLease,
        /// Opted-in fields whose request identities need a fresh sample.
        answered: BTreeMap<String, OwedRequest>,
    },
    /// One target's waiting values, for one `apply`; those whose [`Check`] says so are decided by
    /// the conflict rule first, each on its own.
    Apply {
        /// The target.
        target: String,
        /// Its waiting values, the latest per property, in the order last set.
        values: Vec<StateValue>,
    },
    /// A target's setup (or, `None`, its retraction), for `configure`.
    Configure {
        /// The target.
        target: String,
        /// The original configuration request's context.
        context: RequestContext,
        /// The config, or `None` for a retraction.
        config: Option<Value>,
    },
    /// A momentary command, for `execute`.
    Execute {
        /// The command's original packet context.
        context: RequestContext,
        /// The command's target, if it names one.
        target: Option<String>,
        /// The command and its parameters.
        call: CommandCall,
        /// Where its answer goes, if it named a response topic.
        reply: Option<ReplyTo>,
    },
    /// A read for its callers still within their deadline; those past it, refused (review R9).
    Read {
        /// The context shared by these coalesced callers.
        context: RequestContext,
        /// What the read is for.
        key: ReadKey,
        /// The command to run, for a read-class command; `None` for `refresh`.
        call: Option<CommandCall>,
        /// The response topic of each caller still within its deadline.
        replies: Vec<ReplyTo>,
        /// Callers past their deadline: refused, not run.
        expired: Vec<Unanswered>,
    },
    /// A read whose every caller reached its expiry while it waited: not run, every caller refused.
    ReadExpired {
        /// Every caller of the read, refused.
        expired: Vec<Unanswered>,
    },
    /// A momentary command that reached its expiry while it waited: not executed, but reported
    /// and answered (review MINOR 4, C13).
    Expired {
        /// The original expired command's context.
        context: RequestContext,
        /// The command's target, if it names one.
        target: Option<String>,
        /// The command and its parameters.
        call: CommandCall,
        /// Where its answer goes, if it named a response topic.
        reply: Option<ReplyTo>,
    },
}

/// How the outage conflict rule decides a checked value (Store kit spec §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// Apply the requested value.
    Apply,
    /// The device already has it: nothing to write.
    Satisfied,
    /// A change at the device won.
    Superseded,
    /// The device's current value is unknown, and the change at the device wins
    /// (`DeviceWins`): not applied on a guess — reported superseded, saying why (review M6).
    Unknown,
}

/// A held target's values, in flight until [`Mailbox::applied`] or [`Mailbox::failed`]; the
/// worker decides them.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldValues {
    /// The target.
    pub target: String,
    /// Its held values, to be decided and applied together.
    pub values: Vec<StateValue>,
}

/// What the worker takes during the catch-up.
#[derive(Debug, Clone, PartialEq)]
pub enum Held {
    /// Values held while the device was down (or replayed, or held again).
    Values(HeldValues),
    /// A config held while the device was down; `None` is a retraction.
    Config {
        /// The target.
        target: String,
        /// The original configuration request's context.
        context: RequestContext,
        /// The config, or `None` for a retraction.
        config: Option<Value>,
    },
}

/// What became of a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    /// Waiting for the connected device.
    Queued,
    /// A state value or config while the device is down: held for its return.
    Held,
    /// A read while the device is down.
    Dropped,
    /// A property copy of a target-level write, or a value already waiting.
    Skipped,
    /// A momentary command that will not be executed. The poster reports it on `Error`.
    Refused(Refusal),
}

/// Why a momentary command was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The device is not connected.
    DeviceDown,
    /// [`MOMENTARY_CAP`] commands are already waiting.
    QueueFull,
    /// The configured accounted request-mailbox byte limit would be exceeded.
    ByteLimit,
    /// The request does not carry the current physical mapping generation.
    StaleGeneration,
}

impl Refusal {
    /// The text reported on `Error` and in the reply.
    pub fn as_str(self) -> &'static str {
        match self {
            Refusal::DeviceDown => "the device is not connected",
            Refusal::QueueFull => "64 momentary commands are already waiting for the device",
            Refusal::ByteLimit => "the request would exceed the configured mailbox byte budget",
            Refusal::StaleGeneration => "the request generation is absent, retired or unknown; refresh the complete inventory",
        }
    }
}

/// A request the disconnect refused: a momentary command waiting, or a read whose answer someone
/// waits for.
#[derive(Debug, Clone, PartialEq)]
pub struct Unanswered {
    /// The original callers' context, including after disconnect or expiry.
    pub context: RequestContext,
    /// The command's target, if it names one.
    pub target: Option<String>,
    /// The command's name (`refresh` for a refresh).
    pub command: String,
    /// `true` for a momentary command (reported on `Error`); a read is only answered.
    pub momentary: bool,
    /// The response topic of each caller waiting for the answer.
    pub replies: Vec<ReplyTo>,
    /// The worker had taken it and was running it when it was cut off.
    pub ran: bool,
}

#[derive(Debug, Default, Clone)]
struct Inner {
    answered_fields: BTreeSet<String>,
    owed: BTreeMap<String, AuthorityLease>,
    owed_requests: BTreeMap<String, AnsweredFields>,
    owed_seq: u64,
    answering: Option<PendingAnswer>,
    terminal_errors: Vec<ErrorReport>,
    account_requests: bool,
    connected: bool,
    pending: VecDeque<Entry>,
    momentary: usize,
    /// State values the worker took and has not finished.
    in_flight: Vec<StateValue>,
    in_flight_config: Option<(String, Option<Value>, RequestContext)>,
    /// Values applied to a `Writes::Unacknowledged` device and not proven yet, in the order last
    /// written, each with when its key's oldest unproven write was made: a newer value of a key
    /// replaces its older one, and keeps the older one's proof deadline.
    unproven: Vec<(StateValue, Instant)>,
    /// The property copies a target-level write expects: the value, and until when.
    copies: HashMap<(String, String), (Value, Instant, RequestContext)>,
    /// Targets whose `Config` overrides the driver's feedback mode.
    feedback: HashMap<String, (Feedback, RequestContext)>,
    /// Momentary commands refused during this outage, for its recovery line.
    refused: u32,
    refusal_logged: bool,
    full_logged: bool,
    /// Held values dropped at their deadline, for the recovery line.
    expired: u32,
    /// The basis each retained request was first replayed with, by key: a replay of the same value
    /// later — the Store has not retracted it yet — is decided against it again, not against a
    /// later snapshot that holds the change at the device (re-gate R12). Dropped when the Store
    /// retracts the key or writes it live, or a replay of another value replaces it.
    bases: HashMap<(String, String), (Value, Basis, RequestContext)>,
    /// The command the worker took and has not answered: refused at a stop or a watchdog's end,
    /// which cancel it mid-operation (re-gate 3 S3).
    in_flight_command: Option<Unanswered>,
    in_flight_command_bytes: usize,
    command_completion: Option<crate::CommandCompletion>,
    /// Writes held again before proof that reached their deadline unapplied, in the worker's takes:
    /// their assumptions are withdrawn by the worker ([`take_abandoned`](Mailbox::take_abandoned)).
    /// One a post replaces is withdrawn by the post itself.
    abandoned: Vec<(String, String, RequestContext)>,
}

impl Inner {
    fn queue_answers(&mut self) -> bool {
        if !self.connected || self.owed.is_empty() {
            return false;
        }
        let busy: HashSet<&str> = self
            .pending
            .iter()
            .filter_map(|entry| match entry {
                Entry::State { value, .. } => Some(value.target.as_str()),
                _ => None,
            })
            .chain(self.in_flight.iter().map(|v| v.target.as_str()))
            .chain(self.unproven.iter().map(|(v, _)| v.target.as_str()))
            .collect();
        let mut answers = Vec::new();
        self.owed.retain(|target, authority| {
            if busy.contains(target.as_str()) {
                return true;
            }
            answers.push(Entry::Answer(PendingAnswer {
                target: target.clone(),
                authority: authority.clone(),
                answered: self.owed_requests.remove(target).unwrap_or_default(),
            }));
            false
        });
        debug_assert!(self.owed.keys().all(|target| busy.contains(target.as_str())));
        let queued = !answers.is_empty();
        self.pending.extend(answers);
        queued
    }

    // Restore newest obligations first. Admission sequence orders opaque IDs.
    fn restore_answer(&mut self, answer: PendingAnswer) {
        self.owed.entry(answer.target.clone()).or_insert(answer.authority);
        if answer.answered.is_empty() {
            return;
        }
        let fields = self.owed_requests.entry(answer.target).or_default();
        for (field, request) in answer.answered {
            if fields.get(&field).map_or(true, |existing| existing.seq < request.seq) {
                fields.insert(field, request);
            }
        }
    }

    /// Replace a waiting value with the same key, and put this one at the back.
    fn replace_state(&mut self, value: StateValue, held: bool) {
        self.pending.retain(|e| {
            if let Entry::State { value: old, .. } = e {
                if old.same_key(&value) {
                    self.terminal_errors.extend(old.displaced_by(&value));
                    return false;
                }
            }
            true
        });
        self.pending.push_back(Entry::State { value, held });
    }

    fn waits_for(&self, value: &StateValue) -> bool {
        self.pending.iter().any(|e| matches!(e, Entry::State { value: v, .. } if v.same_key(value)))
    }

    /// Note a refusal; `true` when it is the first of its episode — the outage, or the full queue.
    fn refuse(&mut self, why: Refusal) -> bool {
        match why {
            Refusal::DeviceDown => {
                self.refused += 1;
                !std::mem::replace(&mut self.refusal_logged, true)
            }
            Refusal::QueueFull => !std::mem::replace(&mut self.full_logged, true),
            Refusal::StaleGeneration | Refusal::ByteLimit => false,
        }
    }

    /// Remove and return the group of State entries for the target of the entry at `first`: that
    /// one, and every later one for the same target with the same `held`, up to the first entry for
    /// that target that is not a state value (a command or a config keeps its place after them).
    fn take_group(&mut self, first: usize) -> (String, Vec<StateValue>) {
        let (target, held, context) = match &self.pending[first] {
            Entry::State { value, held, .. } => (value.target.clone(), *held, value.context.clone()),
            _ => unreachable!("take_group starts at a state value"),
        };
        let mut indices = Vec::new();
        for (i, entry) in self.pending.iter().enumerate().skip(first) {
            match entry {
                Entry::State { value, held: h, .. } if value.target == target && value.context == context && *h == held => indices.push(i),
                other if other.target() == Some(target.as_str()) => break,
                _ => {}
            }
        }
        let mut values = Vec::new();
        for i in indices.into_iter().rev() {
            if let Some(Entry::State { value, .. }) = self.pending.remove(i) {
                values.push(value);
            }
        }
        values.reverse();
        (target, values)
    }

    /// Drop the values past their deadline, counting them.
    fn drop_expired(&mut self, values: &mut Vec<StateValue>, now: Instant) -> usize {
        let before = values.len();
        let abandoned: Vec<(String, String, RequestContext)> = values
            .iter()
            .filter(|v| v.reheld && v.expired(now))
            .map(|v| (v.target.clone(), v.property.clone(), v.context.clone()))
            .collect();
        self.abandoned.extend(abandoned);
        values.retain(|v| {
            if v.expired(now) {
                self.terminal_errors.push(v.terminal(Reason::Refused, "request expired before apply"));
                false
            } else {
                true
            }
        });
        let dropped = before - values.len();
        self.expired += dropped as u32;
        dropped
    }
}

/// The first refusal of an episode is an INFO, the rest DEBUG; the recovery INFO counts them.
/// Called with the mailbox's lock released.
fn log_refusal(command: &str, target: Option<&str>, why: Refusal, first: bool) {
    if first {
        info!(kind = "command_refused", command, target, reason = why.as_str(), "Command refused");
    } else {
        debug!(kind = "command_refused", command, target, reason = why.as_str(), "Command refused");
    }
}

/// Terminal command replies and displaced values collected in a single disconnect.
#[derive(Debug, Default)]
pub struct DisconnectOutcome {
    /// Reads and commands to refuse, including their original reply destinations.
    pub unanswered: Vec<Unanswered>,
    /// Errors for values that could not be held again.
    pub displaced: Vec<ErrorReport>,
}

/// See the module documentation.
#[derive(Debug)]
pub struct Mailbox {
    byte_limit: Option<usize>,
    reports: OnceLock<Weak<crate::reports::Reports>>,
    inner: Mutex<Inner>,
    posted: Notify,
    policy_changed: Notify,
}

// Every mutation (including rejection, expiry and session-side retraction) passes
// through this boundary. Publish and wake only after releasing the mailbox lock.
struct Guard<'a> {
    inner: Option<lock_order::sync::MutexGuard<'a, Inner>>,
    mailbox: &'a Mailbox,
}
impl std::ops::Deref for Guard<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        self.inner.as_deref().expect("live guard")
    }
}
impl std::ops::DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        self.inner.as_deref_mut().expect("live guard")
    }
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let queued = self.queue_answers();
        let errors = std::mem::take(&mut self.terminal_errors);
        drop(self.inner.take());
        if queued {
            self.mailbox.posted.notify_one();
        }
        if !errors.is_empty() {
            if let Some(reports) = self.mailbox.reports.get().and_then(Weak::upgrade) {
                reports.refused(errors, Vec::new());
            }
        }
    }
}

impl Mailbox {
    /// A mailbox for a device not connected yet: until the worker's first connect, state is held
    /// for it, momentary commands refused and reads dropped, as in any outage (mqtt_ac re-review
    /// C10: started as connected, a momentary command posted before the first connect was queued
    /// and applied whenever that connect came).
    pub fn new() -> Arc<Mailbox> {
        Self::with_byte_limit(None)
    }
    pub(crate) fn with_byte_limit(bytes: Option<usize>) -> Arc<Mailbox> {
        Arc::new(Mailbox {
            byte_limit: bytes,
            reports: OnceLock::new(),
            inner: Mutex::new("mailbox-lock", Inner { account_requests: bytes.is_some(), ..Default::default() }),
            posted: Notify::new(),
            policy_changed: Notify::new(),
        })
    }

    pub(crate) fn bind_reports(self: &Arc<Self>, reports: &Arc<crate::reports::Reports>) {
        assert!(self.reports.set(Arc::downgrade(reports)).is_ok(), "mailbox reports bound twice");
        reports.bind_mailbox(self);
    }

    pub(crate) fn install_observer(&self, reports: &crate::reports::Reports, observer: Option<Box<dyn crate::AnswerObserver>>) {
        let mut inner = self.locked();
        inner.answered_fields = observer.iter().flat_map(|o| o.answered_fields().iter().map(|f| (*f).to_owned())).collect();
        // A failed start can retry with a newly constructed driver on this mailbox.
        inner.owed_requests.clear();
        reports.install_observer(observer);
    }

    // Called only with the mailbox lock held. Replacement must take that lock
    // before Reports too, so authority cannot change between this check and post.
    fn context_is_current(&self, target: Option<&str>, context: &RequestContext) -> bool {
        let current = match self.reports.get() {
            None => true,
            Some(reports) => reports.upgrade().is_some_and(|reports| reports.context_is_current(target, context)),
        };
        #[cfg(test)]
        if current {
            AFTER_GENERATION_CHECK.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook();
                }
            });
        }
        current
    }

    fn fenced(&self) -> bool {
        self.reports.get().is_some_and(|reports| reports.upgrade().map_or(true, |reports| reports.fenced()))
    }

    /// Atomic table replacement and exact-old retirement. Mailbox precedes
    /// Reports in the lock order, the same order as request admission.
    pub(crate) fn replace_generations(
        &self,
        reports: &crate::reports::Reports,
        expected: &TargetGenerations,
        next: TargetGenerations,
        completion: Option<&crate::CommandCompletion>,
    ) -> Result<Vec<Unanswered>, String> {
        self.replace_authority(completion, || reports.retire_generations(expected, next), |_| {})
    }

    pub(crate) fn replace_recovery(
        &self,
        reports: &crate::reports::Reports,
        image: &crate::RecoveryImage,
        completion: Option<&crate::CommandCompletion>,
    ) -> Result<Vec<Unanswered>, String> {
        self.replace_authority(
            completion,
            || reports.replace_recovery(image),
            |inner| {
                for (target, config) in &image.configurations {
                    if let Some(feedback) = config.get("feedback").and_then(Value::as_str).and_then(Feedback::parse) {
                        let context = RequestContext::new(&image.generations.targets[target]).expect("validated recovery setup generation");
                        inner.feedback.insert(target.clone(), (feedback, context));
                    }
                }
            },
        )
    }

    fn replace_authority(
        &self,
        completion: Option<&crate::CommandCompletion>,
        retire: impl FnOnce() -> Result<crate::generations::RetiredGenerations, String>,
        seed: impl FnOnce(&mut Inner),
    ) -> Result<Vec<Unanswered>, String> {
        let mut unanswered = Vec::new();
        {
            let mut inner = self.locked();
            let preserve = if let Some(completion) = completion {
                if !inner.command_completion.as_ref().is_some_and(|active| active.same(completion))
                    || !inner.in_flight_command.as_ref().is_some_and(|command| command.momentary)
                {
                    return Err("the committing command is no longer active or its capability was used".into());
                }
                true
            } else {
                false
            };
            let retired = retire()?;
            if preserve {
                inner.command_completion = None;
            }
            let mut errors = Vec::new();
            let mut keep_value = |value: &StateValue| {
                let retired = retired.contains(Some(&value.target), &value.context);
                if retired {
                    errors.push(value.terminal(Reason::Refused, "the request mapping was retired"));
                }
                !retired
            };
            inner.owed.retain(|target, authority| !retired.contains(Some(target), &authority.context()));
            inner.owed_requests.retain(|target, fields| {
                fields.retain(|_, request| !retired.contains(Some(target), &request.authority.context()));
                !fields.is_empty()
            });
            inner.pending.retain_mut(|entry| match entry {
                Entry::Answer(answer) => !retired.contains(Some(&answer.target), &answer.authority.context()),
                Entry::State { value, .. } => keep_value(value),
                Entry::Config { target, context, .. } => !retired.contains(Some(target), context),
                Entry::Momentary { target, call, reply, context, .. } if retired.contains(target.as_deref(), context) => {
                    unanswered.push(Unanswered {
                        context: context.clone(),
                        ran: false,
                        target: target.clone(),
                        command: call.command.clone(),
                        momentary: true,
                        replies: reply.take().into_iter().collect(),
                    });
                    false
                }
                Entry::Read { key, callers, context, .. } if retired.contains(key.names().0.as_deref(), context) => {
                    let (target, command) = key.names();
                    unanswered.push(Unanswered {
                        context: context.clone(),
                        ran: false,
                        target,
                        command,
                        momentary: false,
                        replies: callers.drain(..).filter_map(|caller| caller.reply).collect(),
                    });
                    false
                }
                _ => true,
            });
            inner.momentary = inner.pending.iter().filter(|entry| matches!(entry, Entry::Momentary { .. })).count();
            inner.in_flight.retain(&mut keep_value);
            inner.unproven.retain(|(value, _)| keep_value(value));
            inner.terminal_errors.extend(errors);
            if inner.answering.as_ref().is_some_and(|a| retired.contains(Some(&a.target), &a.authority.context())) {
                inner.answering = None;
            }
            if inner.in_flight_config.as_ref().is_some_and(|(target, _, context)| retired.contains(Some(target), context)) {
                inner.in_flight_config = None;
            }
            if !preserve
                && inner.in_flight_command.as_ref().is_some_and(|command| retired.contains(command.target.as_deref(), &command.context))
            {
                unanswered.extend(inner.in_flight_command.take());
                inner.command_completion = None;
            }
            inner.copies.retain(|(target, _), (_, _, context)| !retired.contains(Some(target), context));
            inner.bases.retain(|(target, _), (_, _, context)| !retired.contains(Some(target), context));
            inner.feedback.retain(|target, (_, context)| !retired.contains(Some(target), context));
            inner.abandoned.retain(|(target, _, context)| !retired.contains(Some(target), context));
            seed(&mut inner);
        }
        self.policy_changed.notify_one();
        Ok(unanswered)
    }

    pub(crate) async fn policy_changed(&self) {
        // WAIT: mailbox-policy
        self.policy_changed.notified().await;
    }

    fn locked(&self) -> Guard<'_> {
        // WAIT: mailbox-lock
        Guard { inner: Some(self.inner.lock().unwrap_or_else(|p| p.into_inner())), mailbox: self }
    }

    fn queued(&self, posted: Posted) -> Posted {
        if posted == Posted::Queued {
            self.posted.notify_one();
        }
        posted
    }

    /// A property's requested value; `replay`: the broker delivered it as retained, so it was made
    /// while the bridge was not listening, and is checked like a held one. A write held again
    /// before proof that it replaces is `withdraw`n — its assumption — under the mailbox's lock, in
    /// the same step as the replacement, so the worker cannot take the replacement and assume it
    /// first (third confirming reviews, Codex 2: withdrawn after, it reverted the replacement's own
    /// assumption). `withdraw` may take the reports' lock (mailbox, then reports: the one order),
    /// and must not wait or log. Never waits.
    pub fn post_state_then(&self, mut value: StateValue, replay: bool, mut withdraw: impl FnMut(&str, &str)) -> Posted {
        let now = Instant::now();
        let posted = {
            let mut inner = self.locked();
            if !self.context_is_current(Some(&value.target), &value.context) {
                return Posted::Refused(Refusal::StaleGeneration);
            }
            let key = (value.target.clone(), value.property.clone());
            let before = self.admission_backup(&inner);
            let mut withdrawals = Vec::new();
            let posted = match inner.copies.remove(&key) {
                Some((copy, until, context)) if copy == value.value && context == value.context && now < until => Posted::Skipped,
                // (After the copy check above: a target-level write's copy of the same value is that
                // write, so the copy pin it clears is moot.)
                // The same value as a write held again before proof, replayed by the broker — the
                // retained request it came from — is that write still: the held one is kept, with
                // its proof obligation; a different value, or a live request, replaces it (second
                // final gate 2; confirming review 1).
                _ if replay
                    && inner.pending.iter().any(
                        |e| matches!(e, Entry::State { value: v, .. } if v.same_key(&value) && v.context == value.context && v.reheld && v.value == value.value),
                    ) =>
                {
                    if inner.connected {
                        Posted::Queued
                    } else {
                        Posted::Held
                    }
                }
                _ => {
                    let held = !inner.connected;
                    value.check = Check { replayed: replay, held };
                    // A request replacing a write held again before proof ends that write: its
                    // assumption goes with it (second confirming review 1).
                    if inner.pending.iter().any(|e| matches!(e, Entry::State { value: v, .. } if v.same_key(&value) && v.reheld)) {
                        withdrawals.push(key.clone());
                    }
                    if replay {
                        match inner.bases.get(&key) {
                            Some((first, basis, context)) if *first == value.value && *context == value.context => value.basis = Some(basis.clone()),
                            _ => {
                                if let Some(basis) = &value.basis {
                                    inner.bases.insert(key, (value.value.clone(), basis.clone(), value.context.clone()));
                                }
                            }
                        }
                    } else {
                        inner.bases.remove(&key);
                        value.basis = None;
                    }
                    inner.replace_state(value, held);
                    if held {
                        Posted::Held
                    } else {
                        Posted::Queued
                    }
                }
            };
            let posted = self.admit(&mut inner, before, posted);
            if !matches!(posted, Posted::Refused(_)) {
                for (target, property) in withdrawals {
                    withdraw(&target, &property);
                }
            }
            posted
        };
        self.queued(posted)
    }

    /// (tests) [`post_state_then`](Self::post_state_then), withdrawing nothing.
    #[cfg(test)]
    pub fn post_state(&self, value: StateValue, replay: bool) -> Posted {
        self.post_state_then(value, replay, |_, _| {})
    }

    /// A target-level write applies its values together and earns an Answer. Each write held again before proof that it replaces is `withdraw`n as
    /// [`post_state_then`](Self::post_state_then) does. Never waits.
    pub fn post_target_then(&self, values: Vec<StateValue>, mut withdraw: impl FnMut(&str, &str)) -> Posted {
        let reports = self.reports.get().and_then(Weak::upgrade);
        let posted = {
            let mut inner = self.locked();
            if values.iter().any(|value| !self.context_is_current(Some(&value.target), &value.context)) {
                return Posted::Refused(Refusal::StaleGeneration);
            }
            let before = self.admission_backup(&inner);
            let mut withdrawals = Vec::new();
            let held = !inner.connected;
            for mut value in values {
                if inner.pending.iter().any(|e| matches!(e, Entry::State { value: v, .. } if v.same_key(&value) && v.reheld)) {
                    withdrawals.push((value.target.clone(), value.property.clone()));
                }
                let authority = value.context.authority();
                inner.owed.insert(value.target.clone(), authority);
                if let Some(id) = value.context.request_id().filter(|_| inner.answered_fields.contains(&value.property)) {
                    if let Some(authority) = reports.as_ref().and_then(|r| r.model_authority(&value.target, &value.context)) {
                        inner.owed_seq = inner.owed_seq.checked_add(1).expect("admission sequence exhausted");
                        let request = OwedRequest { request_id: id.to_owned(), seq: inner.owed_seq, authority };
                        inner.owed_requests.entry(value.target.clone()).or_default().insert(value.property.clone(), request);
                    }
                }
                // A live write of the key, as `post_state`'s: the replay pin goes (second final gate 3).
                inner.bases.remove(&(value.target.clone(), value.property.clone()));
                value.check = Check { replayed: false, held };
                inner.replace_state(value, held);
            }
            let posted = self.admit(&mut inner, before, if held { Posted::Held } else { Posted::Queued });
            if !matches!(posted, Posted::Refused(_)) {
                for (target, property) in withdrawals {
                    withdraw(&target, &property);
                }
            }
            posted
        };
        self.queued(posted)
    }

    /// (tests) [`post_target_then`](Self::post_target_then), withdrawing nothing.
    #[cfg(test)]
    pub fn post_target(&self, values: Vec<StateValue>) -> Posted {
        self.post_target_then(values, |_, _| {})
    }

    /// The worker's command is done: whether it was still in flight — the worker's to answer. One
    /// a stop or a watchdog's verdict took meanwhile was answered by them, "cut off", and is not
    /// answered again (re-gate 4 F3). Never waits.
    pub fn command_done(&self) -> bool {
        let mut inner = self.locked();
        inner.command_completion = None;
        inner.in_flight_command.take().is_some()
    }

    pub(crate) fn command_completion(&self) -> Option<crate::CommandCompletion> {
        self.locked().command_completion.clone()
    }
    pub(crate) fn validate_completion(&self, completion: &crate::CommandCompletion) -> Result<(), String> {
        let inner = self.locked();
        if !inner.command_completion.as_ref().is_some_and(|active| active.same(completion))
            || !inner.in_flight_command.as_ref().is_some_and(|command| command.momentary)
        {
            return Err("the committing command is no longer active or its capability was used".into());
        }
        Ok(())
    }

    /// The same, and if the command was still in flight, `answer` — its answer queued — run in the
    /// same step, under the mailbox's lock: a stop's flush, which refuses what is in flight and
    /// then takes the reports, finds either the command or its answer (re-gate 5 minor 4).
    /// Returns whether it was.
    pub fn command_done_then(&self, answer: impl FnOnce()) -> bool {
        let mut inner = self.locked();
        inner.command_completion = None;
        if inner.in_flight_command.take().is_none() {
            return false;
        }
        answer();
        true
    }

    /// A property's request was retracted: what of it waits or is in flight is not applied. A write
    /// of it the device has not proven taken stays unproven — held again if the link dies before
    /// proof — and one already held again for that stays held, waiting or in flight: the Store
    /// retracts once it has seen the assumed `State`, before any proof, and may do so only after
    /// the link was lost (re-gate 4 minor 7; Codex final gate 5). Returns whether the key has such
    /// a write.
    pub fn retract(&self, target: &str, property: &str) -> bool {
        self.retract_with_context(target, property, &RequestContext::default()).unwrap_or(true)
    }

    /// Retract only intent belonging to the original generation. An old cleanup
    /// may cancel its own work, but cannot cancel a replacement's intent.
    pub fn retract_with_context(&self, target: &str, property: &str, context: &RequestContext) -> Result<bool, Refusal> {
        let mut inner = self.locked();
        if self.fenced() && context.generation().is_none() {
            return Err(Refusal::StaleGeneration);
        }
        let matches = |value: &StateValue| value.is_key(target, property) && value.context == *context;
        inner.pending.retain(|e| !matches!(e, Entry::State { value, .. } if matches(value) && !value.reheld));
        inner.in_flight.retain(|v| !matches(v) || v.reheld);
        let reheld =
            inner.pending.iter().any(|e| matches!(e, Entry::State { value, .. } if matches(value))) || inner.in_flight.iter().any(matches);
        let unproven = reheld || inner.unproven.iter().any(|(v, _)| matches(v));
        let key = (target.to_owned(), property.to_owned());
        if inner.copies.get(&key).is_some_and(|(_, _, original)| original == context) {
            inner.copies.remove(&key);
        }
        if inner.bases.get(&key).is_some_and(|(_, _, original)| original == context) {
            inner.bases.remove(&key);
        }
        Ok(unproven)
    }

    /// A target's setup, or (`None`) its retraction; the latest per target. Its `feedback`, if it
    /// names one, overrides the driver's for that target once `configure` has taken it
    /// ([`configured`](Self::configured)). Never waits.
    pub fn post_config(&self, target: &str, config: Option<Value>) -> Posted {
        self.post_config_with_context(target, config, RequestContext::default())
    }

    /// Post configuration without replacing its original mapping context.
    pub fn post_config_with_context(&self, target: &str, config: Option<Value>, context: RequestContext) -> Posted {
        let posted = {
            let mut inner = self.locked();
            if !self.context_is_current(Some(target), &context) {
                if config.is_none() && context.generation().is_some() {
                    inner.pending.retain(
                        |e| !matches!(e, Entry::Config { target: t, context: original, .. } if t == target && *original == context),
                    );
                    if inner.in_flight_config.as_ref().is_some_and(|(t, _, original)| t == target && *original == context) {
                        inner.in_flight_config = None;
                    }
                    return Posted::Skipped;
                }
                return Posted::Refused(Refusal::StaleGeneration);
            }
            let before = self.admission_backup(&inner);
            inner.pending.retain(|e| !matches!(e, Entry::Config { target: t, .. } if t == target));
            let held = !inner.connected;
            inner.pending.push_back(Entry::Config { target: target.to_owned(), config, context, held });
            self.admit(&mut inner, before, if held { Posted::Held } else { Posted::Queued })
        };
        self.queued(posted)
    }

    /// A legacy momentary command without generation metadata. Never waits.
    pub fn post_command(&self, target: Option<String>, call: CommandCall, reply: Option<ReplyTo>, deadline: Option<Instant>) -> Posted {
        self.post_command_with_context(target, call, reply, deadline, RequestContext::default())
    }

    /// A momentary command retaining its original packet context. Never waits.
    pub fn post_command_with_context(
        &self,
        target: Option<String>,
        call: CommandCall,
        reply: Option<ReplyTo>,
        deadline: Option<Instant>,
        context: RequestContext,
    ) -> Posted {
        let context = context.bounded_deadline(deadline);
        let deadline = context.deadline();
        let (posted, refusal) = {
            let mut inner = self.locked();
            let before = self.admission_backup(&inner);
            let why = if !self.context_is_current(target.as_deref(), &context) {
                Some(Refusal::StaleGeneration)
            } else if !inner.connected {
                Some(Refusal::DeviceDown)
            } else if inner.momentary >= MOMENTARY_CAP {
                Some(Refusal::QueueFull)
            } else {
                None
            };
            let (posted, refusal) = match why {
                None => {
                    inner.momentary += 1;
                    inner.pending.push_back(Entry::Momentary { target: target.clone(), call: call.clone(), reply, deadline, context });
                    (Posted::Queued, None)
                }
                Some(why) => (Posted::Refused(why), Some((why, inner.refuse(why)))),
            };
            (self.admit(&mut inner, before, posted), refusal)
        };
        if let Some((why, first)) = refusal {
            log_refusal(&call.command, target.as_deref(), why, first);
        }
        self.queued(posted)
    }

    /// A legacy read without generation metadata. Never waits.
    pub fn post_read(&self, key: ReadKey, call: Option<CommandCall>, reply: Option<ReplyTo>, deadline: Option<Instant>) -> Posted {
        self.post_read_with_context(key, call, reply, deadline, RequestContext::default())
    }

    /// A read; coalesced with the same key and context (latest parameters, every reply).
    /// Never waits.
    pub fn post_read_with_context(
        &self,
        key: ReadKey,
        call: Option<CommandCall>,
        reply: Option<ReplyTo>,
        deadline: Option<Instant>,
        context: RequestContext,
    ) -> Posted {
        let context = context.bounded_deadline(deadline);
        let deadline = context.deadline();
        let posted = {
            let mut inner = self.locked();
            let before = self.admission_backup(&inner);
            let posted = if !inner.connected {
                Posted::Dropped
            } else {
                let mut callers = Vec::new();
                if let Some(i) = inner
                    .pending
                    .iter()
                    .position(|e| matches!(e, Entry::Read { key: k, context: original, .. } if *k == key && *original == context))
                {
                    if let Some(Entry::Read { callers: earlier, .. }) = inner.pending.remove(i) {
                        callers = earlier;
                    }
                }
                callers.push(Caller { reply, deadline, context: context.clone() });
                inner.pending.push_back(Entry::Read { key, call, callers, context });
                Posted::Queued
            };
            self.admit(&mut inner, before, posted)
        };
        self.queued(posted)
    }

    /// The device is connected (proven alive): posts are queued for it again, behind the state
    /// held while it was down, which the worker takes first. Returns how many momentary commands
    /// were refused while it was down.
    pub fn connected(&self) -> u32 {
        let refused = {
            let mut inner = self.locked();
            inner.connected = true;
            inner.refusal_logged = false;
            std::mem::take(&mut inner.refused)
        };
        self.posted.notify_one();
        refused
    }

    /// The device link is gone. What the device may not have taken is held again, ahead of what
    /// waits and in the order it was written — every unproven value, and what the worker had taken
    /// and not finished — unless a newer value for its key waits. Waiting state and configs stay,
    /// held; waiting reads are dropped; waiting momentary commands are refused. Returns the refused
    /// commands, and the dropped reads someone waits on an answer for, to be reported.
    pub fn disconnected(&self) -> DisconnectOutcome {
        let mut unanswered = Vec::new();
        let displaced;
        let first = {
            let mut inner = self.locked();
            let was_connected = std::mem::replace(&mut inner.connected, false);
            if was_connected {
                inner.refused = 0;
                inner.refusal_logged = false;
            }
            // Written first, then taken: unproven, then in flight; the newest value of a key wins.
            let mut again: Vec<StateValue> = inner.unproven.drain(..).map(|(v, _)| StateValue { reheld: true, ..v }).collect();
            again.append(&mut inner.in_flight);
            let mut newest: Vec<StateValue> = Vec::new();
            for value in again.into_iter().rev() {
                let replacement = inner
                    .pending
                    .iter()
                    .find_map(|e| match e {
                        Entry::State { value: v, .. } if v.same_key(&value) => Some(v),
                        _ => None,
                    })
                    .or_else(|| newest.iter().find(|v| v.same_key(&value)));
                if let Some(newer) = replacement {
                    let error = value.displaced_by(newer);
                    inner.terminal_errors.extend(error);
                } else {
                    newest.push(value);
                }
            }
            // `newest` is newest first: each to the front leaves them oldest first.
            for mut value in newest {
                value.check.held = true;
                inner.pending.push_front(Entry::State { value, held: true });
            }
            // A config in flight goes first of all: a target's setup comes before its values.
            if let Some((target, config, context)) = inner.in_flight_config.take() {
                if !inner.pending.iter().any(|e| matches!(e, Entry::Config { target: t, .. } if *t == target)) {
                    inner.pending.push_front(Entry::Config { target, config, context, held: true });
                }
            }
            // The command the worker took and was cut off from answering goes first.
            inner.command_completion = None;
            if let Some(command) = inner.in_flight_command.take() {
                unanswered.push(command);
            }
            let waiting = std::mem::take(&mut inner.pending);
            let mut waiting_answers = Vec::new();
            for entry in waiting {
                match entry {
                    Entry::Answer(answer) => waiting_answers.push(answer),
                    Entry::State { mut value, .. } => {
                        value.check.held = true;
                        inner.pending.push_back(Entry::State { value, held: true });
                    }
                    Entry::Config { target, config, context, .. } => {
                        inner.pending.push_back(Entry::Config { target, config, context, held: true })
                    }
                    Entry::Momentary { target, call, reply, context, .. } => unanswered.push(Unanswered {
                        context,
                        ran: false,
                        target,
                        command: call.command,
                        momentary: true,
                        replies: reply.into_iter().collect(),
                    }),
                    // Refused, on `Error` and on any response topic, whether or not it named one.
                    Entry::Read { key, callers, context, .. } => {
                        let (target, command) = key.names();
                        let replies = callers.into_iter().filter_map(|c| c.reply).collect();
                        unanswered.push(Unanswered { context, ran: false, target, command, momentary: false, replies });
                    }
                }
            }
            for answer in waiting_answers.into_iter().rev() {
                inner.restore_answer(answer);
            }
            if let Some(answer) = inner.answering.take() {
                inner.restore_answer(answer);
            }
            displaced = std::mem::take(&mut inner.terminal_errors);
            inner.momentary = 0;
            inner.full_logged = false;
            let mut first = false;
            for _ in unanswered.iter().filter(|u| u.momentary) {
                first |= inner.refuse(Refusal::DeviceDown);
            }
            first
        };
        for (i, u) in unanswered.iter().filter(|u| u.momentary).enumerate() {
            log_refusal(&u.command, u.target.as_deref(), Refusal::DeviceDown, first && i == 0);
        }
        DisconnectOutcome { unanswered, displaced }
    }

    pub(crate) fn refuse_drained(&self, reports: &crate::reports::Reports, message: &str) {
        let errors = self.drain_values().into_iter().map(|v| v.terminal(Reason::Refused, message)).collect();
        reports.refused(errors, Vec::new());
    }

    pub(crate) fn answered(&self, target: &str) {
        let mut inner = self.locked();
        if inner.answering.as_ref().is_some_and(|a| a.target == target) {
            inner.answering = None;
        }
    }

    /// The next of what was held while the device was down — a target's values, or a config — or
    /// `None` when nothing held is left. The values are in flight until [`applied`](Self::applied)
    /// or [`failed`](Self::failed); the worker decides them by the conflict rule first, and keeps
    /// in flight only what it applies ([`retain_in_flight`](Self::retain_in_flight)). Never waits.
    pub fn take_held(&self) -> Option<Held> {
        let now = Instant::now();
        let (held, expired) = {
            let mut inner = self.locked();
            let mut expired = 0;
            let mut held = loop {
                // Every held config before any held value: a target's setup comes first.
                if let Some(i) = inner.pending.iter().position(|e| matches!(e, Entry::Config { held: true, .. })) {
                    if let Some(Entry::Config { target, config, context, .. }) = inner.pending.remove(i) {
                        inner.in_flight_config = Some((target.clone(), config.clone(), context.clone()));
                        break Some(Held::Config { target, config, context });
                    }
                }
                let target = match inner.pending.front() {
                    Some(Entry::State { held: true, value }) => value.target.clone(),
                    _ => break None,
                };
                // A target's config goes before its values, whatever its own `held` flag: one that
                // came during the catch-up waits as not held (review R5).
                if let Some(i) = inner.pending.iter().position(|e| matches!(e, Entry::Config { target: t, .. } if *t == target)) {
                    if let Some(Entry::Config { target, config, context, .. }) = inner.pending.remove(i) {
                        inner.in_flight_config = Some((target.clone(), config.clone(), context.clone()));
                        break Some(Held::Config { target, config, context });
                    }
                }
                let (target, mut values) = inner.take_group(0);
                expired += inner.drop_expired(&mut values, now);
                if values.is_empty() {
                    continue;
                }
                inner.in_flight = values.clone();
                break Some(Held::Values(HeldValues { target, values }));
            };
            if let Some(reports) = self.reports.get().and_then(Weak::upgrade).filter(|reports| reports.fenced()) {
                match &mut held {
                    Some(Held::Config { context, .. }) => *context = reports.observation(context),
                    Some(Held::Values(values)) => {
                        for value in &mut values.values {
                            value.context = reports.observation(&value.context);
                        }
                    }
                    None => {}
                }
            }
            (held, expired)
        };
        if expired > 0 {
            debug!(expired, "Held requests dropped at their deadline");
        }
        held
    }

    /// The next work; what it dropped at its deadline on the way is counted in `dropped`, for the
    /// caller to log once the lock is released.
    fn next(inner: &mut Inner, now: Instant, dropped: &mut usize) -> Option<Work> {
        loop {
            let charge = if inner.account_requests { inner.pending.front().map_or(0, budget::entry) } else { 0 };
            match inner.pending.front()? {
                Entry::Answer(_) => {
                    let Some(Entry::Answer(answer)) = inner.pending.pop_front() else { unreachable!() };
                    inner.answering = Some(answer.clone());
                    return Some(Work::Answer { target: answer.target, authority: answer.authority, answered: answer.answered });
                }
                Entry::State { value, .. } => {
                    // A target's waiting config goes before its values.
                    let target = value.target.clone();
                    if let Some(i) = inner.pending.iter().position(|e| matches!(e, Entry::Config { target: t, .. } if *t == target)) {
                        if let Some(Entry::Config { target, config, context, .. }) = inner.pending.remove(i) {
                            inner.in_flight_config = Some((target.clone(), config.clone(), context.clone()));
                            return Some(Work::Configure { target, config, context });
                        }
                    }
                    let (target, mut values) = inner.take_group(0);
                    *dropped += inner.drop_expired(&mut values, now);
                    if values.is_empty() {
                        inner.queue_answers();
                        continue;
                    }
                    inner.in_flight = values.clone();
                    return Some(Work::Apply { target, values });
                }
                Entry::Config { .. } => {
                    if let Some(Entry::Config { target, config, context, .. }) = inner.pending.pop_front() {
                        inner.in_flight_config = Some((target.clone(), config.clone(), context.clone()));
                        return Some(Work::Configure { target, config, context });
                    }
                }
                Entry::Momentary { .. } => {
                    if let Some(Entry::Momentary { target, call, reply, deadline, context }) = inner.pending.pop_front() {
                        inner.momentary = inner.momentary.saturating_sub(1);
                        if inner.momentary == 0 {
                            inner.full_logged = false;
                        }
                        if deadline.is_some_and(|d| now >= d) {
                            return Some(Work::Expired { target, call, reply, context });
                        }
                        inner.in_flight_command_bytes = charge;
                        inner.in_flight_command = Some(Unanswered {
                            context: context.clone(),
                            ran: true,
                            target: target.clone(),
                            command: call.command.clone(),
                            momentary: true,
                            replies: reply.clone().into_iter().collect(),
                        });
                        inner.command_completion = Some(crate::CommandCompletion::new());
                        return Some(Work::Execute { target, call, reply, context });
                    }
                }
                Entry::Read { .. } => {
                    if let Some(Entry::Read { key, call, callers, .. }) = inner.pending.pop_front() {
                        // Each caller past its deadline is refused on its own; the read runs for
                        // the rest, if any remain (review R9).
                        let (target, command) = key.names();
                        let (late, live): (Vec<Caller>, Vec<Caller>) =
                            callers.into_iter().partition(|c| c.deadline.is_some_and(|d| now >= d));
                        let expired = late
                            .into_iter()
                            .map(|c| Unanswered {
                                context: c.context,
                                ran: false,
                                target: target.clone(),
                                command: command.clone(),
                                momentary: false,
                                replies: c.reply.into_iter().collect(),
                            })
                            .collect();
                        if live.is_empty() {
                            return Some(Work::ReadExpired { expired });
                        }
                        let context = live
                            .last()
                            .expect("nonempty live callers")
                            .context
                            .clone()
                            .bounded_deadline(live.iter().filter_map(|caller| caller.deadline).min());
                        let replies: Vec<ReplyTo> = live.into_iter().filter_map(|c| c.reply).collect();
                        inner.in_flight_command_bytes = charge;
                        inner.command_completion = None;
                        inner.in_flight_command = Some(Unanswered {
                            context: context.clone(),
                            ran: true,
                            target: target.clone(),
                            command: command.clone(),
                            momentary: false,
                            replies: replies.clone(),
                        });
                        return Some(Work::Read { key, call, replies, expired, context });
                    }
                }
            }
        }
    }

    /// The next work, if any waits. Never waits.
    pub fn try_take(&self) -> Option<Work> {
        let mut dropped = 0;
        let work = {
            let mut inner = self.locked();
            if !inner.connected {
                return None;
            }
            let mut work = Mailbox::next(&mut inner, Instant::now(), &mut dropped);
            if let Some(reports) =
                self.reports.get().and_then(Weak::upgrade).filter(|reports| matches!(work, Some(Work::Answer { .. })) || reports.fenced())
            {
                match &mut work {
                    Some(Work::Answer { authority, .. }) => *authority = reports.observation(&authority.context()).authority(),
                    Some(Work::Configure { context, .. } | Work::Execute { context, .. } | Work::Read { context, .. }) => {
                        *context = reports.observation(context);
                    }
                    Some(Work::Apply { values, .. }) => {
                        for value in values {
                            value.context = reports.observation(&value.context);
                        }
                    }
                    _ => {}
                }
            }
            work
        };
        if dropped > 0 {
            debug!(dropped, "Requests dropped at their deadline");
        }
        work
    }

    /// The next work, waiting for a post if there is none. The worker calls it only while the
    /// device is connected. Cancellation-safe: nothing is taken before the only await.
    pub async fn take(&self) -> Work {
        loop {
            if let Some(work) = self.try_take() {
                return work;
            }
            // WAIT: mailbox-posted
            self.posted.notified().await;
        }
    }

    /// The values the worker took, still as they were taken: each one still in flight — not
    /// retracted meanwhile — with no newer value of its key waiting, and before its deadline. The
    /// worker asks after a wait between taking values and applying them (a conflict read); what is
    /// dropped leaves the in-flight set, and one past its deadline is counted (review C8: the
    /// worker applied its private copy of a request retracted meanwhile). Never waits.
    pub fn revalidate(&self, values: Vec<StateValue>) -> Vec<StateValue> {
        self.revalidate_retaining(values, |_| true)
    }

    /// Claim the still-valid checked values for comparison expiry and leave unchecked values in
    /// flight. The claim removes those checked values under the same lock that validates them.
    pub(crate) fn claim_comparison_expired(&self, values: Vec<StateValue>) -> (Vec<StateValue>, Vec<StateValue>) {
        self.revalidate_retaining(values, |value| !value.check.any()).into_iter().partition(|value| value.check.any())
    }

    fn revalidate_retaining(&self, values: Vec<StateValue>, retain: impl Fn(&StateValue) -> bool) -> Vec<StateValue> {
        let now = Instant::now();
        let (kept, dropped) = {
            let mut inner = self.locked();
            let mut kept = Vec::new();
            let mut dropped = 0;
            for value in values {
                let in_flight = inner.in_flight.contains(&value);
                if in_flight
                    && !inner.waits_for(&value)
                    && !value.expired(now)
                    && self.context_is_current(Some(&value.target), &value.context)
                {
                    kept.push(value);
                } else {
                    if in_flight {
                        let replacement = inner.pending.iter().find_map(|e| match e {
                            Entry::State { value: newer, .. } if newer.same_key(&value) => Some(newer),
                            _ => None,
                        });
                        let error = if let Some(newer) = replacement {
                            value.displaced_by(newer)
                        } else {
                            Some(value.terminal(Reason::Refused, "request expired or mapping retired before apply"))
                        };
                        inner.terminal_errors.extend(error);
                    }
                    if in_flight && value.expired(now) {
                        inner.expired += 1;
                        if value.reheld {
                            inner.abandoned.push((value.target.clone(), value.property.clone(), value.context.clone()));
                        }
                    }
                    dropped += 1;
                }
            }
            inner.in_flight.retain(|v| retain(v) && kept.contains(v));
            (kept, dropped)
        };
        if dropped > 0 {
            debug!(dropped, "Requests retracted, replaced or expired while the device was read; not applied");
        }
        kept
    }

    /// The next config held while the device was down, if any — only configs, values left waiting —
    /// in flight until [`configured`](Self::configured) or [`failed`](Self::failed). Never waits.
    pub fn take_held_config(&self) -> Option<(String, Option<Value>)> {
        self.take_held_config_with_context().map(|(target, config, _)| (target, config))
    }

    /// Take a held configuration with its original context intact.
    pub fn take_held_config_with_context(&self) -> Option<(String, Option<Value>, RequestContext)> {
        let mut inner = self.locked();
        let i = inner.pending.iter().position(|e| matches!(e, Entry::Config { held: true, .. }))?;
        match inner.pending.remove(i) {
            Some(Entry::Config { target, config, context, .. }) => {
                inner.in_flight_config = Some((target.clone(), config.clone(), context.clone()));
                Some((target, config, context))
            }
            _ => None,
        }
    }

    /// The keys of writes held again before proof that expired unapplied since the last call: the
    /// device may never have taken them (second final gate, Claude's minor 1). Never waits.
    pub fn take_abandoned(&self) -> Vec<(String, String)> {
        self.take_abandoned_with_context().into_iter().map(|(target, property, _)| (target, property)).collect()
    }

    /// Expiry cleanup retains the original context, including after a mapping change.
    pub fn take_abandoned_with_context(&self) -> Vec<(String, String, RequestContext)> {
        std::mem::take(&mut self.locked().abandoned)
    }

    /// Keep in flight only the values `keep` says (the rest were decided by the conflict rule).
    pub fn retain_in_flight(&self, keep: impl Fn(&StateValue) -> bool) {
        self.locked().in_flight.retain(|v| keep(v));
    }

    /// The values in flight were applied. To a `Writes::Unacknowledged` device they stay unproven
    /// until [`proven`](Self::proven), each replacing an older unproven value of its key — and
    /// keeping that one's time: the oldest outstanding proof deadline stands, so a stream of writes
    /// to one property cannot postpone the busy probe for good (review C5).
    pub fn applied(&self, unacknowledged: bool) {
        let now = Instant::now();
        let mut inner = self.locked();
        let applied = std::mem::take(&mut inner.in_flight);
        inner.in_flight_config = None;
        if unacknowledged {
            for value in applied {
                let at = match inner.unproven.iter().position(|(v, _)| v.same_key(&value)) {
                    Some(i) => {
                        let (old, at) = inner.unproven.remove(i);
                        inner.terminal_errors.extend(old.displaced_by(&value));
                        at
                    }
                    None => now,
                };
                inner.unproven.push((value, at));
            }
        }
    }

    /// `configure` took the config in flight for `target`: its `feedback`, if it names one, now
    /// overrides the driver's for that target, and a config naming none (or a retraction) ends an
    /// override (review, mailbox.rs:394: the override took effect at the post, and outlived a
    /// refusal).
    pub fn configured(&self, target: &str, config: Option<&Value>) {
        self.configured_with_context(target, config, &RequestContext::default());
    }

    /// Accept setup only while the same original configuration remains in flight.
    pub fn configured_with_context(&self, target: &str, config: Option<&Value>, context: &RequestContext) -> bool {
        let mut inner = self.locked();
        if !self.context_is_current(Some(target), context) {
            return false;
        }
        if !inner.in_flight_config.as_ref().is_some_and(|(t, c, original)| t == target && c.as_ref() == config && original == context) {
            return false;
        }
        inner.in_flight_config = None;
        match config.and_then(|c| c.get("feedback")).and_then(Value::as_str).and_then(Feedback::parse) {
            Some(feedback) => inner.feedback.insert(target.to_owned(), (feedback, context.clone())),
            None => inner.feedback.remove(target),
        };
        true
    }

    /// What was in flight failed on its own (refused, unusable, unsupported): passed over.
    pub fn failed(&self) {
        let mut inner = self.locked();
        inner.in_flight.clear();
        inner.in_flight_config = None;
    }

    /// A probe or read succeeded after every unproven write: they are proven.
    pub fn proven(&self) -> Vec<StateValue> {
        std::mem::take(&mut self.locked().unproven).into_iter().map(|(value, _)| value).collect()
    }

    /// When the oldest unproven write was made, if one is unproven.
    pub fn unproven_since(&self) -> Option<Instant> {
        self.locked().unproven.iter().map(|(_, at)| *at).min()
    }

    /// Whether any work waits.
    pub fn waiting(&self) -> bool {
        !self.locked().pending.is_empty()
    }

    /// A target's feedback mode: its `Config`'s, else `default`.
    pub fn feedback(&self, target: &str, default: Feedback) -> Feedback {
        self.locked().feedback.get(target).map(|(feedback, _)| *feedback).unwrap_or(default)
    }

    /// Held values dropped at their deadline since the last call.
    pub fn take_expired(&self) -> u32 {
        std::mem::take(&mut self.locked().expired)
    }

    /// Every state value waiting, taken out, in order — for a device's stop, which answers each
    /// with a refusal carrying its original request context. Configs
    /// stay; the momentary commands and reads are [`disconnected`](Self::disconnected)'s. Never
    /// waits.
    pub fn drain_values(&self) -> Vec<StateValue> {
        let mut inner = self.locked();
        inner.owed.clear();
        inner.owed_requests.clear();
        let mut values = Vec::new();
        inner.pending.retain_mut(|entry| match entry {
            Entry::State { value, .. } => {
                values.push(value.clone());
                false
            }
            _ => true,
        });
        values
    }

    /// Drop the state values held past their deadline — for an instance with no worker to take
    /// them (a failed construction, multi-device spec §4.3), which would otherwise hold them for
    /// good. Counted as expired, as a take counts them. Returns how many. Never waits.
    pub fn sweep_expired(&self) -> usize {
        let now = Instant::now();
        let mut inner = self.locked();
        let before = inner.pending.len();
        let mut errors = Vec::new();
        inner.pending.retain(|entry| match entry {
            Entry::State { value, .. } if value.expired(now) => {
                errors.push(value.terminal(Reason::Refused, "request expired before apply"));
                false
            }
            _ => true,
        });
        inner.terminal_errors.extend(errors);
        let swept = before - inner.pending.len();
        inner.expired += swept as u32;
        swept
    }
}

mod budget;
#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod tests;
