use featurevisor::{
    create_featurevisor, DatafileInput, Diagnostic, EventDetails, EventName, FeaturevisorOptions,
    LogLevel,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[test]
fn cold_stringified_mixed_graphs_propagate_changes_additions_and_removals_without_diagnostics() {
    let mut data = json!({"schemaVersion":"4","revision":"initial","segments":{
        "feature":{"conditions":json!({"feature":"base"}).to_string()},
        "alias":{"conditions":"feature"},
        "coldBroken":{"conditions":"{broken"}
    },"features":{
        "base":{"hash":"base1","bucketBy":"userId","traffic":[]},
        "consumer":{"hash":"consumer","bucketBy":"userId","conditions":{"variable":"alias" ,"operator":"notNull"},"traffic":[]}
    },"variables":{
        "bridge":{"hash":"bridge","type":"boolean","defaultValue":true,"conditions":"alias"},
        "alias":{"hash":"alias","type":"boolean","compose":"bridge"},
        "map":{"hash":"map","type":"object","compose":[{"key":"flag","feature":"consumer"}]},
        "unrelated":{"hash":"unrelated","type":"object","defaultValue":{"feature":"base","conditions":"alias"}}
    }});
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let copy = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |d: &Diagnostic| {
            copy.lock().unwrap().push(d.clone());
        })),
        ..Default::default()
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let copy = Arc::clone(&events);
    let unsubscribe = f.on(
        EventName::DatafileSet,
        Arc::new(move |event| {
            if let EventDetails::DatafileSet(details) = event {
                copy.lock().unwrap().push(details.clone());
            }
        }),
    );
    let partial = json!({"schemaVersion":"4","revision":"changed","segments":{},"features":{"base":{"hash":"base2","bucketBy":"userId","traffic":[]}},"variables":{}});
    assert!(f.set_datafile(DatafileInput::Json(partial.to_string()), false));
    let changed = events.lock().unwrap().last().unwrap().clone();
    assert_eq!(changed.features, vec!["base", "consumer"]);
    assert_eq!(changed.variables, vec!["alias", "bridge", "map"]);
    data["features"].as_object_mut().unwrap().remove("base");
    data["revision"] = json!("removed");
    assert!(f.set_datafile(DatafileInput::Json(data.to_string()), true));
    let changed = events.lock().unwrap().last().unwrap().clone();
    assert_eq!(changed.features, vec!["base", "consumer"]);
    assert_eq!(changed.variables, vec!["alias", "bridge", "map"]);
    assert!(diagnostics.lock().unwrap().is_empty());
    assert!(f.set_datafile(DatafileInput::Json(partial.to_string()), false));
    assert_eq!(
        events.lock().unwrap().last().unwrap().variables,
        vec!["alias", "bridge", "map"]
    );
    assert!(diagnostics.lock().unwrap().is_empty());
    assert_eq!(
        f.get_segment("coldBroken").unwrap().conditions,
        json!({"or":[]})
    );
    assert_eq!(diagnostics.lock().unwrap().len(), 1);
    assert_eq!(
        diagnostics.lock().unwrap()[0].details["conditions"],
        Value::String("{broken".into())
    );
    unsubscribe();
    f.close();
}
