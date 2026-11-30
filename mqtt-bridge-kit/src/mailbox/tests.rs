//! The mailbox's rules, one at a time (the owner's device-down policy; Store kit spec §4).

use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::driver::PropertyMap;
use crate::test_support::Capture;

fn value(target: &str, property: &str, v: Value) -> StateValue {
    StateValue {
        context: RequestContext::default(),
        target: target.into(),
        property: property.into(),
        value: v,
        deadline: None,
        conflict: Conflict::DeviceWins,
        check: Check::default(),
        basis: None,
        reheld: false,
    }
}

fn contextual(property: &str, generation: &str) -> StateValue {
    StateValue { context: RequestContext::new(generation).unwrap(), ..value("u1", property, json!(40)) }
}

#[test]
fn mixed_context_values_are_never_combined_in_one_apply() {
    let mailbox = up();
    mailbox.post_state(contextual("power", "epoch.1"), false);
    mailbox.post_state(contextual("level", "epoch.2"), false);
    let work = drain(&mailbox);
    assert_eq!(work.len(), 2, "different generations were combined in one apply");
    for work in work {
        let Work::Apply { values, .. } = work else { panic!("expected apply") };
        assert_eq!(values.len(), 1);
    }
}

#[test]
fn a_fresh_generation_is_not_suppressed_as_a_property_copy() {
    let mailbox = up();
    mailbox.post_target(vec![contextual("level", "epoch.1")]);
    assert_eq!(
        mailbox.post_state(contextual("level", "epoch.2"), false),
        Posted::Queued,
        "a fresh generation was suppressed as an old property copy"
    );
    let Work::Apply { values, .. } = mailbox.try_take().unwrap() else { panic!("expected apply") };
    assert_eq!(values[0].context.generation(), Some("epoch.2"));
}

#[test]
fn a_replayed_generation_keeps_its_own_conflict_basis() {
    let mailbox = up();
    for (generation, before) in [("epoch.1", 10), ("epoch.2", 30)] {
        let mut value = contextual("level", generation);
        value.basis = Some(Basis { at: Instant::now(), before: Some(json!(before)) });
        mailbox.post_state(value, true);
    }
    let Work::Apply { values, .. } = mailbox.try_take().unwrap() else { panic!("expected apply") };
    assert_eq!(values[0].basis.as_ref().unwrap().before, Some(json!(30)), "fresh generation inherited an old conflict basis");
}

#[test]
fn replay_of_a_new_generation_replaces_a_reheld_old_value() {
    let mailbox = up();
    mailbox.post_state(contextual("level", "epoch.1"), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    mailbox.disconnected();
    mailbox.post_state(contextual("level", "epoch.2"), true);
    let Some(Held::Values(held)) = mailbox.take_held() else { panic!("expected held value") };
    assert_eq!(held.values[0].context.generation(), Some("epoch.2"), "new generation replay retained the old unproven request");
    assert!(!held.values[0].reheld);
}

#[test]
fn read_commands_from_different_generations_are_never_coalesced() {
    let mailbox = up();
    for generation in ["epoch.1", "epoch.2"] {
        mailbox.post_read_with_context(
            ReadKey::Command { target: Some("u1".into()), command: "status".into() },
            Some(call("status")),
            None,
            None,
            RequestContext::new(generation).unwrap(),
        );
    }
    assert_eq!(drain(&mailbox).len(), 2, "different-generation read commands were coalesced");
}

fn fenced_up() -> (Arc<Mailbox>, Arc<crate::reports::Reports>) {
    let reports = crate::reports::Reports::new();
    let mailbox = up();
    mailbox.bind_reports(&reports);
    reports.install_policy(crate::RequestPolicy::Fenced(crate::TargetGenerations {
        instance: "epoch.2".into(),
        targets: [("u1".into(), "epoch.2".into())].into_iter().collect(),
    }));
    (mailbox, reports)
}

#[test]
fn only_the_exact_active_committing_command_can_survive_its_single_generation_cas() {
    let (mailbox, reports) = fenced_up();
    let initial = crate::TargetGenerations { instance: "epoch.2".into(), targets: [("u1".into(), "epoch.2".into())].into_iter().collect() };
    let next = crate::TargetGenerations { instance: "epoch.3".into(), targets: [("u1".into(), "epoch.3".into())].into_iter().collect() };
    let context = RequestContext::new("epoch.2").unwrap();
    mailbox.post_command_with_context(Some("u1".into()), call("rename"), None, None, context.clone());
    assert!(matches!(mailbox.try_take(), Some(Work::Execute { .. })));
    let completion = mailbox.command_completion().expect("active command has no completion capability");
    mailbox.post_command_with_context(Some("u1".into()), call("pulse"), None, None, context);
    assert!(
        reports.replace_generations_for_command(&initial, next.clone(), &crate::CommandCompletion::new()).is_err(),
        "foreign capability changed runtime authority"
    );
    assert!(reports.replace_generations_for_command(&next, initial.clone(), &completion).is_err(), "stale expected table was accepted");
    // Failed CAS did not consume the exact active capability.
    reports.replace_generations_for_command(&initial, next.clone(), &completion).unwrap();
    assert!(mailbox.try_take().is_none(), "queued retired command survived committing CAS");
    assert_eq!(reports.take().answer_errors.len(), 1, "queued retirement also refused the committing command");
    assert!(
        reports.replace_generations_for_command(&next, initial.clone(), &completion).is_err(),
        "completion capability was reused for another CAS"
    );
    assert!(mailbox.command_done(), "committing command lost its own completion");
    assert!(!mailbox.command_done(), "committing command completed twice");
    assert!(reports.replace_generations_for_command(&next, initial, &completion).is_err(), "finished command capability was accepted");
}

#[test]
fn stop_and_ordinary_retirement_still_cut_off_an_active_committing_command() {
    for stop in [false, true] {
        let (mailbox, reports) = fenced_up();
        let initial =
            crate::TargetGenerations { instance: "epoch.2".into(), targets: [("u1".into(), "epoch.2".into())].into_iter().collect() };
        let next =
            crate::TargetGenerations { instance: "epoch.3".into(), targets: [("u1".into(), "epoch.3".into())].into_iter().collect() };
        mailbox.post_command_with_context(None, call("rename_bus"), None, None, RequestContext::new("epoch.2").unwrap());
        mailbox.try_take().unwrap();
        let completion = mailbox.command_completion().unwrap();
        if stop {
            assert_eq!(mailbox.disconnected().unanswered.len(), 1);
        } else {
            reports.replace_generations(&initial, next.clone()).unwrap();
        }
        assert!(mailbox.command_completion().is_none(), "cut-off command kept its completion capability");
        assert!(!mailbox.command_done(), "cut-off command still owned its reply");
        assert!(
            reports.replace_generations_for_command(if stop { &initial } else { &next }, initial.clone(), &completion).is_err(),
            "cut-off capability changed authority"
        );
    }
}

#[test]
fn an_identical_later_command_cannot_reuse_a_completed_commands_unused_capability() {
    let (mailbox, reports) = fenced_up();
    let initial = crate::TargetGenerations { instance: "epoch.2".into(), targets: [("u1".into(), "epoch.2".into())].into_iter().collect() };
    let next = crate::TargetGenerations { instance: "epoch.3".into(), targets: [("u1".into(), "epoch.3".into())].into_iter().collect() };
    let post = || mailbox.post_command_with_context(Some("u1".into()), call("rename"), None, None, RequestContext::new("epoch.2").unwrap());
    post();
    mailbox.try_take().unwrap();
    let old = mailbox.command_completion().unwrap();
    assert!(mailbox.command_done());
    post();
    mailbox.try_take().unwrap();
    let fresh = mailbox.command_completion().unwrap();
    assert!(
        reports.replace_generations_for_command(&initial, next.clone(), &old).is_err(),
        "old capability authorized an identical later command"
    );
    reports.replace_generations_for_command(&initial, next, &fresh).unwrap();
    assert!(mailbox.command_done());
}

#[test]
fn stale_or_missing_state_cannot_replace_fresh_fenced_intent() {
    for context in [RequestContext::default(), RequestContext::new("epoch.1").unwrap()] {
        let (mailbox, _reports) = fenced_up();
        mailbox.post_state(contextual("level", "epoch.2"), false);
        let old = StateValue { context, value: json!(90), ..contextual("level", "epoch.1") };
        assert_eq!(mailbox.post_state(old, false), Posted::Refused(Refusal::StaleGeneration), "stale state displaced fresh fenced intent");
        let Work::Apply { values, .. } = mailbox.try_take().unwrap() else { panic!("expected apply") };
        assert_eq!(values[0].context.generation(), Some("epoch.2"));
        assert_eq!(values[0].value, json!(40));
    }
}

#[test]
fn mapping_replacement_cannot_split_validation_from_posting_and_displace_fresh_intent() {
    let (mailbox, reports) = fenced_up();
    let initial = crate::TargetGenerations { instance: "epoch.2".into(), targets: [("u1".into(), "epoch.2".into())].into_iter().collect() };
    let next = crate::TargetGenerations { instance: "epoch.3".into(), targets: [("u1".into(), "epoch.3".into())].into_iter().collect() };
    let (checked_tx, checked_rx) = std::sync::mpsc::sync_channel(1);
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
    let old_mailbox = mailbox.clone();
    let old = std::thread::spawn(move || {
        AFTER_GENERATION_CHECK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                checked_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(5)).expect("test did not release paused admission");
            }))
        });
        old_mailbox.post_state(contextual("level", "epoch.2"), false)
    });
    checked_rx.recv_timeout(Duration::from_secs(5)).expect("old request never reached admission");
    let (attempted_tx, attempted_rx) = std::sync::mpsc::sync_channel(1);
    let (fresh_tx, fresh_rx) = std::sync::mpsc::sync_channel(1);
    let fresh_mailbox = mailbox.clone();
    let swap = std::thread::spawn(move || {
        attempted_tx.send(()).unwrap();
        reports.replace_generations(&initial, next).unwrap();
        fresh_tx.send(fresh_mailbox.post_state(contextual("level", "epoch.3"), false)).unwrap();
    });
    attempted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // A broken check-before-lock implementation lets the swap and fresh post
    // finish here. The correct implementation keeps the swap behind the paused
    // old post, then retires it. In both schedules resume the old poster and
    // assert the externally observable survivor, rather than inspecting locks.
    let early = fresh_rx.recv_timeout(Duration::from_millis(200)).ok();
    resume_tx.send(()).unwrap();
    assert_eq!(old.join().unwrap(), Posted::Queued);
    assert_eq!(early.unwrap_or_else(|| fresh_rx.recv_timeout(Duration::from_secs(5)).unwrap()), Posted::Queued);
    swap.join().unwrap();
    let Some(Work::Apply { values, .. }) = mailbox.try_take() else { panic!("fresh request disappeared") };
    assert_eq!(values[0].context.generation(), Some("epoch.3"), "old admission displaced fresh work across table replacement");
    assert!(mailbox.try_take().is_none());
}

#[test]
fn fenced_target_posts_reject_the_whole_carrier_if_any_context_is_stale() {
    let (mailbox, _reports) = fenced_up();
    let posted = mailbox.post_target(vec![contextual("power", "epoch.2"), contextual("level", "epoch.1")]);
    assert_eq!(posted, Posted::Refused(Refusal::StaleGeneration), "a mixed-generation target carrier was partly admitted");
    assert!(mailbox.try_take().is_none());
}

#[test]
fn stale_config_cannot_displace_a_fresh_fenced_setup() {
    let (mailbox, _reports) = fenced_up();
    mailbox.post_config_with_context("u1", Some(json!({"mode":"fresh"})), RequestContext::new("epoch.2").unwrap());
    assert_eq!(
        mailbox.post_config_with_context("u1", Some(json!({"mode":"old"})), RequestContext::new("epoch.1").unwrap()),
        Posted::Refused(Refusal::StaleGeneration),
        "stale config displaced fresh setup"
    );
    let Work::Configure { context, config, .. } = mailbox.try_take().unwrap() else { panic!("expected config") };
    assert_eq!(context.generation(), Some("epoch.2"));
    assert_eq!(config, Some(json!({"mode":"fresh"})));
}

#[test]
fn old_retractions_never_cancel_fresh_state_or_configuration() {
    let (mailbox, _reports) = fenced_up();
    let old = RequestContext::new("epoch.1").unwrap();
    let fresh = RequestContext::new("epoch.2").unwrap();
    mailbox.post_state(contextual("level", "epoch.2"), false);
    mailbox.post_config_with_context("u1", Some(json!({"mode":"fresh"})), fresh.clone());
    assert_eq!(mailbox.retract_with_context("u1", "level", &old), Ok(false));
    assert_eq!(mailbox.post_config_with_context("u1", None, old), Posted::Skipped);
    assert!(matches!(mailbox.try_take(), Some(Work::Configure { context, .. }) if context == fresh));
    assert!(matches!(mailbox.try_take(), Some(Work::Apply { values, .. }) if values[0].context == fresh));
}

#[test]
fn missing_retraction_context_cannot_cancel_fenced_work() {
    let (mailbox, _reports) = fenced_up();
    mailbox.post_state(contextual("level", "epoch.2"), false);
    assert_eq!(mailbox.retract_with_context("u1", "level", &RequestContext::default()), Err(Refusal::StaleGeneration));
    assert_eq!(mailbox.post_config("u1", None), Posted::Refused(Refusal::StaleGeneration));
    assert!(mailbox.try_take().is_some());
}

#[test]
fn complete_table_replacement_retires_in_flight_and_held_work_without_reusing_a_name() {
    let (mailbox, reports) = fenced_up();
    let initial = crate::TargetGenerations { instance: "epoch.2".into(), targets: [("u1".into(), "epoch.2".into())].into_iter().collect() };
    let replacement =
        crate::TargetGenerations { instance: "epoch.3".into(), targets: [("u1".into(), "epoch.3".into())].into_iter().collect() };
    mailbox.post_state(contextual("level", "epoch.2"), false);
    assert!(matches!(mailbox.try_take(), Some(Work::Apply { .. })));
    mailbox.applied(true);
    mailbox.disconnected();
    mailbox.post_config_with_context("u1", Some(json!({"feedback":"assumed"})), RequestContext::new("epoch.2").unwrap());
    reports.state_with_context("u1", [("level".into(), json!(40))].into_iter().collect(), false, &RequestContext::new("epoch.2").unwrap());
    reports.read_back_with_context("u1", [("level".into(), json!(10))].into_iter().collect(), &RequestContext::new("epoch.2").unwrap());
    reports.read_back_complete();
    reports.broker_lost();
    reports.replace_generations(&initial, replacement.clone()).unwrap();
    assert!(mailbox.try_take().is_none(), "retired work survived replacement");
    assert!(mailbox.unproven_since().is_none());
    assert!(reports.snapshot().is_empty(), "old occupant survived in the conflict model");
    assert!(reports.read_back_view().1.is_empty(), "old frozen readback survived replacement");
    assert!(reports.broker_before().1.is_empty(), "old broker basis survived replacement");
    let retired = reports.take();
    assert_eq!(retired.states, vec![("u1".into(), Vec::new(), RequestContext::new("epoch.2").unwrap())]);
    assert!(reports.replace_generations(&initial, initial.clone()).is_err(), "stale expected table was accepted");
    // The same name returns with a fresh generation; an old retraction or copy cannot touch it.
    let newest = crate::TargetGenerations { instance: "epoch.4".into(), targets: [("u1".into(), "epoch.4".into())].into_iter().collect() };
    reports.replace_generations(&replacement, newest).unwrap();
    mailbox.post_state(contextual("level", "epoch.4"), false);
    reports.state_with_context("u1", [("level".into(), json!(70))].into_iter().collect(), false, &RequestContext::new("epoch.4").unwrap());
    reports.remove_with_context("u1", &RequestContext::new("epoch.2").unwrap());
    mailbox.retract_with_context("u1", "level", &RequestContext::new("epoch.2").unwrap()).unwrap();
    assert_eq!(mailbox.post_state(contextual("level", "epoch.2"), true), Posted::Refused(Refusal::StaleGeneration));
    let Some(Held::Values(held)) = mailbox.take_held() else { panic!("fresh held request was cancelled") };
    assert_eq!(held.values[0].context.generation(), Some("epoch.4"));
    assert_eq!(reports.snapshot()["u1"]["level"], json!(70));
    assert_eq!(reports.model().states[0].2.generation(), Some("epoch.4"));
}

#[test]
fn a_mapping_swap_preserves_unchanged_targets_and_refuses_retired_commands_once() {
    let (mailbox, reports) = fenced_up();
    let initial = crate::TargetGenerations { instance: "epoch.2".into(), targets: [("u1".into(), "epoch.2".into())].into_iter().collect() };
    let next = crate::TargetGenerations {
        instance: "epoch.3".into(),
        targets: [("u1".into(), "epoch.2".into()), ("u2".into(), "epoch.3".into())].into_iter().collect(),
    };
    mailbox.post_state(contextual("level", "epoch.2"), false);
    mailbox.post_command_with_context(None, call("commission"), None, None, RequestContext::new("epoch.2").unwrap());
    reports.replace_generations(&initial, next).unwrap();
    let changes = reports.take();
    assert_eq!(changes.answer_errors.len(), 1);
    assert_eq!(changes.answer_errors[0].context.generation(), Some("epoch.2"));
    assert!(matches!(mailbox.try_take(), Some(Work::Apply { .. })), "unchanged target work was discarded");
    assert!(mailbox.try_take().is_none(), "retired instance command survived");
    assert!(reports.take().answer_errors.is_empty(), "retired command was refused twice");
}

#[test]
fn fenced_momentary_commands_require_current_target_or_instance_context_but_reads_do_not() {
    let (mailbox, _reports) = fenced_up();
    assert_eq!(
        mailbox.post_command(Some("u1".into()), call("pulse"), None, None),
        Posted::Refused(Refusal::StaleGeneration),
        "fenced momentary command admitted without context"
    );
    assert_eq!(
        mailbox.post_command_with_context(None, call("commission"), None, None, RequestContext::new("epoch.1").unwrap()),
        Posted::Refused(Refusal::StaleGeneration)
    );
    assert_eq!(
        mailbox.post_command_with_context(Some("unknown".into()), call("pulse"), None, None, RequestContext::new("epoch.2").unwrap()),
        Posted::Refused(Refusal::StaleGeneration)
    );
    assert_eq!(mailbox.post_read(ReadKey::Refresh(None), None, None, None), Posted::Queued);
    assert_eq!(
        mailbox.post_command_with_context(Some("u1".into()), call("pulse"), None, None, RequestContext::new("epoch.2").unwrap()),
        Posted::Queued
    );
}

fn call(command: &str) -> CommandCall {
    CommandCall { command: command.into(), params: PropertyMap::new() }
}

fn up() -> Arc<Mailbox> {
    let mailbox = Mailbox::new();
    mailbox.connected();
    mailbox
}

/// Everything `take` would hand the worker now, in order.
fn drain(mailbox: &Mailbox) -> Vec<Work> {
    let mut taken = Vec::new();
    while let Some(work) = mailbox.try_take() {
        mailbox.applied(false);
        taken.push(work);
    }
    taken
}

/// The (target, property, value) of each value in `work`'s applies.
fn applied(work: &[Work]) -> Vec<(String, String, Value)> {
    work.iter()
        .flat_map(|w| match w {
            Work::Apply { values, .. } => values.iter().map(|v| (v.target.clone(), v.property.clone(), v.value.clone())).collect(),
            _ => Vec::new(),
        })
        .collect()
}

fn held_values(mailbox: &Mailbox) -> Vec<HeldValues> {
    let mut held = Vec::new();
    while let Some(h) = mailbox.take_held() {
        if let Held::Values(v) = h {
            mailbox.applied(false);
            held.push(v);
        }
    }
    held
}

/// A new mailbox counts the device down until the first connect: state is held, a momentary
/// command refused, a read dropped (mqtt_ac re-review C10).
#[test]
fn a_new_mailbox_is_down_until_the_first_connect() {
    let mailbox = Mailbox::new();
    assert_eq!(mailbox.post_state(value("u1", "power", json!(true)), false), Posted::Held);
    assert_eq!(mailbox.post_command(Some("u1".into()), call("reset"), None, None), Posted::Refused(Refusal::DeviceDown));
    assert_eq!(mailbox.post_read(ReadKey::Refresh(None), None, None, None), Posted::Dropped);
    assert!(mailbox.try_take().is_none(), "disconnected workers take no work");
    mailbox.connected();
    assert!(mailbox.take_held().is_some(), "the held value stays in the mailbox until reconnect");
}

/// Held state keeps the latest value per (target, property), in the order the values were last
/// set; the catch-up takes it a target at a time, its values together.
#[test]
fn held_state_keeps_the_latest_value_per_key_in_the_order_last_set() {
    let mailbox = Mailbox::new();
    mailbox.post_state(value("u1", "power", json!(true)), false);
    mailbox.post_state(value("u2", "temp", json!(20)), false);
    mailbox.post_state(value("u1", "temp", json!(21)), false);
    mailbox.post_state(value("u1", "power", json!(false)), false);
    mailbox.connected();
    let held = held_values(&mailbox);
    let groups: Vec<(String, Vec<(String, Value)>)> =
        held.iter().map(|h| (h.target.clone(), h.values.iter().map(|v| (v.property.clone(), v.value.clone())).collect())).collect();
    assert_eq!(
        groups,
        vec![
            ("u2".to_owned(), vec![("temp".to_owned(), json!(20))]),
            ("u1".to_owned(), vec![("temp".to_owned(), json!(21)), ("power".to_owned(), json!(false))])
        ]
    );
}

/// A value posted after the device is back replaces its held one, which is never applied (mqtt_ac
/// re-review C3).
#[test]
fn a_value_posted_after_the_return_replaces_its_held_one() {
    let mailbox = Mailbox::new();
    mailbox.post_state(value("u1", "temp", json!(20)), false);
    mailbox.connected();
    mailbox.post_state(value("u1", "temp", json!(22)), false);
    assert!(held_values(&mailbox).is_empty(), "a held value superseded after the return was still taken as held");
    assert_eq!(applied(&drain(&mailbox)), vec![("u1".into(), "temp".into(), json!(22))]);
}

/// A held value past its deadline (its request's MQTT message expiry) is dropped, never applied,
/// and counted for the recovery line.
#[test]
fn a_held_value_past_its_deadline_is_dropped() {
    let mailbox = Mailbox::new();
    let mut late = value("u1", "temp", json!(22));
    late.deadline = Some(Instant::now() - Duration::from_millis(1));
    let mut timely = value("u1", "power", json!(true));
    timely.deadline = Some(Instant::now() + Duration::from_secs(60));
    mailbox.post_state(late, false);
    mailbox.post_state(timely, false);
    mailbox.connected();
    let held = held_values(&mailbox);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].values.iter().map(|v| v.property.as_str()).collect::<Vec<_>>(), ["power"], "a value past its deadline was applied");
    assert_eq!(mailbox.take_expired(), 1, "the expired value was not counted");
}

/// While up, a target's waiting values are taken together for one `apply` — but not past a
/// command for that target, which keeps its place after them.
#[test]
fn a_targets_values_are_taken_together_up_to_a_command_for_it() {
    let mailbox = up();
    mailbox.post_target(vec![value("tv", "power", json!(true)), value("tv", "input", json!("hdmi1"))]);
    mailbox.post_state(value("amp", "volume", json!(30)), false);
    mailbox.post_command(Some("tv".into()), call("learn"), None, None);
    mailbox.post_state(value("tv", "volume", json!(10)), false);
    let work = drain(&mailbox);
    let shape: Vec<String> = work
        .iter()
        .map(|w| match w {
            Work::Apply { target, values, .. } => {
                format!("{target}:{}", values.iter().map(|v| v.property.as_str()).collect::<Vec<_>>().join("+"))
            }
            Work::Execute { call, .. } => call.command.clone(),
            Work::Answer { target, .. } => format!("answer {target}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(shape, ["tv:power+input", "amp:volume", "learn", "tv:volume", "answer tv"], "the target answer follows its last write");
}

#[test]
fn r1_target_packet_batches_without_copy_pins() {
    let mailbox = up();
    mailbox.post_target(vec![value("tv", "power", json!(true)), value("tv", "input", json!("hdmi1"))]);
    assert!(mailbox.locked().copies.is_empty(), "target packets leave no property copy pins");
    assert!(
        matches!(mailbox.try_take(), Some(Work::Apply { values, .. }) if values.len() == 2),
        "one target packet makes one atomic apply"
    );
}

/// A retraction removes the request wherever it is: waiting, held, in flight.
#[test]
fn a_retraction_removes_the_request_everywhere() {
    let mailbox = Mailbox::new();
    mailbox.post_state(value("u1", "temp", json!(22)), false);
    mailbox.retract("u1", "temp");
    mailbox.connected();
    assert!(held_values(&mailbox).is_empty(), "a retracted held value was applied");

    mailbox.post_state(value("u1", "power", json!(true)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.retract("u1", "power");
    mailbox.applied(true);
    assert!(mailbox.unproven_since().is_none(), "a value retracted in flight became unproven");
    mailbox.disconnected();
    mailbox.connected();
    assert!(held_values(&mailbox).is_empty(), "a value retracted in flight was held again");
}

/// A momentary command is queued while the device is up, refused while it is down; past
/// `MOMENTARY_CAP` waiting, refused; those waiting when the device goes down are refused and
/// returned to be reported. Reads are coalesced while up, dropped while down.
#[test]
fn momentary_commands_and_reads() {
    let mailbox = up();
    for _ in 0..MOMENTARY_CAP {
        assert_eq!(mailbox.post_command(None, call("pulse"), None, None), Posted::Queued);
    }
    assert_eq!(
        mailbox.post_command(None, call("pulse"), None, None),
        Posted::Refused(Refusal::QueueFull),
        "a momentary command past the cap was queued"
    );
    let reply = ReplyTo::new("R/Event/i", None);
    assert_eq!(mailbox.post_read(ReadKey::Refresh(Some("u1".into())), None, Some(reply.clone()), None), Posted::Queued);
    assert_eq!(mailbox.post_read(ReadKey::Refresh(Some("u1".into())), None, Some(reply.clone()), None), Posted::Queued);
    let unanswered = mailbox.disconnected().unanswered;
    assert_eq!(unanswered.iter().filter(|u| u.momentary).count(), MOMENTARY_CAP, "the waiting momentary commands were not refused");
    let reads: Vec<&Unanswered> = unanswered.iter().filter(|u| !u.momentary).collect();
    assert_eq!(reads.len(), 1, "the reads were not coalesced");
    assert_eq!(reads[0].replies.len(), 2, "a coalesced read lost a reply");
    assert!(mailbox.try_take().is_none(), "a momentary command or read survived the disconnect");
    assert_eq!(mailbox.post_command(None, call("pulse"), None, None), Posted::Refused(Refusal::DeviceDown));
    assert_eq!(mailbox.connected(), MOMENTARY_CAP as u32 + 1, "the refusals of the outage were not counted");
}

/// A momentary command still waiting at its deadline (its message expiry) is handed over as
/// expired — to be reported and answered — never run.
#[test]
fn a_momentary_command_past_its_deadline_is_dropped() {
    let mailbox = up();
    mailbox.post_command(None, call("late"), None, Some(Instant::now() - Duration::from_millis(1)));
    mailbox.post_command(None, call("timely"), None, Some(Instant::now() + Duration::from_secs(60)));
    let commands: Vec<String> = drain(&mailbox)
        .into_iter()
        .filter_map(|w| match w {
            Work::Execute { call, .. } => Some(call.command),
            Work::Expired { call, .. } => Some(format!("expired {}", call.command)),
            _ => None,
        })
        .collect();
    assert_eq!(commands, ["expired late", "timely"], "a momentary command past its deadline was run");
}

/// A write to an unacknowledged device stays unproven until a later probe or read; if the link
/// dies first it is held again — ahead of what waits, in the order written — unless a newer value
/// for its key waits (mqtt_lutron, mqtt_ynca; the fleet's F5).
#[test]
fn unproven_writes_are_held_again_unless_a_newer_value_waits() {
    let mailbox = up();
    mailbox.post_state(value("a", "level", json!(10)), false);
    mailbox.post_state(value("b", "level", json!(20)), false);
    for _ in 0..2 {
        assert!(mailbox.try_take().is_some());
        mailbox.applied(true);
    }
    assert!(mailbox.unproven_since().is_some());
    mailbox.post_state(value("b", "level", json!(25)), false);
    mailbox.post_state(value("c", "level", json!(30)), false);
    mailbox.disconnected();
    mailbox.connected();
    let held = held_values(&mailbox);
    let order: Vec<(String, Value)> = held.iter().flat_map(|h| h.values.iter().map(|v| (v.target.clone(), v.value.clone()))).collect();
    assert_eq!(order, vec![("a".into(), json!(10)), ("b".into(), json!(25)), ("c".into(), json!(30))], "the held-again order is wrong");

    // Proven: nothing is held again.
    let mailbox = up();
    mailbox.post_state(value("a", "level", json!(10)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    mailbox.proven();
    mailbox.disconnected();
    mailbox.connected();
    assert!(held_values(&mailbox).is_empty(), "a proven write was held again");
}

/// Replacing an unproven value keeps the oldest outstanding proof deadline: a stream of writes to
/// one property, each replacing the last before it was proven, must not postpone the busy probe
/// for good (review C5).
#[test]
fn replacing_an_unproven_value_keeps_the_oldest_proof_deadline() {
    let mailbox = up();
    mailbox.post_state(value("a", "level", json!(1)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    let first = mailbox.unproven_since().expect("the write is unproven");
    std::thread::sleep(Duration::from_millis(20));
    mailbox.post_state(value("a", "level", json!(2)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    assert_eq!(mailbox.unproven_since(), Some(first), "a newer write of the same key reset the proof deadline");
    mailbox.proven();
    assert_eq!(mailbox.unproven_since(), None);
}

/// A value the worker took and could not apply, the link lost, is held again for the next link.
#[test]
fn a_value_in_flight_when_the_link_dies_is_held_again() {
    let mailbox = up();
    mailbox.post_state(value("a", "level", json!(10)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.disconnected();
    mailbox.connected();
    assert_eq!(held_values(&mailbox).len(), 1, "the value in flight was lost with the link");
}

/// A value the broker replayed as retained is checked by the conflict rule, like a held one —
/// each value on its own: a live value taken with a replayed one for the same target is not
/// (review MINOR 3).
#[test]
fn a_replayed_value_is_checked_on_its_own() {
    let mailbox = up();
    mailbox.post_state(value("a", "level", json!(10)), true);
    mailbox.post_state(value("a", "mode", json!("cool")), false);
    mailbox.post_state(value("b", "level", json!(20)), false);
    let checks: Vec<(String, Check)> = drain(&mailbox)
        .iter()
        .flat_map(|w| match w {
            Work::Apply { values, .. } => values.iter().map(|v| (v.property.clone(), v.check)).collect(),
            _ => Vec::new(),
        })
        .collect();
    let replayed = Check { replayed: true, held: false };
    assert_eq!(
        checks,
        [("level".to_owned(), replayed), ("mode".to_owned(), Check::default()), ("level".to_owned(), Check::default())],
        "the checks are not each value's own"
    );
    // Held while down, and held again at a disconnect: checked as held.
    let mailbox = Mailbox::new();
    mailbox.post_state(value("a", "level", json!(1)), false);
    mailbox.connected();
    let Some(Held::Values(held)) = mailbox.take_held() else { panic!("nothing held") };
    assert_eq!(held.values[0].check, Check { replayed: false, held: true });
}

/// A config is the latest per target, held while the device is down; one naming a feedback mode
/// overrides the driver's for that target at once.
#[test]
fn configs_are_the_latest_per_target_and_may_set_the_feedback() {
    let mailbox = Mailbox::new();
    mailbox.post_config("tv", Some(json!({"code": "a"})));
    mailbox.post_config("tv", Some(json!({"code": "b", "feedback": "assumed"})));
    mailbox.connected();
    let mut configs = Vec::new();
    while let Some(held) = mailbox.take_held() {
        if let Held::Config { target, config, .. } = &held {
            mailbox.configured(target, config.as_ref());
        }
        configs.push(held);
    }
    assert_eq!(
        configs,
        vec![Held::Config {
            context: RequestContext::default(),
            target: "tv".into(),
            config: Some(json!({"code": "b", "feedback": "assumed"}))
        }]
    );
    assert_eq!(mailbox.feedback("tv", Feedback::Observed), Feedback::Assumed);
    mailbox.post_config("tv", None);
    let Some(Work::Configure { target, config, .. }) = mailbox.try_take() else { panic!("no configure") };
    mailbox.configured(&target, config.as_ref());
    assert_eq!(mailbox.feedback("tv", Feedback::Observed), Feedback::Observed, "a retracted config kept its feedback override");
}

/// A value retracted, replaced or past its deadline while the worker read the device is not
/// applied when the read returns; one still as it was is (review C8).
#[test]
fn a_value_retracted_replaced_or_expired_during_a_read_is_dropped() {
    let mailbox = up();
    let mut late = value("u1", "c", json!(3));
    late.deadline = Some(Instant::now() + Duration::from_millis(30));
    for v in [value("u1", "a", json!(1)), value("u1", "b", json!(2)), late, value("u1", "d", json!(4))] {
        mailbox.post_state(v, true);
    }
    let Some(Work::Apply { values, .. }) = mailbox.try_take() else { panic!("nothing taken") };
    // Meanwhile: a retracted, b replaced, c past its deadline.
    mailbox.retract("u1", "a");
    mailbox.post_state(value("u1", "b", json!(20)), false);
    std::thread::sleep(Duration::from_millis(40));
    let kept = mailbox.revalidate(values);
    assert_eq!(kept.iter().map(|v| v.property.as_str()).collect::<Vec<_>>(), ["d"], "a value changed during the read was kept");
    assert_eq!(mailbox.take_expired(), 1, "the value past its deadline was not counted");
}

/// A target's config goes before its values: held, every config is taken before any value; while
/// up, a waiting config of a target is taken before that target's values (review M4: a code set
/// replayed after its value reached `apply` second).
#[test]
fn a_targets_config_goes_before_its_values() {
    // Every held config before any held value — another target's too.
    let mailbox = Mailbox::new();
    mailbox.post_state(value("tv", "power", json!(true)), false);
    mailbox.post_state(value("ir", "power", json!(true)), false);
    mailbox.post_config("ir", Some(json!({"code_set": "lg"})));
    mailbox.connected();
    let first = mailbox.take_held();
    assert!(
        matches!(first, Some(Held::Config { ref target, .. }) if target == "ir"),
        "a held value went before the held config: {first:?}"
    );
    mailbox.applied(false);

    let mailbox = up();
    mailbox.post_state(value("ir", "power", json!(true)), false);
    mailbox.post_state(value("tv", "power", json!(true)), false);
    mailbox.post_config("ir", Some(json!({"code_set": "lg"})));
    let order: Vec<String> = drain(&mailbox)
        .iter()
        .map(|w| match w {
            Work::Apply { target, .. } => format!("apply {target}"),
            Work::Configure { target, .. } => format!("configure {target}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(order, ["configure ir", "apply ir", "apply tv"], "a target's value went before its waiting config");
}

/// A config's feedback override takes effect once `configure` has taken it — not at the post, and
/// not when `configure` refused it (review, mailbox.rs:394).
#[test]
fn a_configs_feedback_override_is_committed_when_configure_takes_it() {
    let mailbox = up();
    mailbox.post_config("tv", Some(json!({"feedback": "assumed"})));
    assert_eq!(mailbox.feedback("tv", Feedback::Observed), Feedback::Observed, "the override took effect before configure took it");
    let Some(Work::Configure { target, config, .. }) = mailbox.try_take() else { panic!("no configure") };
    mailbox.configured(&target, config.as_ref());
    assert_eq!(mailbox.feedback("tv", Feedback::Observed), Feedback::Assumed, "the override did not take effect when configure took it");
    mailbox.post_config("tv", None);
    assert!(mailbox.try_take().is_some());
    mailbox.failed();
    assert_eq!(mailbox.feedback("tv", Feedback::Observed), Feedback::Assumed, "a retraction configure refused removed the override");
}

/// Nothing is logged while the mailbox's lock is held.
#[test]
fn nothing_is_logged_under_the_mailbox_lock() {
    use std::cell::Cell;
    use std::rc::Rc;

    let mailbox = up();
    let (under_lock, events) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let _watch = {
        let (mailbox, under_lock, events) = (mailbox.clone(), under_lock.clone(), events.clone());
        crate::test_support::watch(move |_| {
            events.set(events.get() + 1);
            if mailbox.inner.try_lock().is_err() {
                under_lock.set(under_lock.get() + 1);
            }
        })
    };
    for _ in 0..MOMENTARY_CAP + 2 {
        mailbox.post_command(None, call("pulse"), None, None);
    }
    mailbox.disconnected();
    mailbox.post_command(None, call("pulse"), None, None);
    let mut late = value("u1", "temp", json!(1));
    late.deadline = Some(Instant::now() - Duration::from_millis(1));
    mailbox.connected();
    mailbox.post_state(late.clone(), false);
    let _ = mailbox.try_take();
    mailbox.disconnected();
    mailbox.post_state(late, false);
    mailbox.connected();
    let _ = mailbox.take_held();
    assert!(events.get() >= 5, "the mailbox logged nothing, so this test proves nothing");
    assert_eq!(under_lock.get(), 0, "the mailbox logged while holding its lock");
}

/// The first refusal of an outage is an INFO `command_refused`, the rest DEBUG.
#[test]
fn the_first_refusal_of_an_outage_is_info_and_the_rest_debug() {
    let log = Capture::start();
    let mailbox = Mailbox::new();
    for _ in 0..3 {
        mailbox.post_command(None, call("pulse"), None, None);
    }
    let refused = log.of_kind("command_refused");
    let levels: Vec<tracing::Level> = refused.iter().map(|r| r.level).collect();
    assert_eq!(levels, [tracing::Level::INFO, tracing::Level::DEBUG, tracing::Level::DEBUG]);
}

/// `take` waits for a post, and a post never waits.
#[tokio::test]
async fn take_waits_for_a_post_and_a_post_never_waits() {
    let mailbox = up();
    let taker = tokio::spawn({
        let mailbox = mailbox.clone();
        async move { mailbox.take().await }
    });
    tokio::task::yield_now().await;
    assert!(!taker.is_finished());
    mailbox.post_state(value("u1", "power", json!(true)), false);
    let work = tokio::time::timeout(Duration::from_secs(5), taker).await.expect("take did not wake").unwrap();
    assert!(matches!(work, Work::Apply { .. }));
}

/// A read queued when the device goes down is refused — on `Error`, as every command's failure —
/// whether or not it named a response topic (re-gate minor: one with no response topic was
/// dropped silently).
#[test]
fn a_read_with_no_response_topic_is_refused_at_a_disconnect() {
    let mailbox = up();
    assert_eq!(mailbox.post_read(ReadKey::Refresh(Some("u1".into())), None, None, None), Posted::Queued);
    let unanswered = mailbox.disconnected().unanswered;
    assert_eq!(unanswered.len(), 1, "a read with no response topic was dropped silently at a disconnect");
    assert_eq!((unanswered[0].command.as_str(), unanswered[0].replies.len()), ("refresh", 0));
}

/// In the catch-up a target's config goes before its held values whatever its own `held` flag: a
/// newer config that arrived during the catch-up waits as not held, and still goes first (the R1
/// re-gate's R5: only held configs went first, and the held value went before its setup).
#[test]
fn a_targets_config_goes_before_its_held_values_whatever_its_held_flag() {
    let mailbox = Mailbox::new();
    let _ = mailbox.post_config("b", Some(json!({"port": 1})));
    let _ = mailbox.post_state(value("b", "level", json!(40)), true);
    mailbox.connected();
    let _ = mailbox.post_config("b", Some(json!({"port": 2})));
    match mailbox.take_held() {
        Some(Held::Config { target, config, .. }) => assert_eq!((target.as_str(), config), ("b", Some(json!({"port": 2})))),
        other => panic!("b's held value went before its config: {other:?}"),
    }
}

/// A retraction leaves a write the device has not proven unproven: the link's loss before proof
/// holds it again (re-gate 4 minor 7: the Store retracts on the assumed State, before any proof,
/// and the re-hold was off).
#[test]
fn a_retraction_keeps_an_unproven_write_held_again() {
    let mailbox = up();
    mailbox.post_state(value("u1", "temp", json!(22)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    assert!(mailbox.retract("u1", "temp"), "the retraction did not see the unproven write");
    mailbox.disconnected();
    mailbox.connected();
    assert_eq!(held_values(&mailbox).len(), 1, "a retraction dropped an unproven write: it was not held again");
}

/// A write held again at a link's loss, before proof, is still the device's unproven write: a
/// retraction that arrives then — the Store confirming the assumed State it published — neither
/// drops it nor says it is settled; it is applied on the next link (Codex final gate 5: the re-hold
/// made it an ordinary waiting value, and the delayed confirmation deleted it).
#[test]
fn a_retraction_after_the_re_hold_keeps_the_unproven_write() {
    let mailbox = up();
    mailbox.post_state(value("u1", "temp", json!(22)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    let _ = mailbox.disconnected();
    assert!(mailbox.retract("u1", "temp"), "a retraction after the re-hold took the unproven write for settled");
    mailbox.connected();
    let held = held_values(&mailbox);
    assert_eq!(held.len(), 1, "a retraction after the re-hold dropped the unproven write: it was never applied again");
    // A newer request replaces it, as any request does.
    let _ = mailbox.disconnected();
    mailbox.post_state(value("u1", "temp", json!(25)), false);
    mailbox.connected();
    let held = held_values(&mailbox);
    assert_eq!(held[0].values[0].value, json!(25), "a newer request did not replace the re-held write");
}

/// An identical retained replay of a write held again before proof is that write still: a
/// retraction while the device is down — the Store confirming the assumed State — keeps it, and it
/// is applied on recovery (second final gate 2: the replay erased the provenance).
#[test]
fn an_identical_replay_keeps_a_re_held_writes_proof_obligation() {
    let mailbox = up();
    mailbox.post_state(value("u1", "level", json!(40)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    let _ = mailbox.disconnected();
    mailbox.post_state(value("u1", "level", json!(40)), true);
    assert!(mailbox.retract("u1", "level"), "a replay over the re-held write lost its proof obligation");
    mailbox.connected();
    assert_eq!(held_values(&mailbox).len(), 1, "the re-held write was dropped by a replay and a retraction: never applied again");
}

/// A live target-level write drops each property's replay pin, as a live property write does: a
/// later replay of the old value is decided against its own basis, not the first replay's (second
/// final gate 3).
#[test]
fn a_target_level_write_drops_the_replay_pin() {
    let mailbox = up();
    let basis = |before: i64| Basis { at: Instant::now(), before: Some(json!(before)) };
    let mut first = value("u1", "level", json!(22));
    first.basis = Some(basis(20));
    mailbox.post_state(first, true);
    let _ = mailbox.try_take();
    mailbox.failed();
    mailbox.post_target(vec![value("u1", "level", json!(24))]);
    let _ = mailbox.try_take();
    mailbox.applied(false);
    let mut again = value("u1", "level", json!(22));
    again.basis = Some(basis(24));
    mailbox.post_state(again, true);
    assert!(matches!(mailbox.try_take(), Some(Work::Answer { .. })), "the queued answer precedes the replay");
    mailbox.answered("u1");
    let Some(Work::Apply { values, .. }) = mailbox.try_take() else { panic!("nothing taken") };
    assert_eq!(
        values[0].basis.as_ref().and_then(|b| b.before.clone()),
        Some(json!(24)),
        "a replay after a live target-level write was decided against the old pinned basis"
    );
}

/// A write held again before proof, and the device still down.
fn re_held(level: i64) -> Arc<Mailbox> {
    let mailbox = up();
    mailbox.post_state(value("u1", "level", json!(level)), false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    let _ = mailbox.disconnected();
    mailbox
}

/// A live request of the same value as a re-held write is a new request: it replaces the held
/// one, with its own deadline and conflict policy — only a replay is that write still (confirming
/// review 1: the preservation caught live requests too, and kept an expired deadline).
#[test]
fn a_live_request_of_the_same_value_replaces_a_re_held_write() {
    let later = Instant::now() + Duration::from_secs(60);
    let mailbox = re_held(40);
    let mut live = value("u1", "level", json!(40));
    live.deadline = Some(later);
    mailbox.post_state(live, false);
    mailbox.connected();
    let held = held_values(&mailbox);
    assert_eq!(held[0].values[0].deadline, Some(later), "a live request of the same value kept the re-held write's deadline");
    let mailbox = re_held(40);
    let mut live = value("u1", "level", json!(40));
    live.conflict = Conflict::DeviceWins;
    mailbox.post_state(live, false);
    mailbox.connected();
    let held = held_values(&mailbox);
    assert_eq!(held[0].values[0].conflict, Conflict::DeviceWins, "a live request of the same value kept the re-held write's policy");
}

/// A re-held write that expires during its conflict read leaves unapplied: its assumption is
/// withdrawn, as at any other expiry (the confirming review's minor).
#[test]
fn a_re_held_write_expiring_during_its_conflict_read_is_abandoned() {
    let mailbox = up();
    let mut write = value("u1", "level", json!(40));
    write.deadline = Some(Instant::now() + Duration::from_millis(30));
    mailbox.post_state(write, false);
    assert!(mailbox.try_take().is_some());
    mailbox.applied(true);
    let _ = mailbox.disconnected();
    mailbox.connected();
    let Some(Held::Values(held)) = mailbox.take_held() else { panic!("nothing held") };
    std::thread::sleep(Duration::from_millis(50));
    assert!(mailbox.revalidate(held.values).is_empty(), "a value past its deadline survived the conflict read");
    assert_eq!(
        mailbox.take_abandoned(),
        vec![("u1".to_owned(), "level".to_owned())],
        "a re-held write expiring during its conflict read was not abandoned"
    );
}

/// A device's stop answers what waits for it (multi-device spec §4.4 step 2): every waiting state
/// value is handed over to be answered — the momentary commands are the disconnect's — and the
/// mailbox is left with none.
#[test]
fn a_stop_drains_the_waiting_values() {
    let mailbox = Mailbox::new();
    assert_eq!(mailbox.post_state(value("u1", "power", json!(true)), false), Posted::Held);
    assert_eq!(mailbox.post_config("u1", Some(json!({"zone": 1}))), Posted::Held);
    assert_eq!(mailbox.post_state(value("u2", "level", json!(4)), true), Posted::Held);
    let drained = mailbox.drain_values();
    let keys: Vec<(String, String)> = drained.iter().map(|v| (v.target.clone(), v.property.clone())).collect();
    assert_eq!(keys, vec![("u1".to_owned(), "power".to_owned()), ("u2".to_owned(), "level".to_owned())]);
    assert!(mailbox.drain_values().is_empty(), "a value was left waiting");
    assert!(matches!(mailbox.take_held(), Some(Held::Config { .. })), "the drain took the config too");
}

/// A failed instance holds its property requests with no worker to take them (multi-device spec
/// §4.3): the session sweeps those past their deadline, as a worker's take would drop them.
#[test]
fn a_sweep_drops_the_held_values_past_their_deadline() {
    let mailbox = Mailbox::new();
    let mut past = value("u1", "power", json!(true));
    past.deadline = Some(Instant::now() - Duration::from_millis(1));
    let mut later = value("u1", "level", json!(3));
    later.deadline = Some(Instant::now() + Duration::from_secs(60));
    mailbox.post_state(past, false);
    mailbox.post_state(later, false);
    assert_eq!(mailbox.sweep_expired(), 1, "the value past its deadline was not swept");
    assert_eq!(mailbox.take_expired(), 1, "the swept value was not counted");
    let left = held_values(&mailbox);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].values.iter().map(|v| v.property.as_str()).collect::<Vec<_>>(), vec!["level"]);
}

#[test]
fn r1_scene_answers_follow_every_write_in_queue_order() {
    let mailbox = up();
    for index in 0..20 {
        let target = index.to_string();
        for level in [1, 2, 3] {
            mailbox.post_target(vec![value(&target, "level", json!(level))]);
        }
    }
    for index in 0..20 {
        assert!(
            matches!(mailbox.try_take(), Some(Work::Apply { target, values }) if target == index.to_string() && values[0].value == 3),
            "all scene writes run before the first answer"
        );
        mailbox.applied(false);
    }
    for index in 0..20 {
        let work = mailbox.try_take().expect("every quiet scene target earns an answer");
        assert!(matches!(work, Work::Answer { target, .. } if target == index.to_string()), "each target gets one answer in queue order");
        mailbox.answered(&index.to_string());
    }
    assert!(mailbox.try_take().is_none(), "a burst earns one answer per target");
}

#[tokio::test]
async fn r1_last_retraction_and_expiry_wake_waiting_worker() {
    for retract in [true, false] {
        let mailbox = up();
        let mut request = value("t", "f", json!(1));
        if !retract {
            request.deadline = Some(Instant::now());
        }
        let mut sleeper = std::pin::pin!(mailbox.take());
        tokio::select! {
            biased;
            _ = &mut sleeper => panic!("take on an empty mailbox must sleep"),
            _ = std::future::ready(()) => {}
        }
        mailbox.post_target(vec![request]);
        if retract {
            mailbox.retract("t", "f");
        }
        let work = tokio::time::timeout(Duration::from_millis(100), sleeper).await;
        assert!(matches!(work, Ok(Work::Answer { .. })), "expiry or retraction wakes take for its answer");
    }
}

#[test]
fn try_take_returns_the_owed_answer_when_the_last_state_expires() {
    let mailbox = up();
    let mut request = value("t", "f", json!(1));
    request.deadline = Some(Instant::now());
    mailbox.post_target(vec![request]);

    let work = mailbox.try_take();
    assert!(matches!(work, Some(Work::Answer { ref target, .. }) if target == "t"), "first take after expiry returned {work:?}");
    assert_eq!(mailbox.take_expired(), 1);
    mailbox.answered("t");
    assert!(mailbox.try_take().is_none());
}

#[test]
fn r1_committed_displacements_and_expiry_keep_the_original_id() {
    let mailbox = up();
    let reports = crate::reports::Reports::new();
    mailbox.bind_reports(&reports);
    let mut old = value("t", "f", json!(1));
    old.context = RequestContext::default().with_request_id(Some(&"f".repeat(64))).unwrap();
    let mut fresh = old.clone();
    fresh.context = RequestContext::default().with_request_id(Some(&"a".repeat(64))).unwrap();
    fresh.deadline = Some(Instant::now());
    mailbox.post_target(vec![old.clone(), value("t", "other", json!(2))]);
    mailbox.post_target(vec![old.clone()]);
    assert!(reports.take().answer_errors.is_empty(), "same-id redelivery emits no displacement");
    mailbox.post_target(vec![fresh.clone()]);
    let errors = reports.take().answer_errors;
    assert_eq!(errors.len(), 1, "committed partial replacement emits one superseded error");
    assert_eq!(errors[0].context.request_id(), old.context.request_id(), "displacement keeps old identity");
    mailbox.try_take();
    let errors = reports.take().answer_errors;
    assert_eq!(errors.len(), 1, "expiry emits exactly one refusal");
    assert_eq!(errors[0].context.request_id(), fresh.context.request_id(), "expiry keeps the expiring identity");
}

#[test]
fn r1_default_obligations_are_authority_only() {
    let mailbox = up();
    for n in 0..32 {
        let mut req = value("t", &format!("f{n}"), json!(n));
        req.context = RequestContext::default().with_request_id(Some(&format!("{n:064x}"))).unwrap();
        mailbox.post_target(vec![req]);
    }
    let inner = mailbox.locked();
    assert_eq!(inner.owed.len(), 1, "all arbitrary fields share one authority obligation");
    assert!(inner.owed_requests.is_empty(), "ordinary bridges retain zero per-field IDs");
    assert!(inner.owed["t"].context().request_id().is_none(), "ordinary authority drops request identity");
}

#[test]
fn r1_disconnected_answers_coalesce_by_admission_order() {
    let mailbox = up();
    let reports = crate::reports::Reports::new();
    mailbox.bind_reports(&reports);
    struct Fields;
    impl crate::AnswerObserver for Fields {
        fn answered_fields(&self) -> &[&str] {
            &["a", "b", "c"]
        }
        fn on_answer(&mut self, _: &str, _: &[(&str, &str)]) {}
        fn on_merge(&mut self, _: &str, _: &[&str]) -> bool {
            false
        }
        fn on_target_reset(&mut self, _: &str) {}
        fn format_state_properties(&self, _: &str) -> Vec<(String, String)> {
            vec![]
        }
    }
    mailbox.install_observer(&reports, Some(Box::new(Fields)));
    reports.state("t", Default::default(), false);
    let post = |field, digit: &str| {
        let mut v = value("t", field, json!(1));
        v.context = RequestContext::default().with_request_id(Some(&digit.repeat(64))).unwrap();
        mailbox.post_target(vec![v]);
    };
    post("a", "f");
    post("b", "f");
    mailbox.try_take();
    mailbox.applied(false);
    assert!(matches!(mailbox.try_take(), Some(Work::Answer { .. })), "first answer can be detached");
    post("a", "d");
    mailbox.retract("t", "a");
    post("a", "b");
    mailbox.disconnected();
    post("c", "a");
    assert!(mailbox.try_take().is_none(), "nothing dispatches during a device outage");
    mailbox.connected();
    assert!(matches!(mailbox.take_held(), Some(Held::Values(h)) if h.values.len()==2), "held writes stay ahead of all waiting answers");
    mailbox.applied(false);
    for _ in 0..3 {
        mailbox.connected();
        assert!(
            matches!(mailbox.try_take(),Some(Work::Answer { answered, .. }) if answered["a"].request_id == "b".repeat(64) && answered["b"].request_id == "f".repeat(64) && answered["c"].request_id == "a".repeat(64)),
            "flaps preserve latest opaque ID per field including disjoint writes"
        );
        mailbox.disconnected();
    }
    mailbox.connected();
    assert!(matches!(mailbox.try_take(), Some(Work::Answer { .. })), "one final answer survives the flaps");
    mailbox.answered("t");
    assert!(mailbox.try_take().is_none(), "successful completion discharges all merged marks");
}
