use featurevisor::{
    create_featurevisor, ConfigureBucketKeyOptions, ConfigureBucketValueOptions, DatafileInput,
    EvaluateOptions, Evaluation, Featurevisor, FeaturevisorModule, FeaturevisorOptions,
    Unsubscribe,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

const PHASES: [&str; 4] = ["before", "key", "value", "after"];

struct State {
    owner: Mutex<Option<Featurevisor>>,
    trace: Mutex<Vec<String>>,
    closed: Mutex<Vec<String>>,
    changed: Mutex<bool>,
    unsubscribe: Mutex<Option<Unsubscribe>>,
    global: bool,
    phase: usize,
    action: &'static str,
}

struct Module {
    name: &'static str,
    state: Arc<State>,
}

impl Module {
    fn record(&self, phase: usize, active: bool) {
        if !active {
            return;
        }
        self.state
            .trace
            .lock()
            .unwrap()
            .push(format!("{}:{}", PHASES[phase], self.name));
        let mutate = {
            let mut changed = self.state.changed.lock().unwrap();
            let mutate = self.name == "first" && phase == self.state.phase && !*changed;
            *changed |= mutate;
            mutate
        };
        if mutate {
            let owner = self.state.owner.lock().unwrap().as_ref().unwrap().clone();
            if self.state.action == "unsubscribe" {
                let unsubscribe = self.state.unsubscribe.lock().unwrap().take().unwrap();
                unsubscribe();
            } else if self.state.action != "add" {
                owner.remove_module("other");
            }
            if matches!(self.state.action, "add" | "remove_add") {
                owner.add_module(Arc::new(Module {
                    name: "late",
                    state: self.state.clone(),
                }));
            }
        }
    }

    fn active(&self, options: &EvaluateOptions) -> bool {
        if self.state.global {
            options.variable_key.as_deref() == Some("subject")
        } else {
            options.feature_key == "gate"
        }
    }
}

impl FeaturevisorModule for Module {
    fn name(&self) -> Option<&str> {
        Some(self.name)
    }
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.record(0, self.active(&options));
        options
    }
    fn bucket_key(&self, options: ConfigureBucketKeyOptions) -> String {
        self.record(1, true);
        options.bucket_key
    }
    fn bucket_value(&self, options: ConfigureBucketValueOptions) -> u32 {
        self.record(2, true);
        options.bucket_value
    }
    fn after_evaluation(&self, result: Evaluation, options: &EvaluateOptions) -> Evaluation {
        self.record(3, self.active(options));
        result
    }
    fn close(&self) {
        self.state.closed.lock().unwrap().push(self.name.into());
    }
}

#[test]
fn module_phase_snapshot_matrix() {
    for global in [false, true] {
        for phase in 0..4 {
            for action in ["add", "remove_add", "remove", "unsubscribe"] {
                let state = Arc::new(State {
                    owner: Mutex::new(None),
                    trace: Mutex::new(Vec::new()),
                    closed: Mutex::new(Vec::new()),
                    changed: Mutex::new(false),
                    unsubscribe: Mutex::new(None),
                    global,
                    phase,
                    action,
                });
                let f = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(DatafileInput::Json(
                        json!({
                            "schemaVersion":"4", "revision":"phases", "segments":{},
                            "features":{"gate":{"bucketBy":"userId","traffic":[
                                {"key":"all","conditions":"*","percentage":100000}]}},
                            "variables":{"subject":{"type":"string","defaultValue":"matched",
                                "conditions":{"feature":"gate"}}}
                        })
                        .to_string(),
                    )),
                    ..Default::default()
                });
                *state.owner.lock().unwrap() = Some(f.clone());
                f.add_module(Arc::new(Module {
                    name: "first",
                    state: state.clone(),
                }));
                *state.unsubscribe.lock().unwrap() = f.add_module(Arc::new(Module {
                    name: "other",
                    state: state.clone(),
                }));
                let evaluate = || {
                    if global {
                        assert_eq!(
                            f.evaluate_global_variable("subject", None, None)
                                .variable_value
                                .unwrap()
                                .to_json(),
                            json!("matched")
                        );
                    } else {
                        assert!(f.is_enabled("gate", None));
                    }
                };
                evaluate();
                let mut after = vec!["first"];
                if action == "add" {
                    after.push("other");
                }
                if matches!(action, "add" | "remove_add") {
                    after.push("late");
                }
                let expected: Vec<_> = PHASES
                    .iter()
                    .enumerate()
                    .flat_map(|(index, phase_name)| {
                        let members = if index <= phase {
                            vec!["first", "other"]
                        } else {
                            after.clone()
                        };
                        members
                            .into_iter()
                            .map(move |name| format!("{phase_name}:{name}"))
                    })
                    .collect();
                assert_eq!(
                    *state.trace.lock().unwrap(),
                    expected,
                    "global={global} phase={phase} action={action}"
                );
                assert_eq!(
                    *state.closed.lock().unwrap(),
                    if action == "add" {
                        vec![]
                    } else {
                        vec!["other".to_string()]
                    }
                );
                state.trace.lock().unwrap().clear();
                evaluate();
                let expected: Vec<_> = PHASES
                    .iter()
                    .flat_map(|phase| after.iter().map(move |name| format!("{phase}:{name}")))
                    .collect();
                assert_eq!(
                    *state.trace.lock().unwrap(),
                    expected,
                    "next global={global} phase={phase} action={action}"
                );
                f.close();
                state.owner.lock().unwrap().take();
                state.unsubscribe.lock().unwrap().take();
            }
        }
    }
}
