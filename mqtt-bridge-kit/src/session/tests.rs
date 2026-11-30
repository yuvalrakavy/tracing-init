//! The session on its own, against FakeBroker: what it does with a publish rumqttc refuses.

use std::sync::Arc;
use std::time::Duration;

use mqtt_test_broker::FakeBroker;

use super::*;

#[test]
fn headerless_public_parsing_never_adopts_an_unrelated_ambient_trace() {
    use opentelemetry::trace::TracerProvider;
    use tracing_subscriber::prelude::*;
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
    let subscriber = tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(provider.tracer("parser-test")));
    tracing::subscriber::with_default(subscriber, || {
        let unrelated = tracing::info_span!("unrelated_application_operation");
        let _entered = unrelated.enter();
        assert!(tracing_init::traceparent::current().is_some(), "test did not establish an actual unrelated OTel context");
        assert_eq!(wire::request_context(None).unwrap().traceparent(), None, "headerless parser adopted unrelated ambient trace");
        let properties = PublishProperties { response_topic: Some("Store/Event/replies".into()), ..Default::default() };
        let reply = crate::replies::ReplyTo::from_properties(Some(&properties), &Topics::new("T", "i").unwrap()).unwrap().unwrap();
        assert_eq!(reply.traceparent, None, "headerless reply adopted unrelated ambient trace");
    });
}

#[test]
fn builtin_assume_preserves_the_incoming_cause() {
    let rig = rig_on(1);
    let trace = "00-112233445566778899aabbccddeeff00-1234567890abcdef-01";
    let topic = rig.device.topics.command();
    let properties = PublishProperties { user_properties: vec![("traceparent".into(), trace.into())], ..Default::default() };
    let publish =
        Publish::new(topic.clone(), QoS::AtLeastOnce, br#"{"target":"t1","command":"assume","power":true}"#.to_vec(), Some(properties));
    route(&rig.device, &topic, &publish, Instant::now());
    assert_eq!(rig.device.reports.take().states[0].2.traceparent(), Some(trace));
}

#[test]
fn restricted_assume_requires_an_accepted_assumed_feedback_config() {
    use serde_json::json;

    let mut device = metadata_device();
    device.assume_policy = crate::AssumePolicy::ConfiguredAssumed;
    device.mailbox.connected();
    let topic = device.topics.command();
    let mut closed = true;
    let mut check_assume = |admitted, stage| {
        let payload = json!({"target":"t1", "command":"assume", "closed":closed}).to_string();
        let publish = Publish::new(topic.clone(), QoS::AtLeastOnce, payload, None);
        route(&device, &topic, &publish, Instant::now());
        let reported = device.reports.take();
        assert_eq!(reported.states.len(), usize::from(admitted), "{stage}");
        if admitted {
            assert!(reported.answer_errors.is_empty(), "{stage}");
            closed = !closed;
        } else {
            assert_eq!(reported.answer_errors.len(), 1, "{stage}");
            assert_eq!(reported.answer_errors[0].reason, Reason::Refused, "{stage}");
        }
    };
    let take_config = || assert!(matches!(device.mailbox.try_take(), Some(crate::mailbox::Work::Configure { .. })));
    let assumed = json!({"feedback":"assumed"});
    check_assume(false, "unknown target");
    device.mailbox.post_config("t1", Some(assumed.clone()));
    check_assume(false, "queued Config");
    take_config();
    check_assume(false, "Config in flight");
    device.mailbox.failed();
    check_assume(false, "rejected Config");
    device.mailbox.post_config("t1", Some(assumed.clone()));
    take_config();
    device.mailbox.configured("t1", Some(&assumed));
    check_assume(true, "accepted assumed feedback");

    let observed = json!({"feedback":"observed"});
    device.mailbox.post_config("t1", Some(observed.clone()));
    take_config();
    device.mailbox.failed();
    check_assume(true, "rejected replacement preserves the accepted Config");
    device.mailbox.post_config("t1", None);
    check_assume(true, "queued withdrawal preserves the accepted Config");
    take_config();
    device.mailbox.configured("t1", None);
    check_assume(false, "accepted withdrawal");

    for (config, stage) in [(observed, "accepted observed feedback"), (json!({}), "accepted Config without a feedback override")] {
        device.mailbox.post_config("t1", Some(assumed.clone()));
        take_config();
        device.mailbox.configured("t1", Some(&assumed));
        check_assume(true, "accepted assumed feedback before replacement");
        device.mailbox.post_config("t1", Some(config.clone()));
        take_config();
        device.mailbox.configured("t1", Some(&config));
        check_assume(false, stage);
    }
}

#[test]
fn an_original_trace_survives_the_request_queue_and_output_seal() {
    let trace = "00-112233445566778899aabbccddeeff00-1234567890abcdef-01";
    let properties = PublishProperties {
        user_properties: vec![("traceparent".into(), trace.into()), ("target-generation".into(), "epoch.1".into())],
        ..Default::default()
    };
    let context = wire::request_context(Some(&properties)).unwrap();
    let sealed = Out::new("DALI/Event/home".into(), false, b"reply".to_vec(), None, None).context(&context);
    assert_eq!(
        sealed.properties.user_properties.iter().find(|(key, _)| key == "traceparent").map(|(_, value)| value.as_str()),
        Some(trace),
        "original trace was lost before publication"
    );
}

#[test]
fn captured_absence_and_invalid_reply_overrides_clear_unrelated_ambient_causes() {
    let trace = "00-112233445566778899aabbccddeeff00-1234567890abcdef-01";
    let owned = crate::RequestContext::new("epoch.1").unwrap().with_traceparent(Some(trace));
    let oversized = "x".repeat(513);
    for parent in [None, Some("invalid"), Some(oversized.as_str())] {
        let reply = crate::replies::ReplyTo { topic: "R/Event/i".into(), correlation: None, traceparent: parent.map(str::to_owned) };
        let mut ambient = Out::new(reply.topic.clone(), false, vec![], None, None);
        ambient.properties.user_properties.push(("traceparent".into(), trace.into()));
        let sealed = ambient.context(&reply.context(&owned));
        assert!(!sealed.properties.user_properties.iter().any(|(key, _)| key == "traceparent"), "reply inherited another caller's trace");
        assert!(sealed.properties.user_properties.iter().any(|(key, value)| key == "target-generation" && value == "epoch.1"));
    }
}

#[test]
fn coalesced_read_refusals_preserve_each_callers_trace_and_absence() {
    use crate::{
        mailbox::{ReadKey, Work},
        replies::ReplyTo,
    };
    let first = "00-112233445566778899aabbccddeeff00-1234567890abcdef-01";
    let second = "00-222233445566778899aabbccddeeff00-1234567890abcdef-01";
    let mailbox = Mailbox::new();
    mailbox.connected();
    for (index, parent) in [Some(first), Some(second), None].into_iter().enumerate() {
        let context = crate::RequestContext::new("epoch.1").unwrap().with_traceparent(parent);
        let reply = ReplyTo { topic: format!("reply/{index}"), correlation: None, traceparent: parent.map(str::to_owned) };
        mailbox.post_read_with_context(ReadKey::Refresh(None), None, Some(reply), None, context);
    }
    let Work::Read { replies, context, .. } = mailbox.try_take().unwrap() else {
        panic!("reads did not coalesce");
    };
    assert_eq!(replies.len(), 3);
    assert!(mailbox.try_take().is_none());
    for (reply, parent) in replies.iter().zip([Some(first), Some(second), None]) {
        assert_eq!(reply.context(&context).traceparent(), parent, "coalesced reply changed its caller's cause");
    }
    let (_, refusals) = crate::worker::refusals(mailbox.disconnected().unanswered, "test disconnect");
    assert_eq!(refusals.len(), 3);
    for (message, parent) in refusals.iter().zip([Some(first), Some(second), None]) {
        assert_eq!(message.context.traceparent(), parent, "disconnect refusal changed its caller's cause");
    }
}
use crate::mailbox::Mailbox;
use crate::pump::BrokerOutage;
use crate::reports::Reports;

#[test]
fn each_expired_coalesced_read_caller_keeps_its_error_cause() {
    use crate::{
        mailbox::{ReadKey, Work},
        replies::ReplyTo,
        RequestContext,
    };
    let first = "00-112233445566778899aabbccddeeff00-1234567890abcdef-01";
    let second = "00-222233445566778899aabbccddeeff00-1234567890abcdef-01";
    for response in [false, true] {
        let mailbox = Mailbox::new();
        mailbox.connected();
        let reply = response.then(|| ReplyTo { topic: "reply/expired".into(), correlation: None, traceparent: Some(first.into()) });
        mailbox.post_read_with_context(
            ReadKey::Refresh(None),
            None,
            reply,
            Some(Instant::now()),
            RequestContext::default().with_traceparent(Some(first)),
        );
        mailbox.post_read_with_context(ReadKey::Refresh(None), None, None, None, RequestContext::default().with_traceparent(Some(second)));
        let Work::Read { expired, .. } = mailbox.try_take().unwrap() else {
            panic!("live caller did not proceed");
        };
        let (errors, replies) = crate::worker::refusals(expired, "expired");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].context.traceparent(), Some(first), "expired caller Error inherited the live caller's cause");
        assert_eq!(replies.len(), usize::from(response));
        for reply in replies {
            assert_eq!(reply.context.traceparent(), Some(first));
        }
    }
}

/// A fixed bridge's session parts on `port`: the session part, its one device, the rotation and
/// the lifecycle (the host's N = 1 mode).
struct Rig {
    shared: Arc<Shared>,
    device: Arc<Device>,
    outputs: Outputs,
    host: Lifecycle,
    events: tokio::sync::mpsc::UnboundedReceiver<crate::devices::Event>,
    _events: tokio::sync::mpsc::UnboundedSender<crate::devices::Event>,
}

fn rig_on(port: u16) -> Rig {
    rig_with_buffers(port, None)
}
fn rig_with_buffers(port: u16, buffers: Option<Arc<crate::buffering::Buffers>>) -> Rig {
    rig_with_options(port, buffers, false)
}
fn rig_with_packet_limits(port: u16) -> Rig {
    rig_with_options(port, None, true)
}
fn rig_with_options(port: u16, buffers: Option<Arc<crate::buffering::Buffers>>, packet_limits: bool) -> Rig {
    let topics = Topics::new("T", "session").expect("topics");
    let ready = Arc::new(tokio::sync::Notify::new());
    let shared = Arc::new(Shared {
        buffers: buffers.clone(),
        topics: topics.clone(),
        broker_host: "127.0.0.1".into(),
        broker_port: port,
        timing: MqttTiming::default(),
        request_lifetime_limit: None,
        request_queue_bytes: None,
        packet_limits,
        strict_json: false,
        assume_policy: crate::AssumePolicy::default(),
        version: "test".into(),
        outage: Arc::new(BrokerOutage::new(Duration::from_secs(30), Duration::from_secs(5))),
        enqueued: std::sync::atomic::AtomicU64::new(0),
        ready: ready.clone(),
        devices: lock_order::sync::Mutex::new("session-devices", Vec::new()),
    });
    let device = Arc::new(Device {
        topics,
        commands: Vec::new().into(),
        assume_policy: crate::AssumePolicy::default(),
        mailbox: Mailbox::new(),
        reports: Reports::with_buffers(ready, buffers),
        tag: None,
        request_lifetime_limit: None,
        span: tracing::Span::none(),
    });
    let mut outputs = Outputs::new();
    let host = crate::lifecycle::fixed_for_test(shared.clone(), &mut outputs, device.clone());
    let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
    Rig { shared, device, outputs, host, events, _events: events_tx }
}

fn metadata_device() -> Device {
    Device {
        topics: Topics::new("Meta", "i").unwrap(),
        commands: vec![crate::CommandSpec::new("pulse", CommandClass::Momentary), crate::CommandSpec::new("inspect", CommandClass::Read)]
            .into(),
        assume_policy: crate::AssumePolicy::default(),
        mailbox: Mailbox::new(),
        reports: Reports::new(),
        tag: None,
        request_lifetime_limit: Some(Duration::from_secs(20)),
        span: Span::none(),
    }
}

#[test]
fn packet_accounting_matches_actual_qos_one_encoding_at_variable_length_boundaries() {
    for payload in [0, 80, 127, 128, 16383, 16384, 1048576] {
        for metadata in [0, 100, 16384] {
            let properties = PublishProperties {
                correlation_data: Some(bytes::Bytes::from(vec![3; metadata])),
                user_properties: vec![("traceparent".into(), "00-11111111111111111111111111111111-2222222222222222-01".into())],
                ..Default::default()
            };
            let payload = vec![1; payload];
            let mut actual = Publish::new("Long/State/room/array", QoS::AtLeastOnce, payload.clone(), Some(properties.clone()));
            actual.pkid = 123;
            assert_eq!(
                packet_size("Long/State/room/array", &payload, &properties),
                actual.size(),
                "packet size omitted a header/property byte"
            );
            assert!(
                packet_admitted("Long/State/room/array", &payload, &properties, actual.size())
                    == (actual.size() <= MAX_PACKET_SIZE as usize)
            );
            assert!(
                !packet_admitted("Long/State/room/array", &payload, &properties, actual.size() - 1),
                "one-byte packet overflow was admitted"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_subscription_latches_a_fault_instead_of_enqueuing_or_reconnecting() {
    let broker = FakeBroker::start().await;
    broker.advertise_maximum_packet_size(20);
    let mut rig = rig_with_packet_limits(broker.port());
    let capture = crate::test_support::Capture::start();
    let (_stop, mut stopped) = watch::channel(false);
    {
        let active = session(&rig.shared, &mut rig.host, &mut rig.outputs, &mut rig.events, &mut stopped);
        tokio::pin!(active);
        tokio::select! {
        result = &mut active => panic!("size fault ended the MQTT session: {}", matches!(result, SessionEnd::Ended { .. })),
        _ = async {
            assert!(broker.wait_until(Duration::from_secs(2), |_| !capture.of_kind("mqtt_packet_rejected").is_empty()).await,
                "oversized subscription did not produce an explicit packet fault");
        } => {}
        }
    }
    assert!(!rig.host.recovery_output_open(), "packet fault left request/output admission open");
    assert!(rig.host.next_wake().is_none(), "packet fault retained a reconnect or spinning timer");
    assert!(
        !broker.events().iter().any(|event| matches!(event, mqtt_test_broker::BrokerEvent::Subscribed(_))),
        "oversized subscription reached the broker"
    );
    assert_eq!(broker.accepted(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_publications_check_the_peer_ceiling_before_enqueue() {
    let broker = FakeBroker::start().await;
    broker.advertise_maximum_packet_size(128);
    let rig = rig_with_packet_limits(broker.port());
    let (client, events) = client(&rig.shared);
    let (_pump, mut incoming) = Pump::start(events, rig.shared.outage.clone(), Duration::from_secs(10), || {});
    assert!(matches!(incoming.recv().await, Some(PumpEvent::Connected)));
    let ctx = Ctx { shared: &rig.shared, client: &client, line: incoming.line() };
    emit(&ctx, rig.shared.topics.version(), true, vec![b'x'; 128], properties()).await;
    emit(&ctx, rig.shared.topics.active(), true, b"false".to_vec(), properties()).await;
    assert!(broker.wait_until(Duration::from_secs(2), |broker| !broker.received_on(&rig.shared.topics.active()).is_empty()).await);
    assert!(broker.received_on(&rig.shared.topics.version()).is_empty(), "oversized lifecycle publication reached the broker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bootstrap_packet_fault_clears_stale_active_when_false_fits_the_ceiling() {
    let broker = FakeBroker::start().await;
    // State/config/target subscriptions fit; the longer property filter does
    // not. Active=false fits exactly and must clear a previous retained true.
    broker.advertise_maximum_packet_size(28);
    broker.retain("T/Active/session", "true", &mqtt_test_broker::SendOptions::default());
    let rig = rig_with_packet_limits(broker.port());
    let (stop, mut stopped) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rig = rig;
        session(&rig.shared, &mut rig.host, &mut rig.outputs, &mut rig.events, &mut stopped).await
    });
    assert!(
        broker.wait_until(Duration::from_secs(2), |broker| broker.retained_on("T/Active/session").as_deref() == Some(b"false")).await,
        "bootstrap size fault left stale Active=true retained"
    );
    assert_eq!(broker.accepted(), 1);
    stop.send_replace(true);
    assert!(matches!(tokio::time::timeout(Duration::from_secs(3), task).await, Ok(Ok(SessionEnd::Shutdown))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packet_refusal_releases_answer_capacity_and_first_publication_barriers() {
    let broker = FakeBroker::start().await;
    broker.advertise_maximum_packet_size(128);
    let rig = rig_with_packet_limits(broker.port());
    let (client, events) = client(&rig.shared);
    let (_pump, mut incoming) = Pump::start(events, rig.shared.outage.clone(), Duration::from_secs(10), || {});
    assert!(matches!(incoming.recv().await, Some(PumpEvent::Connected)));
    let buffers = crate::buffering::Buffers::new(crate::BufferLimits { incoming_bytes: 100, reply_bytes: 100 });
    let mut batch = Batch::default();
    batch.push(
        Part::Answers,
        Out::new("Client/oversized".into(), false, vec![1; 128], None, None).charged(Some(buffers.reserve_reply(100).unwrap())).first(),
    );
    batch.push(Part::Model, Out::new("Client/small".into(), false, vec![2], None, None).first());
    assert_eq!(batch.publish(&rig.shared, &client, &IN_TURN, 2, incoming.line().maximum_packet_size() as usize).await, 2);
    assert_eq!(batch.firsts, 0, "packet refusal stranded the first-publication barrier");
    assert!(batch.is_empty());
    assert!(buffers.reserve_reply(100).is_some(), "packet refusal retained its terminal-answer capacity");
    assert_eq!(rig.shared.enqueued.load(std::sync::atomic::Ordering::SeqCst), 1, "packet refusal fabricated an enqueue receipt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_output_lane_refuses_oversized_packets_and_publishes_following_small_messages() {
    let broker = FakeBroker::start().await;
    broker.advertise_maximum_packet_size(256);
    let rig = rig_with_packet_limits(broker.port());
    let reports = rig.device.reports.clone();
    let (stop, mut stopped) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut rig = rig;
        session(&rig.shared, &mut rig.host, &mut rig.outputs, &mut rig.events, &mut stopped).await
    });
    assert!(broker.wait_for_subscription("T/Command/session", Duration::from_secs(2)).await);
    reports.state("large", serde_json::json!({"data":"x".repeat(1024)}).as_object().unwrap().clone(), false);
    for topic in [Some("Client/replies"), None] {
        reports.event(Outbound {
            context: crate::RequestContext::default(),
            topic: topic.map(str::to_owned),
            payload: vec![b'x'; 1024],
            correlation: topic.map(|_| bytes::Bytes::from_static(b"id")),
        });
    }
    reports.request_error(ErrorReport::new(Reason::Refused, "x".repeat(1024)));
    reports.state("small", serde_json::json!({"level":3}).as_object().unwrap().clone(), false);
    assert!(
        broker.wait_until(Duration::from_secs(2), |broker| !broker.received_on("T/State/session/small").is_empty()).await,
        "an oversized output blocked following state"
    );
    stop.send_replace(true);
    assert!(matches!(tokio::time::timeout(Duration::from_secs(3), task).await, Ok(Ok(SessionEnd::Shutdown))));
    let oversized: Vec<_> = broker.received().into_iter().filter(|message| message.payload.len() >= 1024).collect();
    assert!(oversized.is_empty(), "oversized output reached the broker: {oversized:?}");
    assert_eq!(broker.accepted(), 1, "output size refusal reconnected MQTT");
}

#[test]
fn mailbox_byte_refusals_cross_ingress_with_original_ids_and_correlated_command_replies() {
    use serde_json::json;
    for lane in ["property", "target", "command", "read", "refresh"] {
        let mut device = metadata_device();
        device.mailbox = Mailbox::with_byte_limit(Some(2048));
        device.mailbox.connected();
        let large = "z".repeat(8192);
        let (topic, payload) = match lane {
            "property" => ("Meta/Desired/i/array/playback", json!(large)),
            "target" => ("Meta/Desired/i/array", json!({"playback":large})),
            "command" => ("Meta/Command/i", json!({"command":"pulse","data":large})),
            "read" => ("Meta/Command/i", json!({"command":"inspect","data":large})),
            _ => ("Meta/Command/i", json!({"command":"refresh"})),
        };
        // Refresh has no parameters: caller correlation is the pressure source.
        let correlation = bytes::Bytes::from(vec![7; if lane == "refresh" { 8192 } else { 3 }]);
        let id = "ef".repeat(32);
        let properties = PublishProperties {
            response_topic: Some("Client/replies".into()),
            correlation_data: Some(correlation.clone()),
            message_expiry_interval: Some(5),
            user_properties: vec![("request-id".into(), id.clone())],
            ..Default::default()
        };
        route(
            &device,
            topic,
            &Publish::new(topic, QoS::AtLeastOnce, serde_json::to_vec(&payload).unwrap(), Some(properties)),
            Instant::now(),
        );
        let changes = device.reports.take();
        let errors: Vec<_> = changes.answer_errors.iter().chain(&changes.errors).collect();
        assert_eq!(errors.len(), 1, "{lane}: missing mailbox refusal");
        let error: serde_json::Value = serde_json::from_slice(&errors[0].encode()).unwrap();
        assert_eq!(error["request-id"], id, "{lane}: mailbox refusal lost request identity");
        assert!(error.to_string().contains("mailbox byte budget"), "{lane}: a different guard refused the fixture: {error}");
        if matches!(lane, "command" | "read" | "refresh") {
            assert_eq!(changes.replies.len(), 1, "{lane}: mailbox refusal silently lost its reply");
            assert_eq!(changes.replies[0].correlation, Some(correlation));
        }
        assert!(!device.mailbox.waiting(), "{lane}: refused request entered the mailbox");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reply_exhaustion_interrupts_publication_blocked_on_the_mqtt_request_channel() {
    let broker = FakeBroker::start_with_receive_max(1).await;
    let buffers = crate::buffering::Buffers::new(crate::BufferLimits { incoming_bytes: 65536, reply_bytes: 1024 });
    let rig = rig_with_buffers(broker.port(), Some(buffers));
    let (shared, reports) = (rig.shared.clone(), rig.device.reports.clone());
    let (_stop, mut stopped) = watch::channel(false);
    let running = tokio::spawn(async move {
        let mut rig = rig;
        session(&rig.shared, &mut rig.host, &mut rig.outputs, &mut rig.events, &mut stopped).await
    });
    assert!(
        broker
            .wait_until(Duration::from_secs(2), |broker| broker
                .events()
                .iter()
                .any(|event| matches!(event, mqtt_test_broker::BrokerEvent::Unsubscribed(_))))
            .await
    );
    let baseline = shared.enqueued.load(std::sync::atomic::Ordering::SeqCst);
    broker.hold_acks();
    for target in 0..400 {
        reports.state(&format!("m{target:04}"), serde_json::json!({"level": target}).as_object().unwrap().clone(), false);
    }
    // One packet is held by the broker, 100 by the client's request channel.
    // 101 is inside the 32-message quantum, so the next send waits in that same turn.
    assert!(
        broker.wait_until(Duration::from_secs(2), |_| shared.enqueued.load(std::sync::atomic::Ordering::SeqCst) >= baseline + 101).await,
        "fixture did not fill the actual MQTT request channel"
    );
    reports.event(Outbound {
        context: crate::RequestContext::default(),
        topic: Some("Client/replies".into()),
        payload: vec![0; 1024],
        correlation: None,
    });
    assert!(
        matches!(tokio::time::timeout(Duration::from_secs(2), running).await, Ok(Ok(SessionEnd::Ended { .. }))),
        "reply overflow waited behind a blocked MQTT publish"
    );
}

#[test]
fn capped_original_deadlines_and_ids_survive_every_ingress_queue_form() {
    use crate::mailbox::Work;
    let id = "ab".repeat(32);
    let received = Instant::now();
    for lane in ["property", "target", "command", "read"] {
        let device = metadata_device();
        device.mailbox.connected();
        let (topic, payload, expiry) = match lane {
            "property" => ("Meta/Desired/i/array/playback", r#""request""#, 5),
            "target" => ("Meta/Desired/i/array", r#"{"playback":"request"}"#, 30),
            "command" => ("Meta/Command/i", r#"{"target":"array","command":"pulse"}"#, 30),
            _ => ("Meta/Command/i", r#"{"target":"array","command":"inspect"}"#, 30),
        };
        let properties = PublishProperties {
            message_expiry_interval: Some(expiry),
            user_properties: vec![("request-id".into(), id.clone())],
            ..Default::default()
        };
        route(&device, topic, &Publish::new(topic, QoS::AtLeastOnce, payload.as_bytes().to_vec(), Some(properties)), received);
        let context = match device.mailbox.try_take().expect("ingress did not queue real work") {
            Work::Apply { values, .. } => {
                assert_eq!(values.len(), 1);
                assert_eq!(values[0].deadline, Some(received + Duration::from_secs(if lane == "property" { 5 } else { 20 })), "{lane}");
                values[0].context.clone()
            }
            Work::Execute { context, .. } | Work::Read { context, .. } => context,
            other => panic!("unexpected work {other:?}"),
        };
        assert_eq!(context.request_id(), Some(id.as_str()), "{lane}");
        assert_eq!(context.deadline(), Some(received + Duration::from_secs(if lane == "property" { 5 } else { 20 })), "{lane}");
    }
}

#[test]
fn ingress_request_errors_echo_the_original_valid_id_across_rejection_paths() {
    for case in ["payload", "generation", "conflict", "expired", "overload", "unsupported", "device_down", "reply", "retained"] {
        let device = metadata_device();
        if case != "device_down" {
            device.mailbox.connected();
        }
        if case == "overload" {
            for _ in 0..crate::mailbox::MOMENTARY_CAP {
                route(
                    &device,
                    "Meta/Command/i",
                    &Publish::new("Meta/Command/i", QoS::AtLeastOnce, br#"{"command":"pulse"}"#.to_vec(), None),
                    Instant::now(),
                );
            }
            assert!(device.reports.take().answer_errors.is_empty());
        }
        let id = "cd".repeat(32);
        let mut properties = PublishProperties {
            message_expiry_interval: Some(5),
            user_properties: vec![("request-id".into(), id.clone())],
            ..Default::default()
        };
        if case == "generation" {
            properties.user_properties.push(("target-generation".into(), "".into()));
        }
        if case == "conflict" {
            properties.user_properties.push(("conflict".into(), "invalid".into()));
        }
        if case == "expired" {
            properties.message_expiry_interval = Some(0);
        }
        if case == "reply" {
            properties.response_topic = Some("Meta/Desired/i/array/playback".into());
        }
        let desired = matches!(case, "payload" | "generation" | "conflict");
        let topic = if desired { "Meta/Desired/i/array/playback" } else { "Meta/Command/i" };
        let payload = if case == "payload" {
            "{"
        } else if desired {
            "1"
        } else if case == "unsupported" {
            r#"{"command":"not_supported"}"#
        } else {
            r#"{"command":"pulse"}"#
        };
        let mut publish = Publish::new(topic, QoS::AtLeastOnce, payload.as_bytes().to_vec(), Some(properties));
        publish.retain = case == "retained";
        route(&device, topic, &publish, Instant::now());
        let changes = device.reports.take();
        let errors: Vec<_> = changes.answer_errors.into_iter().chain(changes.errors).collect();
        assert_eq!(errors.len(), 1, "{case}");
        let encoded: serde_json::Value = serde_json::from_slice(&errors[0].encode()).unwrap();
        assert_eq!(encoded["request-id"], id, "{case}");
    }
}

#[test]
fn a_sealed_batch_keeps_original_context_on_state_replies_errors_and_events() {
    let rig = rig_on(1);
    let device = &rig.device;
    device.mailbox.bind_reports(&device.reports);
    let table =
        crate::TargetGenerations { instance: "epoch.1".into(), targets: [("Kitchen".into(), "epoch.1".into())].into_iter().collect() };
    device.reports.install_policy(crate::RequestPolicy::Fenced(table.clone()));
    let original = crate::RequestContext::new("epoch.1").unwrap();
    device.reports.state_with_context("Kitchen", serde_json::json!({"level":20}).as_object().unwrap().clone(), false, &original);
    device.reports.event(Outbound {
        context: original.clone(),
        topic: Some("Store/reply".into()),
        payload: b"{}".to_vec(),
        correlation: None,
    });
    device.reports.request_error(ErrorReport::new(Reason::Rejected, "original failure").context(&original));
    device.reports.observed_event(None, Outbound { context: original, topic: None, payload: b"{}".to_vec(), correlation: None });
    let mut sealed = Batch::default();
    sealed.add(device, device.reports.take_sealed());
    let next =
        crate::TargetGenerations { instance: "epoch.2".into(), targets: [("Kitchen".into(), "epoch.2".into())].into_iter().collect() };
    device.reports.replace_generations(&table, next).unwrap();
    device.reports.state_with_context(
        "Kitchen",
        serde_json::json!({"level":70}).as_object().unwrap().clone(),
        false,
        &crate::RequestContext::new("epoch.2").unwrap(),
    );
    assert_eq!(sealed.len(), 4);
    for output in sealed.answers.iter().chain(&sealed.model).chain(&sealed.unsolicited) {
        assert_eq!(
            output
                .properties
                .user_properties
                .iter()
                .filter(|(key, _)| key == "target-generation")
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>(),
            ["epoch.1"],
            "a sealed output was retagged or lost its original token"
        );
    }
    let mut fresh = Batch::default();
    fresh.add_model(device, device.reports.model_sealed(), false);
    assert_eq!(fresh.model[0].properties.user_properties.iter().find(|(key, _)| key == "target-generation").unwrap().1, "epoch.2");
}

#[test]
fn config_admission_observer_ignores_invalid_and_stale_deliveries() {
    let rig = rig_on(1);
    let device = &rig.device;
    device.mailbox.bind_reports(&device.reports);
    device.reports.install_policy(crate::RequestPolicy::Fenced(crate::TargetGenerations {
        instance: "epoch.2".into(),
        targets: [("Kitchen".into(), "epoch.2".into())].into_iter().collect(),
    }));
    let mut admissions = Vec::new();
    for (payload, generation) in [("{}", "epoch.2"), ("not JSON", "epoch.2"), ("{}", "epoch.1"), ("", "epoch.1")] {
        let properties = PublishProperties { user_properties: vec![("target-generation".into(), generation.into())], ..Default::default() };
        let publish = Publish::new("T/Config/session/Kitchen", QoS::AtLeastOnce, payload, Some(properties));
        route_with_config_admission(device, "T/Config/session/Kitchen", &publish, Instant::now(), |target, context, present| {
            admissions.push((target.to_owned(), context.clone(), present))
        });
    }
    assert_eq!(
        admissions,
        vec![
            ("Kitchen".into(), crate::RequestContext::new("epoch.2").unwrap(), true),
            ("Kitchen".into(), crate::RequestContext::new("epoch.1").unwrap(), false)
        ],
        "a stale or malformed configuration was remembered as installed"
    );
    assert!(
        matches!(device.mailbox.take_held_config_with_context(), Some((_, Some(_), context)) if context.generation() == Some("epoch.2"))
    );
}

/// A publish rumqttc refuses (a topic holding a wildcard) is one message dropped: the ones after it
/// still go out (review B2: the first refusal ended the CONNACK duties, and the session never
/// published a report again).
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_publish_is_one_message_dropped() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let first = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(first, Some(PumpEvent::Connected)));
    let model = Model {
        status: None,
        states: vec![
            ("a#b".to_owned(), b"{}".to_vec(), crate::RequestContext::default()),
            ("t1".to_owned(), br#"{"x":1}"#.to_vec(), crate::RequestContext::default()),
        ],
    };
    let mut batch = Batch::default();
    batch.add_model(
        &device,
        Sealed { snapshot: model, properties: Default::default(), retractions: Default::default(), charges: Default::default() },
        false,
    );
    let republished =
        tokio::time::timeout(Duration::from_secs(5), batch.publish(&shared, &client, &IN_TURN, usize::MAX, MAX_PACKET_SIZE as usize)).await;
    assert!(republished.is_ok(), "the republish did not end");
    let t1 = shared.topics.state("t1");
    assert!(
        broker.wait_until(Duration::from_secs(5), |b| !b.received_on(&t1).is_empty()).await,
        "the state after a refused one was never published"
    );
}

/// The publication rotation (multi-device spec §4.7): at most a quantum (32) of one device's
/// messages a turn; the next turn the next device with output, the cursor kept; and a device's batch
/// sealed when taken — its reply goes out with that batch, ahead of State reported after it.
#[tokio::test(flavor = "multi_thread")]
async fn the_rotation_turns_quanta_round_robin_over_sealed_batches() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, first) = (rig.shared.clone(), rig.device.clone());
    let second = Arc::new(Device {
        topics: Topics::new("T", "second").expect("topics"),
        commands: Vec::new().into(),
        assume_policy: crate::AssumePolicy::default(),
        mailbox: Mailbox::new(),
        reports: Reports::with_ready(shared.ready.clone()),
        tag: None,
        request_lifetime_limit: None,
        span: tracing::Span::none(),
    });
    rig.outputs.add(&shared, 1, second.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let connected = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(connected, Some(PumpEvent::Connected)));
    assert!(rig.outputs.announce(0) && rig.outputs.announce(1));
    let state = |n: usize| serde_json::json!({"n": n}).as_object().unwrap().clone();
    for t in 0..100 {
        first.reports.state(&format!("m{t:03}"), state(t), false);
    }
    first.reports.event(Outbound {
        context: crate::RequestContext::default(),
        topic: Some("Store/replies/sealed".into()),
        payload: b"{}".to_vec(),
        correlation: None,
    });
    second.reports.state("s1", state(1), false);
    let handed = |shared: &Shared| shared.enqueued.load(std::sync::atomic::Ordering::SeqCst);
    let mut served = Vec::new();
    served.push(rig.outputs.turn(&shared, &client, MAX_PACKET_SIZE as usize).await);
    assert_eq!(handed(&shared), 32, "a turn handed over more than a quantum of one device's messages");
    served.push(rig.outputs.turn(&shared, &client, MAX_PACKET_SIZE as usize).await);
    // State reported after the first device's batch was taken: the next batch's.
    for t in 0..50 {
        first.reports.state(&format!("n{t:03}"), state(t), false);
    }
    for _ in 0..5 {
        served.push(rig.outputs.turn(&shared, &client, MAX_PACKET_SIZE as usize).await);
    }
    assert_eq!(&served[..2], &[Some(0), Some(1)], "the second turn was not the next device's: the cursor stayed");
    let total = 100 + 1 + 1 + 50;
    assert!(broker.wait_until(Duration::from_secs(5), |b| b.received().len() >= total).await, "not everything was published");
    let received = broker.received();
    let reply = received.iter().position(|r| r.topic == "Store/replies/sealed").expect("the reply");
    let later = received.iter().position(|r| r.topic == first.topics.state("n000")).expect("the later State");
    assert!(reply < later, "the reply went out behind State reported after its batch was taken: the batch was not sealed");
}

/// Only a retained `State` is read back: a live one — the bridge's own publish coming back on its
/// read-back subscription, or another client's — is no record of what the previous run knew, and
/// no "before" value for the conflict rule.
#[test]
fn a_live_state_is_not_read_back() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    let topic = device.topics.state("t1");
    let live = Publish::new(topic.clone(), QoS::AtLeastOnce, br#"{"temp":1}"#.to_vec(), None);
    route(&device, &topic, &live, Instant::now());
    assert!(device.reports.read_back_before().1.is_empty(), "a live State was read back");
    let mut retained = Publish::new(topic.clone(), QoS::AtLeastOnce, br#"{"temp":2}"#.to_vec(), None);
    retained.retain = true;
    route(&device, &topic, &retained, Instant::now());
    assert_eq!(device.reports.read_back_before().1["t1"]["temp"], serde_json::json!(2));
}

/// The session's panic seam is off without the feature (the re-gate 3 S5).
#[cfg(not(feature = "test-seams"))]
#[test]
fn the_panic_seam_is_off_without_its_feature() {
    std::env::set_var(TEST_PANIC_TOPIC, "T/seam");
    let ran = std::panic::catch_unwind(|| panic_for_test("T/seam"));
    std::env::remove_var(TEST_PANIC_TOPIC);
    assert!(ran.is_ok(), "the panic seam is on in a build without the test-seams feature");
}

/// A retraction settles an unproven assumption of its key: the Store saw the assumed State and
/// confirmed it, so the conflict rule takes the assumed value, not the one before it (re-gate 3 S6).
#[test]
fn a_retraction_settles_the_keys_unproven_assumption() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    device.reports.assume_unproven("t1", serde_json::json!({"level": 40}).as_object().unwrap().clone());
    assert_eq!(device.reports.values_of("t1").and_then(|v| v.get("level").cloned()), None);
    let topic = device.topics.desired("t1", "level");
    let mut retraction = Publish::new(topic.clone(), QoS::AtLeastOnce, Vec::<u8>::new(), None);
    retraction.retain = true;
    route(&device, &topic, &retraction, Instant::now());
    assert_eq!(
        device.reports.values_of("t1").and_then(|v| v.get("level").cloned()),
        Some(serde_json::json!(40)),
        "a retraction left the key's assumption unproven"
    );
}

/// A retraction of a key whose write the mailbox holds unproven settles nothing: the probe proves
/// it, or the link's loss holds it again (re-gate 4 minor 7).
#[test]
fn a_retraction_of_an_unproven_write_leaves_its_assumption_unproven() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    device.mailbox.connected();
    let level = serde_json::json!({"level": 40}).as_object().unwrap().clone();
    let topic = device.topics.desired("t1", "level");
    let mut request = Publish::new(topic.clone(), QoS::AtLeastOnce, b"40".to_vec(), None);
    request.retain = false;
    route(&device, &topic, &request, Instant::now());
    assert!(device.mailbox.try_take().is_some());
    device.mailbox.applied(true);
    device.reports.assume_unproven("t1", level);
    let mut retraction = Publish::new(topic.clone(), QoS::AtLeastOnce, Vec::<u8>::new(), None);
    retraction.retain = true;
    route(&device, &topic, &retraction, Instant::now());
    assert_eq!(
        device.reports.values_of("t1").and_then(|v| v.get("level").cloned()),
        None,
        "a retraction proved a write the device never proved taken"
    );
}

/// The same after the link was lost: the write is held again, unproven, and a confirmation then
/// settles nothing (Codex final gate 5).
#[test]
fn a_retraction_after_the_re_hold_leaves_its_assumption_unproven() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    device.mailbox.connected();
    let level = serde_json::json!({"level": 40}).as_object().unwrap().clone();
    let topic = device.topics.desired("t1", "level");
    let request = Publish::new(topic.clone(), QoS::AtLeastOnce, b"40".to_vec(), None);
    route(&device, &topic, &request, Instant::now());
    assert!(device.mailbox.try_take().is_some());
    device.mailbox.applied(true);
    device.reports.assume_unproven("t1", level);
    let _ = device.mailbox.disconnected();
    let mut retraction = Publish::new(topic.clone(), QoS::AtLeastOnce, Vec::<u8>::new(), None);
    retraction.retain = true;
    route(&device, &topic, &retraction, Instant::now());
    assert_eq!(
        device.reports.values_of("t1").and_then(|v| v.get("level").cloned()),
        None,
        "a confirmation after the re-hold proved a write the device never took"
    );
}

/// The stop's flush publishes what is pending — here an `Error` no refusal made — before its last
/// words, `Active=false` (re-gate R15; the final gate's refusals now go out apart from it, so this
/// is the flush's own proof).
#[tokio::test(flavor = "multi_thread")]
async fn the_flush_publishes_what_is_pending_before_its_last_words() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let first = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(first, Some(PumpEvent::Connected)));
    device.reports.error(crate::wire::ErrorReport::new(crate::wire::Reason::Rejected, "pending at the stop").target(Some("t1")));
    let flushed =
        tokio::time::timeout(Duration::from_secs(5), flush(&shared, &client, &mut incoming, &mut rig.outputs, &mut rig.host)).await;
    assert!(flushed.is_ok(), "the flush did not end");
    let (error, active) = (shared.topics.error(), shared.topics.active());
    assert!(broker.wait_until(Duration::from_secs(5), |b| !b.received_on(&active).is_empty()).await, "the flush never said Active=false");
    let received = broker.received();
    let error_at = received.iter().position(|r| r.topic == error && String::from_utf8_lossy(&r.payload).contains("pending at the stop"));
    let active_at = received.iter().position(|r| r.topic == active);
    assert!(error_at.is_some(), "the flush dropped what was pending");
    assert!(error_at < active_at, "what was pending went out after the last words");
}

/// The stop's flush publishes answers first: with a thousand States pending and a broker slow but
/// steady to acknowledge, a refusal and its reply still go out within the flush's bound
/// (confirming review 3: the States went first, and the answers were cut with the flush). The
/// device is announced: the flush publishes no model of a device not announced (the R2 confirming
/// reviews 2), and with no States to go first the order would go unseen.
#[tokio::test(flavor = "multi_thread")]
async fn the_flush_publishes_answers_before_state() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let first = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(first, Some(PumpEvent::Connected)));
    // The fixed device's id is 0.
    assert!(rig.outputs.announce(0), "the fixed device has no slot");
    broker.delay_acks(Duration::from_millis(500));
    for t in 0..1000 {
        let values = serde_json::json!({"n": t}).as_object().unwrap().clone();
        device.reports.state(&format!("m{t:04}"), values, false);
    }
    let refusal = crate::wire::ErrorReport::new(crate::wire::Reason::Refused, "refused at the stop").target(Some("t1"));
    let reply = Outbound {
        context: crate::RequestContext::default(),
        topic: Some("Store/replies/flush".into()),
        payload: b"{}".to_vec(),
        correlation: None,
    };
    device.reports.refused(vec![refusal], vec![reply]);
    let _ = tokio::time::timeout(Duration::from_secs(5), flush(&shared, &client, &mut incoming, &mut rig.outputs, &mut rig.host)).await;
    let error = shared.topics.error();
    assert!(
        broker
            .wait_until(Duration::from_secs(1), |b| b
                .received_on(&error)
                .iter()
                .any(|r| String::from_utf8_lossy(&r.payload).contains("refused at the stop")))
            .await,
        "the refusal was not published within the flush: the States went first"
    );
    assert!(!broker.received_on("Store/replies/flush").is_empty(), "the reply was not published within the flush");
    assert!(
        !broker.received_on(&shared.topics.state("m0000")).is_empty(),
        "the flush published none of the States: the order between them and the answers went unseen"
    );
}

/// A write of level 40 held again before proof, its assumption published.
fn re_held_assumption(device: &Device) -> String {
    device.mailbox.connected();
    let topic = device.topics.desired("t1", "level");
    route(device, &topic, &Publish::new(topic.clone(), QoS::AtLeastOnce, b"40".to_vec(), None), Instant::now());
    assert!(device.mailbox.try_take().is_some());
    device.mailbox.applied(true);
    device.reports.assume_unproven("t1", serde_json::json!({"level": 40}).as_object().unwrap().clone());
    let _ = device.mailbox.disconnected();
    topic
}

/// A live request replacing a write held again before proof ends that write, and withdraws its
/// assumption: retracted before recovery, it settles nothing, and a later request of the same
/// value meets no current value to be satisfied by (second confirming review 1: the never-proven
/// 40 became the proven value, and the later request was dropped as satisfied).
#[test]
fn a_live_replacement_of_a_re_held_write_withdraws_its_assumption() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    let topic = re_held_assumption(&device);
    route(&device, &topic, &Publish::new(topic.clone(), QoS::AtLeastOnce, b"40".to_vec(), None), Instant::now());
    let mut retraction = Publish::new(topic.clone(), QoS::AtLeastOnce, Vec::<u8>::new(), None);
    retraction.retain = true;
    route(&device, &topic, &retraction, Instant::now());
    assert_eq!(
        device.reports.values_of("t1").and_then(|v| v.get("level").cloned()),
        None,
        "a live replacement left the re-held write's assumption standing, proven by the retraction"
    );
}

/// The replaced write's assumption is withdrawn in the same step as the replacement, before the
/// worker can take the replacement: a withdrawal after the worker applied it would revert the
/// replacement's own assumption (third confirming reviews, Codex 2: proven 20, re-held 40, live
/// 60 applied — and the withdrawal put the model back at 20, the device at 60).
#[test]
fn a_replacements_withdrawal_never_reverts_the_replacement() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    device.reports.state("t1", serde_json::json!({"level": 20}).as_object().unwrap().clone(), false);
    let topic = re_held_assumption(&device);
    device.mailbox.connected();
    // The worker's turn, as soon as the live request is posted: it takes the replacement, applies
    // it, and assumes it.
    AFTER_POST.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|device: &Device| {
            if let Some(crate::mailbox::Work::Apply { .. }) = device.mailbox.try_take() {
                device.mailbox.applied(true);
                device.reports.assume_unproven("t1", serde_json::json!({"level": 60}).as_object().unwrap().clone());
            }
        }))
    });
    route(&device, &topic, &Publish::new(topic.clone(), QoS::AtLeastOnce, b"60".to_vec(), None), Instant::now());
    AFTER_POST.with(|hook| hook.borrow_mut().take());
    let model = device.reports.model();
    let state = model.states.iter().find(|(t, _, _)| t == "t1").map(|(_, d, _)| crate::wire::decode_state(d).expect("a state"));
    assert_eq!(
        state.and_then(|s| s.get("level").cloned()),
        Some(serde_json::json!(60)),
        "the replaced write's withdrawal reverted the replacement the worker had applied"
    );
}

/// The same when the live replacement expires before the retraction.
#[test]
fn an_expired_live_replacement_of_a_re_held_write_withdraws_its_assumption() {
    let rig = rig_on(1);
    let (_shared, device) = (rig.shared.clone(), rig.device.clone());
    let topic = re_held_assumption(&device);
    let properties = rumqttc::v5::mqttbytes::v5::PublishProperties { message_expiry_interval: Some(1), ..Default::default() };
    route(&device, &topic, &Publish::new(topic.clone(), QoS::AtLeastOnce, b"40".to_vec(), Some(properties)), Instant::now());
    std::thread::sleep(Duration::from_millis(1100));
    let mut retraction = Publish::new(topic.clone(), QoS::AtLeastOnce, Vec::<u8>::new(), None);
    retraction.retain = true;
    route(&device, &topic, &retraction, Instant::now());
    assert_eq!(
        device.reports.values_of("t1").and_then(|v| v.get("level").cloned()),
        None,
        "an expired live replacement left the re-held write's assumption standing"
    );
}

/// The flush waits until every publish it enqueued is written and acknowledged before the
/// DISCONNECT, even a batch so small the in-flight count is still zero when it checks (the second
/// confirming review's minor): with the acks held, no DISCONNECT goes out within the bound.
///
/// It runs on `current_thread` on purpose: on `multi_thread` the pump task can write the publishes before
/// the flush checks, and the mutant that checks only the in-flight count passes (a race in the test, not
/// a clock: 30 of 30 RED on `current_thread`, and the guard passes 15 of 15).
#[tokio::test(flavor = "current_thread")]
async fn the_flush_waits_for_its_own_publishes_to_be_acknowledged() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let first = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(first, Some(PumpEvent::Connected)));
    broker.hold_acks();
    device.reports.refused(
        vec![crate::wire::ErrorReport::new(crate::wire::Reason::Refused, "refused at the stop")],
        vec![Outbound {
            context: crate::RequestContext::default(),
            topic: Some("Store/replies/held".into()),
            payload: b"{}".to_vec(),
            correlation: None,
        }],
    );
    let disconnected = |b: &FakeBroker| b.events().iter().any(|e| matches!(e, mqtt_test_broker::BrokerEvent::Disconnected));
    let flushing = flush(&shared, &client, &mut incoming, &mut rig.outputs, &mut rig.host);
    tokio::pin!(flushing);
    // Half a second in, the acks still held: no DISCONNECT yet.
    let early = tokio::time::timeout(Duration::from_millis(500), flushing.as_mut()).await;
    assert!(early.is_err() && !disconnected(&broker), "the DISCONNECT went out before the flush's publishes were acknowledged");
    // The ack wait's deadline spent, the DISCONNECT goes anyway, best effort (the second
    // confirming review's minor 2: none was sent).
    let _ = tokio::time::timeout(Duration::from_secs(5), flushing).await;
    assert!(
        broker.wait_until(Duration::from_secs(2), |b| disconnected(b)).await,
        "with the acks never coming, no DISCONNECT was sent at all"
    );
    broker.release_acks();
}

/// A stop that cuts a batch's publish short hands what the batch has not enqueued to the flush:
/// its answers first, nothing enqueued twice (third confirming reviews, Codex 1: the batch was
/// taken out of the reports whole, and a stop while its States backed up behind a slow broker
/// dropped its reply — owned by nobody).
#[tokio::test]
async fn a_stop_mid_batch_still_publishes_the_batchs_reply() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (stop, mut stopped) = watch::channel(false);
    let running = tokio::spawn(async move {
        let mut rig = rig;
        session(&rig.shared, &mut rig.host, &mut rig.outputs, &mut rig.events, &mut stopped).await
    });
    let active = shared.topics.active();
    assert!(broker.wait_until(Duration::from_secs(5), |b| !b.received_on(&active).is_empty()).await, "the session never announced itself");
    // The read-back's UNSUBSCRIBE handed over first: one still waiting for the line to clear of
    // publishes holds the publication (MQTT §2.2.1), and the States would never reach the window.
    let unsubscribed = |b: &FakeBroker| b.events().iter().any(|e| matches!(e, mqtt_test_broker::BrokerEvent::Unsubscribed(_)));
    assert!(broker.wait_until(Duration::from_secs(5), unsubscribed).await, "the read-back was never unsubscribed");
    // One batch (the session does not run between these): 400 States, then a reply. The broker
    // acknowledges nothing, so the States back up — rumqttc's window, then its request channel —
    // and the session waits in the batch's publish.
    broker.hold_acks();
    for t in 0..400 {
        let values = serde_json::json!({"n": t}).as_object().unwrap().clone();
        device.reports.state(&format!("m{t:04}"), values, false);
    }
    device.reports.event(Outbound {
        context: crate::RequestContext::default(),
        topic: Some("Store/replies/mid-batch".into()),
        payload: b"{}".to_vec(),
        correlation: None,
    });
    assert!(broker.wait_until(Duration::from_secs(5), |b| b.held_acks() >= 10).await, "the States never filled the window");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(broker.received_on("Store/replies/mid-batch").is_empty(), "the reply went out before the States had backed up");
    // The stop cuts the batch's publish short; then the broker recovers.
    stop.send(true).expect("the session is gone");
    tokio::time::sleep(Duration::from_millis(200)).await;
    broker.release_acks();
    let ended = tokio::time::timeout(Duration::from_secs(5), running).await;
    assert!(matches!(ended, Ok(Ok(SessionEnd::Shutdown))), "the session did not end with the stop");
    assert!(
        broker.wait_until(Duration::from_secs(2), |b| !b.received_on("Store/replies/mid-batch").is_empty()).await,
        "the reply of a batch the stop cut short was never published"
    );
    // Every State once: the one whose publish the stop cut short finished, not dropped nor sent
    // again.
    let prefix = shared.topics.state("");
    let states = |b: &FakeBroker| b.received().iter().filter(|r| r.topic.starts_with(&prefix)).count();
    broker.wait_until(Duration::from_secs(2), |b| states(b) >= 400).await;
    assert_eq!(states(&broker), 400, "a State of the batch the stop cut short was lost, or published twice");
}

/// A stop that wins the session's select over a CONNACK the pump has already read still flushes:
/// the pump's own word decides whether there is a connection to flush on (third confirming
/// reviews, Claude minor 1: the session's had not taken the CONNACK yet, and skipped the flush).
#[tokio::test]
async fn a_stop_ahead_of_a_connack_the_pump_has_read_still_flushes() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, _device) = (rig.shared.clone(), rig.device.clone());
    let (stop, mut stopped) = watch::channel(false);
    let Rig { shared: ref session_shared, ref mut host, ref mut outputs, ref mut events, .. } = rig;
    let running = session(session_shared, host, outputs, events, &mut stopped);
    tokio::pin!(running);
    // Polled once: the pump starts, and the session waits on it. Not polled again until the stop,
    // so the CONNACK the pump reads meanwhile waits on the session's queue.
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(running.as_mut(), cx).is_pending(), "the session ended before its connection");
        std::task::Poll::Ready(())
    })
    .await;
    assert!(broker.wait_until(Duration::from_secs(5), |b| b.accepted() >= 1).await, "the broker never accepted the connection");
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.send(true).expect("the session is gone");
    let ended = tokio::time::timeout(Duration::from_secs(5), running).await;
    assert!(matches!(ended, Ok(SessionEnd::Shutdown)), "the session did not end with the stop");
    let active = shared.topics.active();
    assert!(
        broker
            .wait_until(Duration::from_secs(1), |b| b.events().iter().any(|e| matches!(e, mqtt_test_broker::BrokerEvent::Disconnected)))
            .await,
        "the stop skipped the flush of a connection whose CONNACK the pump had read: no DISCONNECT"
    );
    assert!(!broker.received_on(&active).is_empty(), "the flush said no Active=false");
}

/// The flush's ack wait ends when the connection does: the pump's end, not only the wait's
/// deadline (third confirming reviews, Claude minor 2: a connection lost under the stop held the
/// shutdown to the ack wait's deadline). It covers a publish rumqttc refuses as it writes it — one
/// larger than the broker's maximum packet size — too: rumqttc fails the poll, and the pump ends
/// (Claude minor 4).
#[tokio::test]
async fn the_ack_wait_ends_with_the_connection() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let first = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(first, Some(PumpEvent::Connected)));
    broker.hold_acks();
    device.reports.refused(vec![crate::wire::ErrorReport::new(crate::wire::Reason::Refused, "refused at the stop")], Vec::new());
    let started = Instant::now();
    let dropping = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        broker.drop_connection();
    };
    let (flushed, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), flush(&shared, &client, &mut incoming, &mut rig.outputs, &mut rig.host)),
        dropping
    );
    assert!(flushed.is_ok(), "the flush did not end");
    let took = started.elapsed();
    assert!(took < Duration::from_millis(800), "the ack wait outlived its connection, to its deadline: the flush took {took:?}");
}

/// The ack wait, the DISCONNECT and the linger fit in the flush's bound: with a broker that stops
/// reading — no ack, no close after the DISCONNECT — the flush ends on the linger's own bound, not
/// cut by its own (third confirming reviews, Claude minor 3: 1.5 s of ack wait and 1 s of linger
/// in a 2 s bound).
#[tokio::test]
async fn the_ack_wait_and_the_linger_fit_in_the_flushs_bound() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let mut rig = rig_on(broker.port());
    let (shared, device) = (rig.shared.clone(), rig.device.clone());
    let (client, events) = client(&shared);
    let (_pump, mut incoming) = Pump::start(events, shared.outage.clone(), Duration::from_secs(10), || {});
    let first = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.expect("no CONNACK");
    assert!(matches!(first, Some(PumpEvent::Connected)));
    let capture = crate::test_support::Capture::start();
    broker.stop_reading();
    device.reports.refused(vec![crate::wire::ErrorReport::new(crate::wire::Reason::Refused, "refused at the stop")], Vec::new());
    let flushed =
        tokio::time::timeout(Duration::from_secs(5), flush(&shared, &client, &mut incoming, &mut rig.outputs, &mut rig.host)).await;
    assert!(flushed.is_ok(), "the flush did not end");
    let cut = capture.records().into_iter().filter_map(|r| r.field("message").map(str::to_owned)).find(|m| m.contains("ran out its bound"));
    assert!(cut.is_none(), "the flush ran out its bound: its ack wait and linger do not fit in it ({cut:?})");
}

/// A host's outbox — instance-level `Error`s, terminal answers, cleanups — still holding messages
/// when a new session starts is dropped with one WARN `output_lost_at_session_end`, never silently
/// (multi-device spec §4.4 step 3; R2 gate, Claude minor 2).
#[test]
fn an_outbox_dropped_at_a_new_session_is_said() {
    let capture = crate::test_support::Capture::start();
    let mut outputs = Outputs::new();
    outputs.queue_outbox(Part::Answers, Out::new("T/Error/Lamp".into(), false, b"{}".to_vec(), None, None));
    outputs.queue_outbox(Part::Model, Out::new("T/Status/Lamp".into(), true, Vec::new(), None, Some("host")));
    outputs.session_started();
    let lost = capture.of_kind("output_lost_at_session_end");
    assert!(
        lost.len() == 1 && lost[0].level == tracing::Level::WARN && lost[0].field("lost") == Some("2"),
        "an outbox dropped at a new session was not said: {:#?}",
        capture.records()
    );
    assert!(outputs.outbox.is_empty());
    outputs.session_started();
    assert_eq!(capture.of_kind("output_lost_at_session_end").len(), 1, "an empty outbox was said lost");
}

#[tokio::test]
async fn an_idle_session_forgets_retired_state_only_after_the_broker_ack() {
    let broker = FakeBroker::start().await;
    broker.cap_connections(5);
    let rig = rig_on(broker.port());
    let (shared, reports) = (rig.shared.clone(), rig.device.reports.clone());
    let topic = rig.device.topics.state("RetiredLight");
    let (stop, mut stopped) = watch::channel(false);
    let running = tokio::spawn(async move {
        let mut rig = rig;
        session(&rig.shared, &mut rig.host, &mut rig.outputs, &mut rig.events, &mut stopped).await
    });
    assert!(broker.wait_until(Duration::from_secs(5), |b| !b.received_on(&shared.topics.active()).is_empty()).await);
    assert!(
        broker
            .wait_until(Duration::from_secs(5), |b| b.events().iter().any(|e| matches!(e, mqtt_test_broker::BrokerEvent::Unsubscribed(_))))
            .await
    );
    broker.hold_acks();
    reports.remove("RetiredLight");
    assert!(broker.wait_until(Duration::from_secs(5), |b| !b.received_on(&topic).is_empty()).await);
    assert_eq!(reports.model_sealed().retractions.len(), 1, "enqueue alone discarded cleanup");
    broker.release_acks();
    // No new reports: the pump's PUBACK progress must wake the idle session.
    assert!(
        broker.wait_until(Duration::from_secs(5), |_| reports.model_sealed().retractions.is_empty()).await,
        "acknowledged cleanup stayed in the reconnect model"
    );
    stop.send(true).unwrap();
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), running).await, Ok(Ok(SessionEnd::Shutdown))));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_sealed_cleanup_cannot_acknowledge_a_new_removal_of_the_same_name() {
    for full_model in [false, true] {
        let broker = FakeBroker::start().await;
        broker.cap_connections(5);
        let rig = rig_on(broker.port());
        let reports = &rig.device.reports;
        let (client, events) = client(&rig.shared);
        let (_pump, mut incoming) = Pump::start(events, rig.shared.outage.clone(), Duration::from_secs(10), || {});
        assert!(matches!(tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await, Ok(Some(PumpEvent::Connected))));
        let mut batch = Batch::default();
        reports.remove("RetiredLight");
        if full_model {
            let sealed = reports.model_sealed();
            reports.state("RetiredLight", crate::PropertyMap::new(), false);
            reports.remove("RetiredLight");
            batch.add_model(&rig.device, sealed, false);
        } else {
            let sealed = reports.take_sealed();
            reports.state("RetiredLight", crate::PropertyMap::new(), false);
            reports.remove("RetiredLight");
            batch.add(&rig.device, sealed);
        }
        let newer = reports.model_sealed().retractions["RetiredLight"];
        assert!(tokio::time::timeout(
            Duration::from_secs(5),
            batch.publish(&rig.shared, &client, &IN_TURN, usize::MAX, MAX_PACKET_SIZE as usize)
        )
        .await
        .is_ok());
        assert!(broker.wait_until(Duration::from_secs(5), |_| incoming.line().acknowledged() >= 1).await);
        reports.retire_acknowledged_removals(incoming.line().acknowledged());
        assert_eq!(reports.model_sealed().retractions["RetiredLight"], newer, "old sealed model={full_model} retired the newer removal");
        assert!(!reports.removals_inflight(), "the newer removal was incorrectly marked sent");
    }
}

#[test]
fn r1_state_and_error_wire_properties() {
    let mut device = metadata_device();
    device.tag = Some("host".into());
    let id = "ab".repeat(32);
    let context = crate::RequestContext::default().with_request_id(Some(&id)).unwrap();
    device.reports.state_with_context("t", Default::default(), false, &context);
    device.reports.request_error(ErrorReport::new(Reason::Refused, "expired").context(&context));
    device.reports.error(ErrorReport::new(Reason::Rejected, "bad").context(&context));
    let mut batch = Batch::default();
    batch.add(&device, device.reports.take_sealed());
    let state = &batch.model[0];
    assert!(state.retain, "answer State is retained");
    assert!(state.properties.user_properties.contains(&("via".into(), "host".into())), "host State retains via");
    assert!(!state.properties.user_properties.iter().any(|(key, _)| key == "request-id"), "State omits request-id");
    for error in [&batch.answers[0], &batch.unsolicited[0]] {
        assert!(!error.retain, "terminal errors are transient");
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&error.payload).unwrap()["request-id"], id, "Error body identifies request");
        assert!(error.properties.user_properties.contains(&("request-id".into(), id.clone())), "Error user property identifies request");
    }
}

#[test]
fn r1_budget_rollback_preserves_old_coverage_and_refuses_only_incoming_id() {
    use crate::mailbox::Work;
    let mut device = metadata_device();
    device.mailbox = Mailbox::with_byte_limit(Some(2048));
    device.mailbox.bind_reports(&device.reports);
    device.mailbox.install_observer(&device.reports, Some(Box::<crate::test_support::Coverage>::default()));
    device.mailbox.connected();
    let topic = device.topics.desired_target("t1");
    device.reports.state("t1", Default::default(), false);
    device.reports.take();
    let send = |body, id: &str| {
        let props = PublishProperties { user_properties: vec![("request-id".into(), id.into())], ..Default::default() };
        route(
            &device,
            &topic,
            &Publish::new(topic.clone(), QoS::AtLeastOnce, serde_json::to_vec(&body).unwrap(), Some(props)),
            Instant::now(),
        );
    };
    let old = "f".repeat(64);
    let incoming = "a".repeat(64);
    send(serde_json::json!({"f1":1}), &old);
    send(serde_json::json!({"f1":2,"new":"z".repeat(8192)}), &incoming);
    let failed = device.reports.take();
    assert_eq!(failed.answer_errors.len(), 1, "ByteLimit refuses exactly the incoming packet");
    assert_eq!(
        failed.answer_errors[0].context.request_id(),
        Some(incoming.as_str()),
        "rolled-back displacement emits no Error for the restored request"
    );
    assert!(failed.states.is_empty(), "byte refusal never reasserts State");
    assert!(
        matches!(device.mailbox.try_take(),Some(Work::Apply {values,..}) if values.len()==1 && values[0].value==1),
        "rollback restores all old pending values"
    );
    device.mailbox.applied(false);
    assert!(
        matches!(device.mailbox.try_take(),Some(Work::Answer{answered,..}) if answered.len()==1 && answered["f1"].request_id==old),
        "rollback restores the old obligation with its own token"
    );
    device.mailbox.answered("t1");
    assert!(device.mailbox.try_take().is_none(), "a rejected packet earns no extra read");
}

#[test]
fn r1_command_coverage_is_sealed_on_state_before_the_event() {
    let mut device = metadata_device();
    device.tag = Some("host".into());
    device.mailbox.bind_reports(&device.reports);
    device.mailbox.install_observer(&device.reports, Some(Box::<crate::test_support::Coverage>::default()));
    let reporter = crate::Reporter::new(device.reports.clone());
    let fields = |v| serde_json::json!({"f1":v}).as_object().unwrap().clone();
    let context = |seq| {
        crate::RequestContext::default().with_field_order([("f1".into(), crate::FieldOrder { sample_seq: seq, change_seq: seq })].into())
    };
    reporter.state_with_context("t1", fields(-30), false, &context(11));
    device.reports.take();
    reporter.report_answered_state("t1", fields(-40), &[("f1", "resync")], &context(10));
    device.reports.event(Outbound { context: context(10), topic: Some(device.topics.event()), payload: b"{}".to_vec(), correlation: None });
    let mut batch = Batch::default();
    batch.add(&device, device.reports.take_sealed());
    let output: Vec<_> = IN_TURN.into_iter().flat_map(|part| batch.drain(part)).collect();
    assert_eq!(output.len(), 2, "command resync seals one State and one event reply");
    assert_eq!(output[0].topic, device.topics.state("t1"), "the command's State precedes its Event");
    assert_eq!(output[1].topic, device.topics.event(), "command reply follows verified coverage");
    let mut replay = Batch::default();
    replay.add_model(&device, device.reports.model_sealed(), false);
    for state in [&output[0], &replay.model[0]] {
        assert!(state.retain, "both seal and reconnect send retained State");
        assert!(state.properties.user_properties.contains(&("via".into(), "host".into())), "observer preserves the host via tag");
        assert!(
            state.properties.user_properties.contains(&("coverage".into(), "resync/true".into())),
            "coverage properties identify the overtaken command sample"
        );
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&state.payload).unwrap()["f1"], -30, "resync keeps the newer merged value");
    }
}

#[test]
fn r1_ingress_refusals_do_not_touch_the_model_or_earn_an_answer() {
    for why in ["retained", "malformed", "unmapped", "retired"] {
        let device = metadata_device();
        device.mailbox.bind_reports(&device.reports);
        device.mailbox.connected();
        let table = crate::TargetGenerations { instance: "instance".into(), targets: [("t1".into(), "current".into())].into() };
        device.reports.install_policy(crate::RequestPolicy::Fenced(table));
        device.reports.state_with_context("t1", Default::default(), false, &crate::RequestContext::new("current").unwrap());
        device.reports.take();
        let target = if why == "unmapped" { "other" } else { "t1" };
        let generation = if why == "retired" { "retired" } else { "current" };
        let topic = device.topics.desired_target(target);
        let props = PublishProperties { user_properties: vec![("target-generation".into(), generation.into())], ..Default::default() };
        let mut packet = Publish::new(
            topic.clone(),
            QoS::AtLeastOnce,
            if why == "malformed" { b"?".to_vec() } else { br#"{"f1":1}"#.to_vec() },
            Some(props),
        );
        packet.retain = why == "retained";
        route(&device, &topic, &packet, Instant::now());
        let changes = device.reports.take();
        assert_eq!(changes.errors.len() + changes.answer_errors.len(), 1, "{why} ingress rejection emits its own Error");
        assert!(changes.states.is_empty(), "a {why} ingress rejection earns zero wire States");
        assert!(device.mailbox.try_take().is_none(), "a {why} ingress rejection leaves no write or answer");
        assert!(device.reports.values_of("other").is_none(), "refusal creates no model for an unmapped name");
    }
}
