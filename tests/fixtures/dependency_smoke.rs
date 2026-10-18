use featurevisor::{
    create_featurevisor, ConfigureBucketKeyOptions, ConfigureBucketValueOptions, DatafileInput,
    EvaluateOptions, Evaluation, EvaluationReason, Featurevisor, FeaturevisorModule,
    FeaturevisorOptions,
};
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

thread_local! {
    static REQUEST_CONTEXT: Cell<u32> = const { Cell::new(0) };
}

fn datafile() -> Value {
    json!({"schemaVersion":"4","revision":"smoke","segments":{},"features":{},
        "variables":{"safe":{"type":"integer","defaultValue":7}}})
}

fn instance(data: &Value, modules: Vec<Arc<dyn FeaturevisorModule>>) -> Featurevisor {
    create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        modules,
        ..Default::default()
    })
}

fn failed(evaluation: Evaluation, message: &str) {
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert_eq!(evaluation.error.as_deref(), Some(message));
    assert!(evaluation.variable_value.is_none());
    assert!(evaluation.enabled != Some(true));
}

fn failures_and_recovery() {
    let mut data = datafile();
    data["segments"]["cycle"] = json!({"conditions":{"not":["cycle"]}});
    data["features"]["cycle"] = json!({"bucketBy":"userId","conditions":"cycle","traffic":[]});
    data["variables"]["cycle"] = json!({"type":"object","compose":"cycle"});
    data["variables"]["bad"] =
        json!({"type":"object","compose":[{"key":"constructor","variable":"safe"}]});
    data["variables"]["invalid"] = json!({"type":"object","compose":[{"key":"missing"}]});
    data["variables"]["partial"] = json!({"type":"object","compose":[
        {"key":"good","variable":"safe"},{"key":"bad","variable":"bad"}]});
    data["variables"]["negated"] = json!({"type":"boolean","defaultValue":true,
        "conditions":{"not":[{"variable":"cycle","operator":"isNull"}]}});
    for index in 0..257 {
        data["variables"][format!("v{index}")] = json!({"type":"integer",
            "compose": if index == 256 {"safe".into()} else {format!("v{}", index + 1)}});
    }
    let f = instance(&data, vec![]);
    for _ in 0..2 {
        failed(
            f.evaluate_flag("cycle", None),
            "Circular variable requirement",
        );
        assert!(!f.is_enabled("cycle", None));
        for key in ["cycle", "negated"] {
            failed(
                f.evaluate_global_variable(key, None, None),
                "Circular variable requirement",
            );
            assert_eq!(f.get_global_variable(key, None, None), None);
        }
        for key in ["bad", "partial"] {
            failed(
                f.evaluate_global_variable(key, None, None),
                "Invalid composition property",
            );
        }
        failed(
            f.evaluate_global_variable("invalid", None, None),
            "Invalid composition source",
        );
        failed(
            f.evaluate_global_variable("v0", None, None),
            "Evaluation dependency depth exceeded",
        );
        assert_eq!(f.get_global_variable_integer("safe", None, None), Some(7));
        assert_eq!(f.get_global_variable_integer("v1", None, None), Some(7));
    }
    data["variables"]["cycle"] = json!({"type":"integer","defaultValue":9});
    assert!(f.set_datafile(DatafileInput::Json(data.to_string()), true));
    assert_eq!(f.get_global_variable_integer("cycle", None, None), Some(9));
    assert_eq!(
        f.evaluate_global_variable("negated", None, None).reason,
        EvaluationReason::VariableDefault
    );
    f.close();
}

struct Affinity {
    origin: ThreadId,
    observations: Mutex<Vec<(&'static str, ThreadId, u32)>>,
}

impl Affinity {
    fn record(&self, phase: &'static str) {
        self.observations.lock().unwrap().push((
            phase,
            thread::current().id(),
            REQUEST_CONTEXT.with(Cell::get),
        ));
    }
}

impl FeaturevisorModule for Affinity {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.record("before");
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        self.record("after");
        evaluation
    }

    fn bucket_key(&self, options: ConfigureBucketKeyOptions) -> String {
        self.record("bucket_key");
        options.bucket_key
    }

    fn bucket_value(&self, options: ConfigureBucketValueOptions) -> u32 {
        self.record("bucket_value");
        options.bucket_value
    }
}

fn deep_callbacks_stay_on_thread() {
    REQUEST_CONTEXT.with(|value| value.set(42));
    for depth in [20, 256] {
        let module = Arc::new(Affinity {
            origin: thread::current().id(),
            observations: Mutex::new(Vec::new()),
        });
        let mut data = datafile();
        for index in 0..=depth {
            data["features"][format!("f{index}")] = json!({"bucketBy":"userId",
                "conditions": if index == depth {json!("*")} else {json!({"feature":format!("f{}",index+1)})},
                "traffic":[{"key":"all","conditions":"*","percentage":100000}]});
            if index < depth {
                data["variables"][format!("v{index}")] = json!({"type":"integer",
                    "compose":if index == depth - 1 {"safe".into()} else {format!("v{}",index+1)}});
            }
        }
        let f = instance(&data, vec![module.clone()]);
        for _ in 0..2 {
            assert!(f.is_enabled("f0", None));
            assert_eq!(f.get_global_variable_integer("v0", None, None), Some(7));
        }
        let observations = module.observations.lock().unwrap();
        for phase in ["before", "after", "bucket_key", "bucket_value"] {
            assert!(observations
                .iter()
                .any(|(observed, _, _)| *observed == phase));
        }
        assert!(observations.len() >= (depth + 1) * 8);
        assert!(observations
            .iter()
            .all(|(_, id, context)| *id == module.origin && *context == 42));
        drop(observations);
        f.close();
    }
    REQUEST_CONTEXT.with(|value| value.set(0));
}

struct ChangeSource {
    instance: Mutex<Option<Featurevisor>>,
    changed: AtomicBool,
    accepted: AtomicBool,
}

impl FeaturevisorModule for ChangeSource {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.variable_key.as_deref() == Some("source")
            && !self.changed.swap(true, Ordering::SeqCst)
        {
            let f = self.instance.lock().unwrap().as_ref().unwrap().clone();
            let update = json!({"schemaVersion":"4","revision":"callback","segments":{},"features":{},
                "variables":{"source":{"type":"object","compose":"root"}}});
            self.accepted.store(
                f.set_datafile(DatafileInput::Json(update.to_string()), false),
                Ordering::SeqCst,
            );
        }
        options
    }
}

fn callback_driven_cycle_and_source_replacement() {
    let mut data = datafile();
    data["variables"]["source"] = json!({"type":"integer","defaultValue":1});
    data["variables"]["root"] = json!({"type":"object","compose":[
        {"key":"safe","variable":"safe"},{"key":"source","variable":"source"}]});
    let module = Arc::new(ChangeSource {
        instance: Mutex::new(None),
        changed: AtomicBool::new(false),
        accepted: AtomicBool::new(false),
    });
    let f = instance(&data, vec![module.clone()]);
    *module.instance.lock().unwrap() = Some(f.clone());
    failed(
        f.evaluate_global_variable("root", None, None),
        "Circular variable requirement",
    );
    assert!(module.accepted.load(Ordering::SeqCst));
    assert_eq!(f.get_revision(), "callback");
    assert_eq!(f.get_global_variable("root", None, None), None);
    data["variables"]["source"] = json!({"type":"integer","defaultValue":11});
    assert!(f.set_datafile(DatafileInput::Json(data.to_string()), true));
    assert_eq!(
        f.get_global_variable("root", None, None).unwrap().to_json(),
        json!({"safe":7,"source":11})
    );
    f.close();
    module.instance.lock().unwrap().take();
}

pub fn run() {
    failures_and_recovery();
    deep_callbacks_stay_on_thread();
    callback_driven_cycle_and_source_replacement();
}
