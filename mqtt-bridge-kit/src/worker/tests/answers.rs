//! Quiet-target answers, ordered observations and terminal write evidence.

use super::*;

struct AnswerDriver {
    reports: Arc<Reports>,
    during: Option<&'static str>,
    result: Result<(), OpError>,
    read: Result<Vec<ContextualState>, OpError>,
    reads: Vec<String>,
    read_all: Arc<tokio::sync::Notify>,
    observe: bool,
    expire_during_conflict_validation: bool,
}

impl DeviceDriver for AnswerDriver {
    fn answer_observer(&self) -> Option<Box<dyn crate::AnswerObserver>> {
        self.observe.then(|| Box::<Coverage>::default() as Box<dyn crate::AnswerObserver>)
    }
    async fn read_state_with_context(&mut self, _: Scope) -> Result<Vec<ContextualState>, OpError> {
        self.read_all.notify_one();
        self.read.clone()
    }
    fn info(&self) -> DriverInfo {
        DriverInfo { writes: Writes::Acknowledged, feedback: Feedback::Observed, commands: vec![], timing: Default::default() }
    }
    fn validate_request(&self, _: Option<&str>, context: &RequestContext, _: RequestKind<'_>) -> Result<(), OpError> {
        if self.expire_during_conflict_validation && !self.reads.is_empty() {
            let deadline = context.deadline().expect("request has a deadline");
            assert!(Instant::now() < deadline, "request expired before post-read validation");
            std::thread::sleep((deadline + Duration::from_millis(1)).saturating_duration_since(Instant::now()));
        }
        Ok(())
    }
    async fn connect(&mut self, _: &mut LinkContext) -> Result<(), LinkError> {
        Ok(())
    }
    async fn disconnect(&mut self) {}
    async fn read_state(&mut self, _: Scope) -> Result<Vec<crate::TargetState>, OpError> {
        Err(OpError::Unsupported("contextual read required".into()))
    }
    async fn read_state_with_request_context(&mut self, scope: Scope, _: &RequestContext) -> Result<Vec<ContextualState>, OpError> {
        let Scope::Target(target) = scope else { panic!("an answer reads only its quiet target") };
        self.reads.push(target);
        self.read.clone()
    }
    async fn apply(&mut self, _: &str, _: &PropertyMap) -> Result<(), OpError> {
        if let Some(target) = self.during {
            self.reports.state(target, json!({"reported":77,"available":true}).as_object().unwrap().clone(), false);
        }
        self.result.clone()
    }
    async fn execute(&mut self, _: Option<&str>, _: &crate::CommandCall) -> Result<Option<Value>, OpError> {
        Ok(None)
    }
    async fn configure(&mut self, _: &str, _: Option<&Value>) -> Result<(), OpError> {
        Ok(())
    }
}

fn answer_worker() -> (Worker<AnswerDriver>, Arc<Mailbox>, Arc<Reports>) {
    answer_worker_with_observer(false)
}

fn answer_worker_with_observer(observe: bool) -> (Worker<AnswerDriver>, Arc<Mailbox>, Arc<Reports>) {
    let mailbox = Mailbox::new();
    let reports = Reports::new();
    mailbox.bind_reports(&reports);
    mailbox.connected();
    let driver = AnswerDriver {
        reports: reports.clone(),
        during: None,
        result: Ok(()),
        read: Ok(vec![]),
        reads: Vec::new(),
        read_all: Arc::default(),
        observe,
        expire_during_conflict_validation: false,
    };
    let description = crate::generations::DriverDescription::new(&driver);
    mailbox.install_observer(&reports, description.observer);
    (Worker::new(driver, description.info, "i", mailbox.clone(), reports.clone()), mailbox, reports)
}

fn partial_failure() -> OpError {
    OpError::Partial(vec![crate::PropertyFailure { property: "failed".into(), class: FailureClass::Rejected, error: "busy".into() }])
}

#[tokio::test]
async fn r1_quiet_outcomes_reassert_once_and_wake_an_idle_publisher() {
    for apply in [Ok(()), Err(partial_failure()), Err(OpError::Rejected("refused".into()))] {
        for read in [
            Ok(vec![]),
            Err(OpError::Unsupported("no read".into())),
            Ok(vec![ContextualState {
                state: crate::TargetState::new("u1", json!({"temp":30}).as_object().unwrap().clone()),
                context: Default::default(),
            }]),
        ] {
            let (mut worker, mailbox, reports) = answer_worker();
            reports.state("u1", json!({"temp":22}).as_object().unwrap().clone(), false);
            worker.driver.result = apply.clone();
            worker.driver.read = read.clone();
            let mut failed = request(json!(1), Conflict::RequestWins);
            failed.property = "failed".into();
            mailbox.post_target(vec![request(json!(22), Conflict::RequestWins), failed]);
            let link = link_context();
            worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
            reports.reported().await;
            reports.take();
            let answer = mailbox.try_take().expect("a terminal write earns an answer read");
            worker.work(&link.handle(), answer).await.unwrap();
            tokio::time::timeout(Duration::from_millis(100), reports.reported()).await.expect("unchanged State wakes the idle publisher");
            assert_eq!(worker.driver.reads.len(), 1, "one contextual answer read per outcome");
            let states = reports.take().states;
            assert_eq!(states.len(), 1, "a quiet modelled target reasserts one State");
            let expected = if read.as_ref().is_ok_and(|v| !v.is_empty()) { 30 } else { 22 };
            assert_eq!(
                serde_json::from_slice::<Value>(&states[0].1).unwrap()["temp"],
                expected,
                "State seals the read or the cached value"
            );
            assert!(mailbox.try_take().is_none(), "serving the answer discharges its mark");
        }
    }
}

#[tokio::test]
async fn r1_per_field_feedback_and_proof() {
    for writes in [Writes::Acknowledged, Writes::Unacknowledged] {
        for partial in [false, true] {
            for during in ["u1", "other"] {
                for seed in [true, false] {
                    let (mut worker, mailbox, reports) = answer_worker();
                    worker.info.feedback = Feedback::Assumed;
                    worker.info.writes = writes;
                    worker.driver.during = Some(during);
                    if partial {
                        worker.driver.result = Err(partial_failure());
                    }
                    if seed {
                        reports.state("u1", json!({"temp":0}).as_object().unwrap().clone(), false);
                    }
                    let mut batch = Vec::new();
                    for field in ["reported", "temp", "failed"] {
                        let mut v = request(json!(1), Conflict::RequestWins);
                        v.property = field.into();
                        batch.push(v);
                    }
                    mailbox.post_target(batch);
                    worker.work(&link_context().handle(), mailbox.try_take().unwrap()).await.unwrap();
                    let document: Value = serde_json::from_slice(
                        &reports.model().states.iter().find(|s| s.0 == "u1").expect("successful fields create assumed model").1,
                    )
                    .unwrap();
                    assert_eq!(document["temp"], 1, "an unrelated report during apply preserves the successful level");
                    assert_eq!(document["reported"], if during == "u1" { 77 } else { 1 }, "a concurrent field report wins over the write");
                    assert_eq!(document.get("failed").is_none(), partial, "only successful fields are assumed");
                    if writes == Writes::Unacknowledged {
                        assert_ne!(
                            reports.values_of("u1").unwrap().get("temp"),
                            Some(&json!(1)),
                            "unproven assumptions stay out of conflict evidence"
                        );
                        worker.proven();
                    }
                    assert_eq!(reports.snapshot()["u1"]["temp"], 1, "proof makes the successful field conflict evidence");
                }
            }
        }
    }
}

use crate::test_support::Coverage;

fn ordered(sample_seq: u64, change_seq: u64) -> RequestContext {
    RequestContext::default().with_field_order([("f1".into(), crate::FieldOrder { sample_seq, change_seq })].into())
}

#[tokio::test]
async fn r1_answer_order_and_coverage_across_folds_and_seals() {
    for (sample, change, knob, overtaken) in [(11, 11, -30, true), (11, 10, -40, false), (12, 12, -40, true), (10, 10, -40, false)] {
        for callback_first in [true, false] {
            let (_worker, _mailbox, reports) = answer_worker_with_observer(true);
            let reporter = crate::Reporter::new(reports.clone());
            let fields = |v| json!({"f1": v}).as_object().unwrap().clone();
            reporter.state_with_context("u1", fields(-50), false, &ordered(8, 8));
            let callback = || reporter.state_with_context("u1", fields(knob), false, &ordered(sample, change));
            if callback_first {
                callback();
            }
            reporter.report_answered_state("u1", fields(-40), &[("f1", "command")], &ordered(10, 10));
            reports.reported().await;
            let sealed = reports.take_sealed();
            if !callback_first {
                assert_eq!(sealed.properties["u1"][0].1, "command/false", "a fresh answer covers the sample before later changes");
                callback();
                if overtaken {
                    tokio::time::timeout(Duration::from_millis(100), reports.reported())
                        .await
                        .expect("a coalesced change wakes the publisher after seal");
                    assert_eq!(reports.take_sealed().properties["u1"][0].1, "command/true", "changed coverage gets a new seal");
                }
            }
            reporter.state_with_context("u1", fields(99), false, &ordered(9, 9));
            assert_eq!(reports.values_of("u1").unwrap()["f1"], knob, "stale callbacks preserve the source winner");
            assert_eq!(
                reports.model_sealed().properties["u1"][0].1,
                format!("command/{overtaken}"),
                "reconnect formats the winning coverage"
            );
            reporter.remove("u1");
            reporter.state_with_context("u1", fields(1), false, &ordered(1, 1));
            assert!(!reports.model_sealed().properties.contains_key("u1"), "removal resets coverage and order for target reuse");
        }
    }
}

#[tokio::test]
async fn ordered_work_answer_checks_each_owed_requests_authority() {
    for retire_request in [false, true] {
        let (mut worker, mailbox, reports) = answer_worker_with_observer(true);
        let table =
            |generation: &str| crate::TargetGenerations { instance: "instance".into(), targets: [("u1".into(), generation.into())].into() };
        let generation = RequestContext::new("g1").unwrap();
        reports.install_policy(RequestPolicy::Fenced(table("g1")));
        reports.state_with_context("u1", PropertyMap::new(), false, &generation);
        let id = "a".repeat(64);
        mailbox.post_target(vec![StateValue {
            property: "f1".into(),
            context: generation.clone().with_request_id(Some(&id)).unwrap(),
            ..request(json!(10), Conflict::RequestWins)
        }]);
        let link = link_context();
        worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
        let Work::Answer { target, mut authority, answered } = mailbox.try_take().unwrap() else {
            panic!("expected a quiet-target answer")
        };
        assert_eq!(answered["f1"].request_id, id);

        let current = if retire_request {
            reports.replace_generations(&table("g1"), table("g2")).unwrap();
            let current = RequestContext::new("g2").unwrap();
            // Keep the detached per-field obligation while reading under the replacement's authority.
            authority = reports.observation(&current).authority();
            current
        } else {
            generation
        };
        let stamp = |seq| current.clone().with_field_order([("f1".into(), crate::FieldOrder { sample_seq: seq, change_seq: seq })].into());
        reports.state_with_context("u1", json!({"f1":11}).as_object().unwrap().clone(), false, &stamp(11));
        worker.driver.read = Ok(vec![ContextualState::new(
            crate::TargetState::new("u1", json!({"f1":10,"other":1}).as_object().unwrap().clone()),
            stamp(10),
        )]);
        worker.work(&link.handle(), Work::Answer { target, authority, answered }).await.unwrap();

        let values = reports.values_of("u1").unwrap();
        assert_eq!(values["other"], 1, "the answer read reached the current model");
        assert_eq!(values["f1"], 11, "the newer field sample wins");
        let properties = reports.take_sealed().properties;
        if retire_request {
            assert!(!properties.contains_key("u1"), "the retired request earned coverage: {properties:?}");
        } else {
            assert_eq!(properties["u1"][0].1, format!("{id}/true"), "the newer change overtook the current request's answer");
        }
    }
}

#[tokio::test]
async fn r1_observer_admission_and_observation_boundaries() {
    for (initial_model, read, covered) in [
        (false, Some(json!({"f1":3})), false),
        (true, Some(json!({"f1":null})), true),
        (true, Some(json!({"f1":3})), true),
        (true, Some(json!({"other":1})), false),
        (true, Some(json!({})), false),
        (true, None, false),
    ] {
        let (mut worker, mailbox, reports) = answer_worker_with_observer(true);
        if initial_model {
            reports.state("u1", Default::default(), false);
        }
        worker.driver.read = match read {
            Some(map) => Ok(vec![ContextualState {
                state: crate::TargetState::new("u1", map.as_object().unwrap().clone()),
                context: RequestContext::default(),
            }]),
            None => Err(OpError::Unsupported("write only".into())),
        };
        let link = link_context();
        let post = |id: &str| {
            let mut f1 = request(json!(1), Conflict::RequestWins);
            f1.property = "f1".into();
            f1.context = RequestContext::default().with_request_id(Some(id)).unwrap();
            mailbox.post_target(vec![StateValue { property: "unlisted".into(), ..f1.clone() }, f1]);
        };
        let ids = ["f".repeat(64), "a".repeat(64)];
        post(&ids[0]);
        if !initial_model {
            reports.state("u1", Default::default(), false);
        }
        worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
        post(&ids[1]);
        for (index, id) in ids.iter().enumerate() {
            if index == 1 {
                worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
            }
            reports.take();
            worker.work(&link.handle(), mailbox.try_take().expect("waiting answer stays ahead of newer write")).await.unwrap();
            let seal = reports.take_sealed();
            assert_eq!(seal.snapshot.states.len(), 1, "even an omitted or unsupported read reasserts cached State");
            let is_covered = covered || (!initial_model && index == 1);
            assert_eq!(
                seal.properties.get("u1").and_then(|p| p.first()).map(|p| p.1.clone()),
                is_covered.then(|| format!("{id}/false")),
                "coverage needs an admission model and actual post-outcome field sample"
            );
        }
    }
}

#[tokio::test]
async fn r1_retired_or_absent_answer_never_creates_a_model() {
    for removed in [false, true] {
        for acknowledged in [false, true] {
            let (mut worker, mailbox, reports) = answer_worker();
            if removed {
                reports.state("u1", Default::default(), false);
            }
            mailbox.post_target(vec![request(json!(1), Conflict::RequestWins)]);
            let link = link_context();
            worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
            if removed {
                reports.remove("u1");
                let seal = reports.take_sealed();
                reports.removal_sent("u1", seal.retractions["u1"], 1);
                if acknowledged {
                    reports.retire_acknowledged_removals(1);
                }
            }
            while let Some(work) = mailbox.try_take() {
                worker.work(&link.handle(), work).await.unwrap();
            }
            assert_eq!(worker.driver.reads.len(), 0, "absent models skip the answer read");
            assert!(reports.take().states.is_empty(), "answer publishes no State on removal");
            assert!(reports.values_of("u1").is_none(), "answer leaves the model absent");
            assert_eq!(
                reports.model_sealed().retractions.contains_key("u1"),
                removed && !acknowledged,
                "only PUBACK retires pending cleanup"
            );
        }
    }
}

#[tokio::test]
async fn r1_conflicts_use_winning_observed_fields_after_proof_or_direct_read() {
    for proving in [true, false] {
        for omitted in [true, false] {
            let (mut worker, mailbox, reports) = answer_worker();
            let map = |v| json!({"f1":v}).as_object().unwrap().clone();
            reports.state_with_context(
                "u1",
                map(if proving { -50 } else { -30 }),
                false,
                &if proving { ordered(8, 8) } else { ordered(11, 11) },
            );
            let read = ContextualState {
                state: crate::TargetState::new("u1", if omitted { PropertyMap::new() } else { map(-40) }),
                context: ordered(10, 10),
            };
            let mut v = request(json!(-40), Conflict::DeviceWins);
            v.property = "f1".into();
            v.basis = Some(crate::mailbox::Basis { at: Instant::now(), before: Some(json!(-50)) });
            mailbox.post_state(v, true);
            let link = link_context();
            let Work::Apply { values, .. } = mailbox.try_take().unwrap() else { panic!("expected conflict work") };
            let mut provenance = BTreeMap::new();
            if proving {
                worker.driver.read = Ok(vec![read]);
                provenance = worker.prove(&link.handle()).await.unwrap().unwrap();
                reports.state_with_context("u1", map(-35), false, &ordered(12, 12));
            } else {
                worker.driver.read = Ok(vec![read]);
            }
            let apply = worker.decide(&link.handle(), "u1", values, &provenance).await.unwrap();
            assert!(apply.is_empty(), "DeviceWins refuses changed or unknown fields");
            let errors = reports.take().answer_errors;
            assert_eq!(errors.len(), 1, "a stale equal sample never resolves as satisfied");
            assert_eq!(
                String::from_utf8(errors[0].encode()).unwrap().contains("unknown"),
                omitted,
                "omitted fields have no fresh conflict evidence"
            );
        }
    }
}

#[tokio::test]
async fn default_comparison_finishes_satisfied_request_silently_after_last_revalidation() {
    let (mut worker, mailbox, reports) = answer_worker();
    worker.driver.expire_during_conflict_validation = true;
    worker.driver.result = Err(OpError::Rejected("satisfied request reached apply".into()));
    worker.driver.read = Ok(vec![ContextualState::new(
        crate::TargetState::new("u1", json!({"temp":37.0}).as_object().unwrap().clone()),
        RequestContext::default(),
    )]);
    let value = StateValue {
        deadline: Some(Instant::now() + Duration::from_millis(400)),
        context: RequestContext::default().with_request_id(Some(&"a".repeat(64))).unwrap(),
        ..request(json!(37), Conflict::DeviceWins)
    };
    mailbox.post_state(value, true);
    worker.work(&link_context().handle(), mailbox.try_take().unwrap()).await.unwrap();
    assert_eq!(worker.driver.reads.len(), 1);
    let errors = reports.take().answer_errors;
    assert!(errors.is_empty(), "B1 silently finishes the satisfied request, got {errors:?}");
    assert_eq!(mailbox.take_expired(), 0);
}

#[tokio::test]
async fn r1_held_outcomes_read_after_catch_up() {
    for outcome in ["expired", "satisfied", "superseded"] {
        let (mut worker, mailbox, reports) = answer_worker();
        let fields = |level| json!({"temp":level}).as_object().unwrap().clone();
        reports.state("u1", fields(1), false);
        worker.before = Some((Instant::now(), [("u1".into(), fields(0))].into()));
        mailbox.disconnected();
        let mut value = request(json!(if outcome == "satisfied" { 1 } else { 2 }), Conflict::DeviceWins);
        if outcome == "expired" {
            value.deadline = Some(Instant::now());
        }
        mailbox.post_target(vec![value]);
        worker.driver.read = Ok(vec![ContextualState::new(crate::TargetState::new("u1", fields(1)), Default::default())]);
        let link = link_context();
        let proof = worker.prove(&link.handle()).await.unwrap();
        mailbox.connected();
        assert_eq!(worker.catch_up(&link.handle(), proof).await.unwrap(), 0, "a terminal held write never actuates");
        let changes = reports.take();
        assert_eq!(
            changes.answer_errors.len(),
            usize::from(outcome != "satisfied"),
            "expiry and supersession emit one Error while satisfaction is silent"
        );
        worker.work(&link.handle(), mailbox.try_take().expect("catch-up queues an answer for the held target")).await.unwrap();
        assert_eq!(worker.driver.reads.len(), 1, "proof does not discharge the held target's answer read");
        assert_eq!(reports.take().states.len(), 1, "a silent or refused held write earns one post-catch-up State");
        assert!(mailbox.try_take().is_none(), "the held target has no duplicate answer");
    }
}

#[tokio::test]
async fn r1_detached_answer_precedes_the_next_write_and_targets_do_not_starve() {
    let (mut worker, mailbox, reports) = answer_worker();
    let link = link_context();
    reports.state("u1", Default::default(), false);
    let mut other = request(json!(1), Conflict::RequestWins);
    other.target = "b".into();
    for turn in 0..4 {
        mailbox.post_target(vec![request(json!(turn), Conflict::RequestWins)]);
        mailbox.post_target(vec![other.clone()]);
        for target in ["u1", "b"] {
            let work = mailbox.try_take().unwrap();
            assert!(matches!(&work,Work::Apply {target: t,..} if t==target), "alternating writes keep their queue order");
            worker.work(&link.handle(), work).await.unwrap();
        }
        let answer = mailbox.try_take().expect("quiet A is served within one pass");
        mailbox.post_target(vec![request(json!(turn + 1), Conflict::RequestWins)]);
        worker.work(&link.handle(), answer).await.unwrap();
        let next = mailbox.try_take().expect("quiet B is served within one pass");
        assert!(matches!(&next,Work::Answer{target,..} if target=="b"), "the detached A answer never lets new writes overtake B");
        worker.work(&link.handle(), next).await.unwrap();
        assert_eq!(worker.driver.reads.len(), turn + 1, "detached modelled answers run before the second write");
    }
    worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
    worker.work(&link.handle(), mailbox.try_take().unwrap()).await.unwrap();
    assert_eq!(worker.driver.reads.len(), 5, "last write after the detached answer earns a later read");
}

#[test]
fn r1_disconnect_returns_displacement_and_correlated_caller_together() {
    let (_, mailbox, reports) = answer_worker();
    let old_id = "a".repeat(64);
    let mut old = request(json!(1), Conflict::RequestWins);
    old.context = RequestContext::default().with_request_id(Some(&old_id)).unwrap();
    mailbox.post_target(vec![old]);
    mailbox.try_take();
    mailbox.post_target(vec![request(json!(2), Conflict::RequestWins)]);
    let reply = ReplyTo { topic: "reply".into(), correlation: Some(bytes::Bytes::from_static(b"caller")), traceparent: None };
    mailbox.post_read(ReadKey::Refresh(Some("u1".into())), None, Some(reply), None);
    let outcome = mailbox.disconnected();
    assert_eq!(outcome.displaced.len(), 1, "disconnect returns each displaced in-flight write once");
    assert!(reports.take().answer_errors.is_empty(), "disconnect hands all terminal output to its caller's flush");
    report_disconnect(&reports, outcome, "link down");
    let changes = reports.take();
    assert_eq!(changes.answer_errors.len(), 2, "a disconnect emits the refresh refusal and displacement together");
    assert!(
        changes.answer_errors.iter().any(|e| e.reason == Reason::Superseded && e.context.request_id() == Some(&old_id)),
        "displacement identifies the request it retired"
    );
    assert_eq!(changes.replies[0].correlation.as_deref(), Some(&b"caller"[..]), "disconnect preserves the waiting refresh's reply");
}

#[tokio::test]
async fn r1_acknowledged_observed_writes_keep_per_field_evidence() {
    for partial in [false, true] {
        for seeded in [false, true] {
            for during in ["other", "u1"] {
                let (mut worker, mailbox, reports) = answer_worker();
                if seeded {
                    reports.state("u1", json!({"temp":0}).as_object().unwrap().clone(), false);
                }
                worker.driver.during = Some(during);
                if partial {
                    worker.driver.result = Err(partial_failure());
                }
                let values = ["temp", "reported", "failed"]
                    .map(|field| StateValue { property: field.into(), ..request(json!(1), Conflict::RequestWins) });
                mailbox.post_target(values.into());
                worker.work(&link_context().handle(), mailbox.try_take().unwrap()).await.unwrap();
                let snapshot = reports.snapshot();
                assert_eq!(snapshot["u1"]["temp"], 1, "an acknowledged successful field records evidence even when another field reports");
                assert_eq!(
                    snapshot["u1"]["reported"],
                    if during == "u1" { 77 } else { 1 },
                    "the acknowledged write cannot overwrite its concurrent report"
                );
                assert_eq!(snapshot["u1"].contains_key("failed"), !partial, "failed members create no acknowledged evidence");
                assert_eq!(
                    reports.values_of("u1").and_then(|v| v.get("temp").cloned()),
                    seeded.then(|| json!(0)),
                    "observed feedback publishes only sampled fields"
                );
            }
        }
    }
}

#[tokio::test]
async fn r1_refresh_and_reconnect_preserve_source_order_and_reset_coverage_on_retirement() {
    let (mut worker, mailbox, reports) = answer_worker_with_observer(true);
    let context = |generation: &str, sample_seq, change_seq| {
        RequestContext::new(generation).unwrap().with_field_order([("f1".into(), crate::FieldOrder { sample_seq, change_seq })].into())
    };
    let table = crate::TargetGenerations { instance: "instance".into(), targets: [("u1".into(), "g1".into())].into() };
    reports.install_policy(RequestPolicy::Fenced(table.clone()));
    let fields = |value| json!({"f1":value}).as_object().unwrap().clone();
    let reporter = crate::Reporter::new(reports.clone());
    reporter.state_with_context("u1", fields(11), false, &context("g1", 11, 11));
    reporter.report_answered_state("u1", fields(11), &[("f1", "first")], &context("g1", 11, 11));
    reports.take();
    worker.driver.read = Ok(vec![ContextualState::new(crate::TargetState::new("u1", fields(10)), context("g1", 10, 10))]);
    mailbox.post_read_with_context(ReadKey::Refresh(Some("u1".into())), None, None, None, RequestContext::new("g1").unwrap());
    worker.work(&link_context().handle(), mailbox.try_take().unwrap()).await.unwrap();
    assert_eq!(reports.values_of("u1").unwrap()["f1"], 11, "an ordinary refresh drops a stale read before touching the model");
    let poll_link = link_context();
    let handle = poll_link.handle();
    worker.info.timing.poll = Some(Duration::from_millis(1));
    let polled = worker.driver.read_all.clone();
    let finish_poll = async {
        tokio::time::timeout(Duration::from_secs(1), polled.notified()).await.expect("the periodic poll reads from the driver");
        handle.link_lost("poll complete");
    };
    tokio::join!(worker.serve(&handle), finish_poll);
    assert_eq!(reports.values_of("u1").unwrap()["f1"], 11, "periodic polling preserves the winning observation across a stale snapshot");
    reporter.state_with_context("u1", json!({"unlisted":true}).as_object().unwrap().clone(), false, &RequestContext::new("g1").unwrap());
    assert_eq!(reports.take_sealed().properties["u1"][0].1, "first/false", "a concurrent unlisted report leaves coverage intact");
    mailbox.disconnected();
    let link = link_context();
    worker.prove(&link.handle()).await.unwrap();
    assert_eq!(
        reports.model_sealed().properties["u1"][0].1,
        "first/false",
        "a reconnect proof cannot overwrite a newer source sample or its coverage"
    );
    mailbox.connected();
    reporter.state_with_context("u1", fields(12), false, &context("g1", 12, 12));
    assert_eq!(reports.take_sealed().properties["u1"][0].1, "first/true", "newer samples advance across link reconnect");
    reporter.report_answered_state("u1", fields(12), &[("f1", "second")], &context("g1", 12, 12));
    reports.remove_property_with_context("u1", "f1", &context("g1", 12, 12));
    assert!(!reports.values_of("u1").unwrap().contains_key("f1"), "property removal is distinct from explicit unknown");
    assert_eq!(reports.take_sealed().properties["u1"][0].1, "second/true", "removing a covered field notifies the observer");
    reports
        .replace_generations(&table, crate::TargetGenerations { instance: "instance".into(), targets: [("u1".into(), "g2".into())].into() })
        .unwrap();
    reporter.state_with_context("u1", fields(1), false, &context("g2", 1, 1));
    assert!(!reports.model_sealed().properties.contains_key("u1"), "fenced model replacement forgets old coverage");
    assert_eq!(reports.values_of("u1").unwrap()["f1"], 1, "a replacement model accepts its own initial sample");
}

#[tokio::test]
async fn r1_retracted_expired_and_partially_replaced_bursts_answer_each_scene_target() {
    let (mut worker, mailbox, reports) = answer_worker();
    let link = link_context();
    let targets: Vec<_> = (0..20).map(|index| format!("scene{index}")).collect();
    for (index, target) in targets.iter().enumerate() {
        reports.state(target, Default::default(), false);
        let mut v = StateValue { target: target.clone(), ..request(json!(1), Conflict::RequestWins) };
        match index {
            0 => {
                mailbox.post_target(vec![v]);
                mailbox.retract(target, "temp");
            }
            1 => {
                v.deadline = Some(Instant::now());
                mailbox.post_target(vec![v]);
            }
            _ => {
                mailbox.post_target(vec![v.clone(), StateValue { property: "other".into(), ..v.clone() }]);
                v.value = json!(2);
                mailbox.post_target(vec![v]);
            }
        }
    }
    reports.take();
    while let Some(work) = mailbox.try_take() {
        worker.work(&link.handle(), work).await.unwrap();
    }
    let mut read = worker.driver.reads;
    read.sort();
    let mut expected = targets;
    expected.sort();
    let mut states: Vec<_> = reports.take().states.into_iter().map(|s| s.0).collect();
    states.sort();
    assert_eq!(read, expected, "each quiet target gets exactly one actual read including expiry, retraction and partial replacement");
    assert_eq!(states, expected, "each completed target publishes one State from the clean starting seal");
}

#[tokio::test]
async fn r1_only_successful_unacknowledged_fields_transfer_to_proof() {
    for partial in [false, true] {
        let (mut worker, mailbox, reports) = answer_worker();
        reports.state("u1", Default::default(), false);
        worker.info.writes = Writes::Unacknowledged;
        if partial {
            worker.driver.result = Err(partial_failure());
        }
        let value = request(json!(1), Conflict::RequestWins);
        mailbox.post_target(vec![value.clone(), StateValue { property: "failed".into(), ..value }]);
        worker.work(&link_context().handle(), mailbox.try_take().unwrap()).await.unwrap();
        assert!(mailbox.try_take().is_none(), "unproven writes keep the target busy until proof");
        let succeeded: Vec<_> = mailbox.proven().into_iter().map(|v| v.property).collect();
        assert_eq!(
            succeeded,
            if partial { vec!["temp"] } else { vec!["temp", "failed"] },
            "only successfully applied fields transfer to unproven"
        );
        assert!(matches!(mailbox.try_take(), Some(Work::Answer { .. })), "proving the last successful field releases one answer");
    }
}
