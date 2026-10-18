use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

#[test]
fn deprecated_features_and_variables_use_one_code_per_kind() {
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = Arc::clone(&captured);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            r#"{"schemaVersion":"4","revision":"1","segments":{},"features":{"legacy":{"deprecated":true,"bucketBy":"userId","variablesSchema":{"old":{"type":"string","defaultValue":"x","deprecated":true}},"traffic":[{"key":"all","conditions":"*","percentage":100000,"allocation":[]}]}},"variables":{"oldGlobal":{"type":"string","defaultValue":"y","deprecated":true}}}"#
                .to_string(),
        )),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            if diagnostic.code.contains("deprecated") {
                observed.lock().unwrap().push(diagnostic.code.clone());
            }
        })),
        ..Default::default()
    });
    let take = || std::mem::take(&mut *captured.lock().unwrap());

    f.is_enabled("legacy", None);
    assert_eq!(
        take().into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(["deprecated_feature".to_string()])
    );

    f.get_variable("legacy", "old", None, None);
    assert_eq!(
        take().into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "deprecated_feature".to_string(),
            "deprecated_variable".to_string()
        ])
    );

    f.get_global_variable("oldGlobal", None, None);
    assert_eq!(take(), vec!["deprecated_variable".to_string()]);
}
