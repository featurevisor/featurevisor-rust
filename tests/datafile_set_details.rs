//! datafile_set details are worked out only when a listener or an info diagnostic
//! receiver reads them, as in JavaScript.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, DatafileSetDetails, Diagnostic,
    EventDetails, EventName, FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi,
    SpawnOptions,
};
use std::sync::{Arc, Mutex};

fn datafile(revision: &str, country: &str) -> DatafileInput {
    let traffic = serde_json::json!([{"key": "all", "conditions": "*", "percentage": 100000}]);
    DatafileInput::Json(
        serde_json::json!({
            "schemaVersion": "4",
            "revision": revision,
            "segments": {
                "netherlands": {"conditions": {"attribute": "country", "operator": "equals", "value": country}},
                "benelux": {"conditions": ["netherlands"]}
            },
            "features": {
                "checkout": {"hash": "checkout-1", "bucketBy": "userId", "conditions": "benelux", "traffic": traffic},
                "payments": {"hash": "payments-1", "bucketBy": "userId", "conditions": {"feature": "checkout"}, "traffic": traffic},
                "simple": {"hash": "simple-1", "bucketBy": "userId", "traffic": traffic}
            },
            "variables": {}
        })
        .to_string(),
    )
}

fn empty(revision: &str) -> DatafileInput {
    DatafileInput::Json(
        serde_json::json!({"schemaVersion": "4", "revision": revision, "segments": {}, "features": {}})
            .to_string(),
    )
}

fn diagnostics() -> (Arc<Mutex<Vec<Diagnostic>>>, featurevisor::DiagnosticHandler) {
    let seen: Arc<Mutex<Vec<Diagnostic>>> = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    (
        seen,
        Arc::new(move |diagnostic: &Diagnostic| record.lock().unwrap().push(diagnostic.clone())),
    )
}

fn recorder() -> (
    Arc<Mutex<Vec<DatafileSetDetails>>>,
    featurevisor::EventHandler,
) {
    let seen: Arc<Mutex<Vec<DatafileSetDetails>>> = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    (
        seen,
        Arc::new(move |details: &EventDetails| {
            if let EventDetails::DatafileSet(details) = details {
                record.lock().unwrap().push(details.clone());
            }
        }),
    )
}

fn context(country: &str) -> Context {
    Context::from([
        ("userId".to_string(), AttributeValue::from("user-4")),
        ("country".to_string(), AttributeValue::from(country)),
    ])
}

#[test]
fn an_update_nobody_reads_still_applies_and_reports_nothing() {
    let (seen, handler) = diagnostics();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", "nl")),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(handler),
        ..Default::default()
    });
    assert!(!f.is_enabled("payments", Some(&context("be"))));
    assert!(f.set_datafile(datafile("2", "be"), false));
    assert!(f.is_enabled("payments", Some(&context("be"))));
    assert!(f.set_datafile(empty("3"), false));
    assert_eq!(f.get_revision(), "3");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_late_listener_receives_what_a_fresh_instance_would() {
    let options = || FeaturevisorOptions {
        datafile: Some(datafile("1", "nl")),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    };
    let quiet = create_featurevisor(options());
    let listening = create_featurevisor(options());
    let (always, handler) = recorder();
    let _always = listening.on(EventName::DatafileSet, handler);
    for f in [&quiet, &listening] {
        f.set_datafile(datafile("2", "de"), false);
        f.set_datafile(datafile("3", "be"), true);
        f.set_datafile(empty("4"), false);
    }
    let (late, handler) = recorder();
    let _late = quiet.on(EventName::DatafileSet, handler);
    for f in [&quiet, &listening] {
        f.set_datafile(datafile("5", "lu"), false);
    }
    let late = late.lock().unwrap();
    assert_eq!(late.len(), 1);
    assert_eq!(late[0], *always.lock().unwrap().last().unwrap());
    assert_eq!(late[0].features, vec!["checkout", "payments"]);
    assert_eq!(late[0].segments, vec!["netherlands"]);
}

#[test]
fn set_log_level_info_brings_the_diagnostic_back() {
    let (seen, handler) = diagnostics();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", "nl")),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(handler),
        ..Default::default()
    });
    f.set_datafile(datafile("2", "de"), false);
    f.set_log_level(LogLevel::Info);
    f.set_datafile(datafile("3", "be"), false);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].code, "datafile_set");
    assert_eq!(
        seen[0].details.get("previousRevision"),
        Some(&serde_json::json!("2"))
    );
}

struct Probe(Mutex<Option<ModuleApi>>);

impl FeaturevisorModule for Probe {
    fn name(&self) -> Option<&str> {
        Some("details-test")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
}

#[test]
fn a_childs_listener_and_module_subscriptions_at_info_count() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", "nl")),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let child = f.spawn(context("be"), SpawnOptions::default());
    let (events, handler) = recorder();
    let stop = child.on(EventName::DatafileSet, handler);
    f.set_datafile(datafile("2", "be"), false);
    assert_eq!(events.lock().unwrap().len(), 1);
    stop();
    f.set_datafile(datafile("3", "de"), false);
    assert_eq!(events.lock().unwrap().len(), 1);

    let probe = Arc::new(Probe(Mutex::new(None)));
    f.add_module(probe.clone());
    let api = probe.0.lock().unwrap().clone().unwrap();
    let (warn, handler) = diagnostics();
    let stop_warn = api.on_diagnostic(handler, Some(LogLevel::Warn));
    f.set_datafile(datafile("4", "be"), false);
    assert!(warn.lock().unwrap().is_empty());
    let (info, handler) = diagnostics();
    let stop_info = api.on_diagnostic(handler, Some(LogLevel::Info));
    f.set_datafile(datafile("5", "de"), false);
    assert_eq!(
        info.lock()
            .unwrap()
            .iter()
            .map(|d| d.code.clone())
            .collect::<Vec<_>>(),
        vec!["datafile_set"]
    );
    stop_info();
    stop_warn();
    f.set_datafile(datafile("6", "be"), false);
    assert_eq!(info.lock().unwrap().len(), 1);
}
