//! Exercise both builders' `assume` policies through the MQTT pump.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mqtt_bridge_kit::topics::Topics;
use mqtt_bridge_kit::{
    AssumePolicy, Bridge, CommandCall, DeviceDriver, DriverInfo, Host, LinkContext, LinkError, OpError, PropertyMap, Scope, TargetState,
};
use mqtt_test_broker::{FakeBroker, SendOptions};
use serde_json::{json, Value};

struct MetadataOnly {
    actuator_calls: Arc<AtomicUsize>,
}

impl DeviceDriver for MetadataOnly {
    fn info(&self) -> DriverInfo {
        DriverInfo::default()
    }
    async fn connect(&mut self, _: &mut LinkContext) -> Result<(), LinkError> {
        Ok(())
    }
    async fn disconnect(&mut self) {}
    async fn read_state(&mut self, _: Scope) -> Result<Vec<TargetState>, OpError> {
        Ok(vec![TargetState::new("observed", json!({"closed":false}).as_object().unwrap().clone())])
    }
    async fn configure(&mut self, _: &str, _: Option<&Value>) -> Result<(), OpError> {
        Ok(())
    }
    async fn apply(&mut self, _: &str, _: &PropertyMap) -> Result<(), OpError> {
        self.actuator_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn execute(&mut self, _: Option<&str>, _: &CommandCall) -> Result<Option<Value>, OpError> {
        self.actuator_calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

async fn exercise_builder(dynamic: bool, configured_only: bool) {
    let broker = FakeBroker::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let topics = Topics::new("AssumeProbe", "i").unwrap();
    let bound = Duration::from_secs(3);
    let running = if dynamic {
        let actuator_calls = calls.clone();
        let builder = Host::new("AssumeProbe").broker(&broker.address());
        let builder = if configured_only { builder.assume_policy(AssumePolicy::ConfiguredAssumed) } else { builder };
        let running = builder.device(move |_| Ok(MetadataOnly { actuator_calls: actuator_calls.clone() })).start().unwrap();
        broker.publish("AssumeProbe/Config/i", json!({"bridge":"AssumeProbe"}).to_string(), &SendOptions::default().retained());
        running
    } else {
        let builder = Bridge::new("AssumeProbe").instance("i").broker(&broker.address());
        let builder = if configured_only { builder.assume_policy(AssumePolicy::ConfiguredAssumed) } else { builder };
        builder.start(MetadataOnly { actuator_calls: calls.clone() }).unwrap()
    };
    assert!(broker.wait_for_subscription(&topics.command(), bound).await, "command subscription missing");
    assert!(broker.wait_until(bound, |b| b.received_on(&topics.status()).iter().any(|p| p.payload.as_ref() == b"connected")).await);

    let assume = |target| {
        let options = SendOptions::default().expiry(30);
        assert!(broker.publish(&topics.command(), json!({"target":target,"command":"assume","closed":true}).to_string(), &options));
    };
    let assumed_state = |target| {
        broker
            .received_on(&topics.state(target))
            .iter()
            .any(|p| serde_json::from_slice::<Value>(&p.payload).is_ok_and(|v| v["closed"] == true && v["assumed"] == true))
    };
    assume("observed");
    if configured_only {
        assert!(
            broker
                .wait_until(bound, |b| b.received_on(&topics.error()).iter().any(|p| {
                    serde_json::from_slice::<Value>(&p.payload).is_ok_and(|v| v["reason"] == "refused" && v["target"] == "observed")
                }))
                .await,
            "opt-in policy did not refuse the unconfigured observed target"
        );
        assert!(!assumed_state("observed"));

        broker.publish(&topics.config("cco"), json!({"feedback":"assumed"}).to_string(), &SendOptions::default().retained());
        // Config acceptance is asynchronous. Repeated metadata-only commands can cross that boundary safely.
        tokio::time::timeout(bound, async {
            while !assumed_state("cco") {
                assume("cco");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("accepted CCO assumption did not reach State");
    } else {
        assume("unknown");
        assert!(broker.wait_until(bound, |_| assumed_state("observed") && assumed_state("unknown")).await);
        assert!(broker.received_on(&topics.error()).is_empty());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "assume invoked physical actuator operations");
    assert!(running.stop().await);
}

#[tokio::test]
async fn fixed_builder_restriction_reaches_mqtt_without_actuator_calls() {
    exercise_builder(false, true).await;
}

#[tokio::test]
async fn dynamic_builder_restriction_reaches_mqtt_without_actuator_calls() {
    exercise_builder(true, true).await;
}

#[tokio::test]
async fn fixed_builder_defaults_to_unrestricted_assume() {
    exercise_builder(false, false).await;
}

#[tokio::test]
async fn dynamic_builder_defaults_to_unrestricted_assume() {
    exercise_builder(true, false).await;
}
