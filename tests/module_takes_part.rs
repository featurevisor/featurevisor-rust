use featurevisor::{
    create_featurevisor, DatafileInput, EvaluateOptions, Evaluation, FeaturevisorModule,
    FeaturevisorOptions, LogLevel, ModuleApi,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A module whose hooks count their calls, and that says whether it takes part.
struct Counting {
    name: &'static str,
    takes_part: bool,
    setup: AtomicUsize,
    hooks: AtomicUsize,
}

impl FeaturevisorModule for Counting {
    fn name(&self) -> Option<&str> {
        Some(self.name)
    }

    fn setup(&self, _api: &ModuleApi) {
        self.setup.fetch_add(1, Ordering::SeqCst);
    }

    fn takes_part_in_evaluations(&self) -> bool {
        self.takes_part
    }

    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.hooks.fetch_add(1, Ordering::SeqCst);
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _options: &EvaluateOptions) -> Evaluation {
        self.hooks.fetch_add(1, Ordering::SeqCst);
        evaluation
    }
}

fn instance() -> featurevisor::Featurevisor {
    create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            json!({
                "schemaVersion": "4", "revision": "1", "segments": {},
                "features": {"gate": {"bucketBy": "userId", "traffic": [
                    {"key": "all", "conditions": "*", "percentage": 100000}]}},
                "variables": {}
            })
            .to_string(),
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    })
}

fn counting(name: &'static str, takes_part: bool) -> Arc<Counting> {
    Arc::new(Counting {
        name,
        takes_part,
        setup: AtomicUsize::new(0),
        hooks: AtomicUsize::new(0),
    })
}

#[test]
fn a_module_that_takes_no_part_is_set_up_but_never_runs_in_evaluations() {
    let f = instance();
    let module = counting("counting", false);
    let remove = f.add_module(module.clone()).expect("added");

    assert!(f.is_enabled("gate", None));
    assert!(f.has_module("counting"));
    assert_eq!(module.setup.load(Ordering::SeqCst), 1);
    assert_eq!(module.hooks.load(Ordering::SeqCst), 0);

    remove();
    assert!(!f.has_module("counting"));
    assert!(f.is_enabled("gate", None));
}

#[test]
fn a_module_that_takes_part_runs_by_default_and_stops_once_removed() {
    let f = instance();
    let module = counting("counting", true);
    let remove = f.add_module(module.clone()).expect("added");

    assert!(f.is_enabled("gate", None));
    assert_eq!(module.hooks.load(Ordering::SeqCst), 2);

    remove();
    assert!(f.is_enabled("gate", None));
    assert_eq!(module.hooks.load(Ordering::SeqCst), 2);
}

#[test]
fn removing_one_of_two_modules_keeps_the_other_running() {
    let f = instance();
    let silent = counting("silent", false);
    let active = counting("active", true);
    let remove_silent = f.add_module(silent.clone()).expect("added");
    let _remove_active = f.add_module(active.clone()).expect("added");

    remove_silent();
    assert!(f.is_enabled("gate", None));
    assert_eq!(active.hooks.load(Ordering::SeqCst), 2);
    assert_eq!(silent.hooks.load(Ordering::SeqCst), 0);
}
