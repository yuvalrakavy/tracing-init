use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Sender};

use super::*;

struct EndpointDriver {
    clock: Arc<OpClock>,
    during_comparison: Option<Box<dyn Fn() + Send>>,
    read_output: Option<Value>,
    connected: Option<Sender<LinkHandle>>,
    writes: Arc<AtomicUsize>,
}

impl Default for EndpointDriver {
    fn default() -> Self {
        Self { clock: Arc::new(OpClock::new()), during_comparison: None, read_output: None, connected: None, writes: Arc::default() }
    }
}

impl DeviceDriver for EndpointDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo::default()
    }

    fn state_comparator(&self) -> Option<impl Fn(&str, &str, &Value, &Value) -> bool + '_> {
        Some(move |target: &str, property: &str, left: &Value, right: &Value| {
            assert!(self.clock.deadline().is_some(), "comparison ran outside the operation watchdog");
            assert_eq!((target, property), ("u1", "output"));
            if let Some(action) = &self.during_comparison {
                action();
            }
            if let Some((left, right)) = left.as_f64().zip(right.as_f64()) {
                return left.to_bits() == right.to_bits();
            }
            let endpoint = |value: &Value| -> Option<u32> {
                let (level, duration) = value.as_str()?.split_once('@')?;
                let level = level.parse::<u32>().ok()?;
                duration.parse::<u32>().ok()?;
                (level <= 100).then_some(level)
            };
            endpoint(left).zip(endpoint(right)).is_some_and(|(left, right)| left == right)
        })
    }

    async fn connect(&mut self, context: &mut LinkContext) -> Result<(), LinkError> {
        if let Some(connected) = &self.connected {
            connected.send(context.handle()).unwrap();
        }
        Ok(())
    }
    async fn disconnect(&mut self) {}
    async fn read_state(&mut self, _: Scope) -> Result<Vec<crate::TargetState>, OpError> {
        let output = self.read_output.clone().expect("the proving observation should satisfy the conflict read");
        Ok(vec![crate::TargetState::new("u1", output_values(output))])
    }
    async fn apply(&mut self, _: &str, _: &PropertyMap) -> Result<(), OpError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn execute(&mut self, _: Option<&str>, _: &crate::CommandCall) -> Result<Option<Value>, OpError> {
        Ok(None)
    }
    async fn configure(&mut self, _: &str, _: Option<&Value>) -> Result<(), OpError> {
        Ok(())
    }
}

fn output_request(wanted: &str, conflict: Conflict) -> StateValue {
    StateValue { property: "output".into(), ..request(json!(wanted), conflict) }
}

fn output_values(value: Value) -> PropertyMap {
    [("output".into(), value)].into_iter().collect()
}

async fn decide(
    driver: EndpointDriver,
    mailbox: Arc<Mailbox>,
    reports: Arc<Reports>,
    before: Option<Value>,
    current: Value,
) -> Vec<StateValue> {
    let Work::Apply { target, values } = mailbox.try_take().unwrap() else { panic!("expected held apply") };
    assert!(values.iter().all(|value| value.check.held));
    let clock = driver.clock.clone();
    let mut worker = Worker::new(driver, DriverInfo::default(), "i", mailbox, reports.clone());
    worker.clock = clock.clone();
    worker.before = before.map(|value| (Instant::now(), [(target.clone(), value.as_object().unwrap().clone())].into()));
    let proving = worker.fold(
        vec![ContextualState::new(crate::TargetState::new(&target, current.as_object().unwrap().clone()), RequestContext::default())],
        &reports.observation(&RequestContext::default()),
    );
    let ctx = LinkContext::new(1, "i", reports, Arc::new(Abandoned::default()), clock.clone());
    let apply = worker.decide(&ctx.handle(), &target, values, &proving).await.unwrap();
    assert!(clock.deadline().is_none(), "completed comparison left its watchdog armed");
    apply
}

async fn endpoint_decision(before: Option<&str>, current: &str, wanted: &str, conflict: Conflict) -> (usize, usize) {
    let mailbox = Mailbox::new();
    let reports = Reports::new();
    mailbox.bind_reports(&reports);
    mailbox.post_state(output_request(wanted, conflict), false);
    mailbox.connected();
    let apply =
        decide(EndpointDriver::default(), mailbox, reports.clone(), before.map(|value| json!({"output":value})), json!({"output":current}))
            .await;
    (apply.len(), reports.take().answer_errors.len())
}

#[tokio::test]
async fn endpoint_comparison_satisfies_same_level_with_different_annotation() {
    for conflict in [Conflict::DeviceWins, Conflict::RequestWins] {
        assert_eq!(endpoint_decision(Some("10@0"), "37@1", "37@8", conflict).await, (0, 0));
    }
}

#[tokio::test]
async fn endpoint_comparison_ignores_annotation_when_detecting_outage_changes() {
    assert_eq!(endpoint_decision(Some("10@2"), "10@0", "37@8", Conflict::DeviceWins).await, (1, 0));
    assert_eq!(endpoint_decision(Some("10@2"), "12@0", "37@8", Conflict::DeviceWins).await, (0, 1));
    assert_eq!(endpoint_decision(Some("10@2"), "12@0", "37@8", Conflict::RequestWins).await, (1, 0));
    assert_eq!(endpoint_decision(None, "10@0", "37@8", Conflict::DeviceWins).await, (1, 0));
    assert_eq!(endpoint_decision(Some("10@2"), "malformed", "malformed", Conflict::DeviceWins).await, (0, 1));
}

enum ConcurrentChange {
    Observation,
    Retirement,
    RetirementAtExpiry,
    SignedZero,
}

async fn compare_with_concurrent_change(change: ConcurrentChange) -> (usize, Vec<ErrorReport>) {
    let mailbox = Mailbox::new();
    let reports = Reports::new();
    mailbox.bind_reports(&reports);
    let table =
        |generation: &str| crate::TargetGenerations { instance: "instance".into(), targets: [("u1".into(), generation.into())].into() };
    let policy = RequestPolicy::Fenced(table("g1"));
    reports.install_policy(policy.clone());
    let context = RequestContext::new("g1").unwrap();
    let ordered = |seq| {
        RequestContext::new("g1")
            .unwrap()
            .with_field_order([("output".into(), crate::FieldOrder { sample_seq: seq, change_seq: seq })].into())
    };
    let (before, wanted) = match change {
        ConcurrentChange::SignedZero => (json!(0.0), json!(2.0)),
        _ => (json!("10@0"), json!("37@8")),
    };
    mailbox.post_state(
        StateValue {
            property: "output".into(),
            context: context.clone().with_request_id(Some(&"a".repeat(64))).unwrap(),
            ..request(wanted, Conflict::DeviceWins)
        },
        false,
    );
    mailbox.connected();
    let Work::Apply { target, values: requests } = mailbox.try_take().unwrap() else { panic!("expected held apply") };
    let current = output_values(before);
    let retire_at_expiry = matches!(change, ConcurrentChange::RetirementAtExpiry);
    let change = std::cell::RefCell::new(Some({
        let reports = reports.clone();
        move || match change {
            ConcurrentChange::Retirement => {
                reports.replace_generations(&table("g1"), table("g2")).unwrap();
            }
            ConcurrentChange::RetirementAtExpiry => {
                advance_comparison_past_deadline();
                AFTER_COMPARISON_EXPIRY_REVALIDATION.with(|hook| {
                    hook.replace(Some(Box::new(move || reports.replace_generations(&table("g1"), table("g2")).unwrap())));
                });
            }
            ConcurrentChange::Observation => {
                reports.state_with_context("u1", output_values(json!("12@0")), false, &ordered(12));
                assert_eq!(reports.values_of("u1").unwrap()["output"], "12@0");
            }
            ConcurrentChange::SignedZero => {
                reports.state_with_context("u1", output_values(json!(1.0)), false, &ordered(11));
                reports.state_with_context("u1", output_values(json!(-0.0)), false, &ordered(12));
                assert!(reports.values_of("u1").unwrap()["output"].as_f64().unwrap().is_sign_negative());
            }
        }
    }));
    let driver = EndpointDriver {
        during_comparison: Some(Box::new(move || {
            if let Some(change) = change.take() {
                change();
            }
        })),
        ..EndpointDriver::default()
    };
    let link = LinkContext::new(1, "i", reports.clone(), Arc::new(Abandoned::default()), driver.clock.clone());
    let mut worker = Worker::new(driver, DriverInfo::default(), "i", mailbox, reports.clone());
    worker.before = Some((Instant::now(), [(target.clone(), current.clone())].into()));
    worker.before_policy = Some(policy);
    let proving = worker.fold(
        vec![ContextualState::new(crate::TargetState::new(&target, current), ordered(10))],
        &reports.observation(&RequestContext::default()),
    );
    let apply = worker.decide(&link.handle(), &target, requests, &proving).await.unwrap();
    if retire_at_expiry {
        assert!(!reports.context_is_current(Some(&target), &context), "the expiry hook did not retire the mapping");
    }
    let written = worker.write_values(&link.handle(), &target, apply).await.unwrap();
    (written, reports.take().answer_errors)
}

#[tokio::test]
async fn endpoint_comparison_uses_a_newer_winning_observation() {
    let (written, errors) = compare_with_concurrent_change(ConcurrentChange::Observation).await;
    assert_eq!(written, 0, "DeviceWins applied a request over a newer winning observation");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].reason, Reason::Superseded);
    assert_eq!(errors[0].error, "the device was changed during the outage; the change at the device wins");
    assert_eq!(errors[0].context.request_id(), Some("a".repeat(64).as_str()));
}

#[tokio::test]
async fn endpoint_comparison_refuses_a_mapping_retired_during_comparison() {
    let (written, errors) = compare_with_concurrent_change(ConcurrentChange::Retirement).await;
    assert_eq!(written, 0);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].reason, Reason::Refused);
    assert_eq!(errors[0].error, "the request mapping was retired");
    assert_eq!(errors[0].context.request_id(), Some("a".repeat(64).as_str()));
}

#[tokio::test(start_paused = true)]
async fn endpoint_comparison_expiry_and_retirement_emit_one_terminal_error() {
    let (written, errors) = compare_with_concurrent_change(ConcurrentChange::RetirementAtExpiry).await;
    assert_eq!(written, 0);
    let errors: Vec<_> = errors.iter().map(|error| (error.context.request_id(), error.reason)).collect();
    assert_eq!(errors, [(Some("a".repeat(64).as_str()), Reason::Superseded)], "the request ID must get exactly one terminal Error");
}

#[tokio::test]
async fn endpoint_comparison_retries_when_the_winning_zero_changes_sign() {
    let (written, errors) = compare_with_concurrent_change(ConcurrentChange::SignedZero).await;
    assert_eq!(written, 0, "DeviceWins applied a request over a newer negative zero");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].reason, Reason::Superseded);
    assert_eq!(errors[0].context.request_id(), Some("a".repeat(64).as_str()));
}

fn output_request_with_id(conflict: Conflict) -> StateValue {
    StateValue { context: RequestContext::default().with_request_id(Some(&"a".repeat(64))).unwrap(), ..output_request("37@8", conflict) }
}

async fn poll_pending<T: std::fmt::Debug>(future: Pin<&mut impl Future<Output = T>>) {
    tokio::select! {
        biased;
        result = future => panic!("expected a pending worker operation, got {result:?}"),
        () = std::future::ready(()) => {}
    }
}

#[tokio::test(start_paused = true)]
async fn endpoint_comparison_churn_ends_once_across_reconnect() {
    let mailbox = Mailbox::new();
    let reports = Reports::new();
    mailbox.bind_reports(&reports);
    mailbox.post_state(output_request_with_id(Conflict::DeviceWins), false);
    let (connected, links) = channel();
    let comparisons = Arc::new(AtomicUsize::new(0));
    let driver = EndpointDriver {
        read_output: Some(json!("10@0")),
        connected: Some(connected),
        during_comparison: Some(Box::new({
            let reports = reports.clone();
            let comparisons = comparisons.clone();
            move || {
                let call = comparisons.fetch_add(1, Ordering::Relaxed);
                let output = format!("{}@0", 11 + call % 3);
                reports.state("u1", output_values(json!(output)), false);
            }
        })),
        ..EndpointDriver::default()
    };
    let writes = driver.writes.clone();
    let clock = driver.clock.clone();
    let mut info = DriverInfo::default();
    info.timing.retry = Duration::from_secs(20);
    let elapsed = info.timing.operation + Duration::from_secs(1);
    let mut worker = Worker::new(driver, info, "i", mailbox.clone(), reports.clone());
    worker.clock = clock;
    let run = worker.run();
    tokio::pin!(run);

    poll_pending(run.as_mut()).await;
    let first = links.try_recv().expect("initial connect must reach catch-up");
    assert!(comparisons.load(Ordering::Relaxed) > 0, "catch-up never called the comparator");
    for _ in 0..3 {
        let previous = comparisons.load(Ordering::Relaxed);
        poll_pending(run.as_mut()).await;
        assert!(comparisons.load(Ordering::Relaxed) > previous, "churn did not force another comparison pass");
    }
    tokio::time::advance(elapsed).await;
    poll_pending(run.as_mut()).await;
    let timed_out = comparisons.load(Ordering::Relaxed);
    let before_reconnect = reports.take();

    // Exercise reconnect even when comparison expiry leaves the original link healthy.
    first.link_lost("test transport disconnected after the comparison deadline");
    poll_pending(run.as_mut()).await;
    tokio::time::advance(Duration::from_secs(21)).await;
    poll_pending(run.as_mut()).await;
    assert_eq!(links.try_recv().expect("worker did not reconnect").generation(), 2);
    assert_eq!(comparisons.load(Ordering::Relaxed), timed_out, "the timed-out request was compared again after reconnect");
    assert!(links.try_recv().is_err(), "the worker reconnected again");
    assert!(mailbox.try_take().is_none(), "the timed-out request is still waiting");
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert_eq!(before_reconnect.status, Some(LinkStatus::Connected), "comparison timeout took the healthy link down");
    assert!(reports.take().answer_errors.is_empty(), "reconnect emitted a second terminal Error");
    let errors = before_reconnect.answer_errors;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].reason, Reason::Superseded);
    assert_eq!(errors[0].context.request_id(), Some("a".repeat(64).as_str()));
}

#[tokio::test(start_paused = true)]
async fn endpoint_comparison_does_not_retry_after_the_deadline() {
    let mailbox = Mailbox::new();
    let reports = Reports::new();
    mailbox.bind_reports(&reports);
    mailbox.post_state(output_request_with_id(Conflict::RequestWins), false);
    mailbox.connected();
    let comparisons = Arc::new(AtomicUsize::new(0));
    let driver = EndpointDriver {
        during_comparison: Some(Box::new({
            let reports = reports.clone();
            let comparisons = comparisons.clone();
            move || {
                if comparisons.fetch_add(1, Ordering::Relaxed) == 0 {
                    reports.state("u1", output_values(json!("12@0")), false);
                }
            }
        })),
        ..EndpointDriver::default()
    };
    let operation = decide(driver, mailbox, reports.clone(), None, json!({"output":"10@0"}));
    tokio::pin!(operation);
    poll_pending(operation.as_mut()).await;
    assert_eq!(comparisons.load(Ordering::Relaxed), 1);
    tokio::time::advance(DriverInfo::default().timing.operation + Duration::from_secs(1)).await;
    let apply = tokio::time::timeout(Duration::from_secs(1), operation).await.expect("comparison did not finish after its deadline");
    assert_eq!(comparisons.load(Ordering::Relaxed), 1, "comparison retried after the shared deadline");
    assert!(apply.is_empty(), "a late comparison authorized a write");
    let errors = reports.take().answer_errors;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].reason, Reason::Superseded);
    assert_eq!(errors[0].context.request_id(), Some("a".repeat(64).as_str()));
}

fn advance_comparison_past_deadline() {
    struct Noop;
    impl std::task::Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }

    let elapsed = DriverInfo::default().timing.operation + Duration::from_secs(1);
    let mut advance = std::pin::pin!(tokio::time::advance(elapsed));
    let waker = std::task::Waker::from(Arc::new(Noop));
    // The first poll advances time before yielding, inside this comparison pass.
    assert!(advance.as_mut().poll(&mut std::task::Context::from_waker(&waker)).is_pending());
}

#[tokio::test(start_paused = true)]
async fn endpoint_comparison_rejects_a_result_that_finishes_after_the_deadline() {
    let mailbox = Mailbox::new();
    let reports = Reports::new();
    mailbox.bind_reports(&reports);
    mailbox.post_state(output_request_with_id(Conflict::RequestWins), false);
    mailbox.connected();
    let driver = EndpointDriver { during_comparison: Some(Box::new(advance_comparison_past_deadline)), ..EndpointDriver::default() };
    let apply = tokio::time::timeout(Duration::from_secs(20), decide(driver, mailbox, reports.clone(), None, json!({"output":"10@0"})))
        .await
        .expect("comparison did not finish after its deadline");
    assert!(apply.is_empty(), "a result that finished after the deadline authorized a write");
    let errors = reports.take().answer_errors;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].reason, Reason::Superseded);
    assert_eq!(errors[0].context.request_id(), Some("a".repeat(64).as_str()));
}

#[derive(Clone, Copy, Debug)]
enum Mutation {
    Retract,
    Replace,
    Expire,
}

#[tokio::test]
async fn endpoint_comparison_revalidates_after_cancellation_replacement_and_expiry() {
    let original_id = "a".repeat(64);
    let replacement_id = "b".repeat(64);
    let context = |id| RequestContext::default().with_request_id(Some(id)).unwrap();
    for mutation in [Mutation::Retract, Mutation::Replace, Mutation::Expire] {
        for current in ["12@0", "37@0"] {
            let mailbox = Mailbox::new();
            let reports = Reports::new();
            mailbox.bind_reports(&reports);
            let deadline = matches!(mutation, Mutation::Expire).then(|| Instant::now() + Duration::from_secs(1));
            let value = StateValue { deadline, context: context(&original_id), ..output_request("37@8", Conflict::DeviceWins) };
            let unknown = StateValue { property: "unknown".into(), ..value.clone() };
            mailbox.post_target(vec![value.clone(), unknown.clone()]);
            mailbox.connected();

            let (entered_tx, entered_rx) = sync_channel(1);
            let (done_tx, done_rx) = sync_channel(1);
            let other_mailbox = mailbox.clone();
            let replacement_context = context(&replacement_id);
            let thread = std::thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                match mutation {
                    Mutation::Retract => {
                        for original in [value, unknown] {
                            other_mailbox.retract_with_context("u1", &original.property, &original.context).unwrap();
                        }
                    }
                    Mutation::Replace => {
                        other_mailbox.post_target(
                            [value, unknown]
                                .into_iter()
                                .map(|original| StateValue { value: json!("42@0"), context: replacement_context.clone(), ..original })
                                .collect(),
                        );
                    }
                    Mutation::Expire => {
                        let elapsed = deadline.unwrap() + Duration::from_millis(1);
                        std::thread::sleep(elapsed.saturating_duration_since(Instant::now()));
                    }
                }
                done_tx.send(()).unwrap();
            });
            // The callback may run twice for the first field. The missing second
            // field must also be revalidated even though it never calls the hook.
            let signal = std::cell::RefCell::new(Some(entered_tx));
            let driver = EndpointDriver {
                during_comparison: Some(Box::new(move || {
                    if let Some(entered) = signal.take() {
                        entered.send(()).unwrap();
                        done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                    }
                })),
                ..EndpointDriver::default()
            };
            let apply = decide(
                driver,
                mailbox.clone(),
                reports.clone(),
                Some(json!({"output":"10@0", "unknown":"10@0"})),
                json!({"output":current}),
            )
            .await;
            thread.join().unwrap();
            assert!(apply.is_empty(), "{mutation:?}, {current}: obsolete request applied");
            let errors = reports.take().answer_errors;
            let (expected_reason, expected_message) = match mutation {
                Mutation::Retract => {
                    assert!(errors.is_empty());
                    continue;
                }
                Mutation::Replace => (Reason::Superseded, "a newer request replaced this value"),
                Mutation::Expire => {
                    assert_eq!(mailbox.take_expired(), 2, "expired request lost accounting");
                    (Reason::Refused, "request expired or mapping retired before apply")
                }
            };
            assert_eq!(errors.len(), 2, "{mutation:?}, {current}: wrong number of terminal Errors");
            for error in errors {
                assert_eq!(error.reason, expected_reason);
                assert_eq!(error.error, expected_message);
                assert_eq!(error.context.request_id(), Some(original_id.as_str()));
            }
        }
    }
}

#[test]
fn endpoint_comparison_default_preserves_numeric_and_exact_value_semantics() {
    use crate::default_state_values_equal as equal;
    assert!(equal(&json!(24), &json!(24.0)));
    assert!(!equal(&json!(9_007_199_254_740_992_u64), &json!(9_007_199_254_740_993_u64)));
    assert!(!equal(&json!("37@1"), &json!("37@8")));
    assert!(!equal(&json!(false), &json!(0)));
    assert!(equal(&json!({"a":[1,true]}), &json!({"a":[1,true]})));
    assert!(!equal(&json!({"a":[1,true]}), &json!({"a":[1.0,true]})));
}
