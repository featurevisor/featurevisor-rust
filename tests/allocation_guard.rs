// This integration test is intentionally the only test in its binary. The
// process-wide allocator counters must not include other tests' allocations.
use featurevisor::{context, create_featurevisor, DatafileInput, FeaturevisorOptions};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAllocator;
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new_size, Ordering::Relaxed);
        System.realloc(ptr, old, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn counts(f: impl Fn()) -> (usize, usize) {
    const READS: usize = 16;
    let before_allocations = ALLOCATIONS.load(Ordering::Relaxed);
    let before_bytes = BYTES.load(Ordering::Relaxed);
    for _ in 0..READS {
        f();
    }
    (
        (ALLOCATIONS.load(Ordering::Relaxed) - before_allocations) / READS,
        (BYTES.load(Ordering::Relaxed) - before_bytes) / READS,
    )
}

#[test]
fn plain_getters_do_not_copy_rule_or_variation_payloads() {
    let mut variables = serde_json::Map::new();
    for index in 0..8 {
        variables.insert(format!("v{index}"), Value::String("x".repeat(1024)));
    }
    let overrides: Vec<_> = (0..64)
        .map(|index| {
            json!({
                "key": format!("candidate{index}"),
                "segments": if index == 63 { "*" } else { "missing" },
                "value": "x".repeat(1024)
            })
        })
        .collect();
    let input = json!({
        "schemaVersion": "2", "revision": "allocations", "segments": {},
        "features": {
            "simple": {"bucketBy": "userId", "traffic": [{
                "key": "rule", "segments": "*", "percentage": 100000, "enabled": true
            }]},
            "rich": {"bucketBy": "userId", "variations": [{
                "value": "A", "variables": variables
            }], "traffic": [{
                "key": "rule", "segments": "*", "percentage": 100000,
                "variation": "A", "variables": variables
            }]}
        },
        "variables": {"long_scan": {"type": "string", "defaultValue": "default",
            "overrides": overrides}}
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(input.to_string())),
        ..Default::default()
    });
    let context = context!("userId" => "one");
    assert!(f.is_enabled("simple", Some(&context)));
    assert_eq!(
        f.get_variation("rich", Some(&context), None).as_deref(),
        Some("A")
    );
    assert!(f.evaluate_flag("simple", Some(&context)).traffic.is_some());
    let detailed = f.evaluate_variation("rich", Some(&context), None);
    assert!(detailed.traffic.is_some());
    assert!(detailed.variation.is_some());
    assert_eq!(
        f.get_global_variable("long_scan", None, None)
            .unwrap()
            .to_json(),
        json!("x".repeat(1024))
    );
    assert_eq!(
        f.evaluate_global_variable("long_scan", None, None)
            .variable
            .unwrap()
            .overrides
            .len(),
        64
    );

    let (flag_allocations, flag_bytes) = counts(|| {
        assert!(std::hint::black_box(f.is_enabled("simple", Some(&context))));
    });
    let (variation_allocations, variation_bytes) = counts(|| {
        assert_eq!(
            std::hint::black_box(f.get_variation("rich", Some(&context), None)).as_deref(),
            Some("A")
        );
    });
    let (global_allocations, global_bytes) = counts(|| {
        assert!(std::hint::black_box(f.get_global_variable("long_scan", None, None)).is_some());
    });
    eprintln!("flag: {flag_allocations} allocations, {flag_bytes} bytes; variation: {variation_allocations} allocations, {variation_bytes} bytes");
    assert!(
        flag_allocations <= 50,
        "simple flag allocation regression: {flag_allocations}"
    );
    assert!(
        variation_allocations <= 100,
        "rich variation allocation regression: {variation_allocations}"
    );
    assert!(
        variation_bytes <= 16_000,
        "rich variation byte regression: {variation_bytes}"
    );
    assert!(
        global_bytes <= 16_000,
        "long scan definition copy regression: {global_bytes}"
    );
    assert!(
        global_allocations <= 100,
        "long scan allocation regression: {global_allocations}"
    );

    let mut wide_context = context.clone();
    for index in 0..32 {
        wide_context.insert(format!("unused{index}"), "value".into());
    }
    let narrow = counts(|| {
        std::hint::black_box(f.is_enabled("simple", Some(&context)));
    });
    let wide = counts(|| {
        std::hint::black_box(f.is_enabled("simple", Some(&wide_context)));
    });
    // Effective context and caller context each own their keys and strings.
    // An unused root options snapshot would add another two complete copies.
    assert!(
        wide.0 <= narrow.0 + 4 * 32 + 4,
        "root context copy allocation growth: narrow {narrow:?}, wide {wide:?}"
    );

    for schema in ["2", "4"] {
        let selector = json!([
            {"attribute":"country","operator":"equals","value":"nl"},
            {"attribute":"device","operator":"equals","value":"mobile"}
        ]);
        let input = json!({"schemaVersion":schema,"revision":"warm-predicates",
            "segments":{"eligible":{"conditions":selector.to_string()}},
            "features":{"flag":{"bucketBy":"userId","traffic":[
                {"key":"eligible","conditions":"eligible","percentage":100000}]}},
            "variables":{"settings":{"type":"object","defaultValue":{"currency":"USD","retries":0},
                "overrides":[{"conditions":"eligible","value":{"currency":"EUR","retries":2}}]}}});
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(input.to_string())),
            ..Default::default()
        });
        let context = context!("country" => "nl", "device" => "mobile", "userId" => "one");
        let expected = json!({"currency":"EUR","retries":2});
        for _ in 0..2 {
            assert!(f.is_enabled("flag", Some(&context)));
            assert_eq!(
                f.get_global_variable("settings", Some(&context), None)
                    .unwrap()
                    .to_json(),
                expected
            );
        }
        let flag = counts(|| {
            std::hint::black_box(f.is_enabled("flag", Some(&context)));
        });
        let global = counts(|| {
            std::hint::black_box(f.get_global_variable("settings", Some(&context), None));
        });
        eprintln!("warm schema {schema}: flag {} allocations, {} bytes; global object {} allocations, {} bytes", flag.0, flag.1, global.0, global.1);
        // Warm predicates must not clone their JSON object maps before decoding.
        assert!(
            flag.0 <= 64 && flag.1 <= 3200,
            "schema {schema} flag: {flag:?}"
        );
        assert!(
            global.0 <= 70 && global.1 <= 4200,
            "schema {schema} global: {global:?}"
        );
        f.close();
    }

    // A getter's debug diagnostic, with the evaluation written out, is built only when
    // something receives that level: a handler at warn costs a getter nothing more.
    let datafile = json!({"schemaVersion":"4","revision":"debug","segments":{},"variables":{},
        "features":{"flag":{"hash":"f","bucketBy":"userId","traffic":[
            {"key":"all","conditions":"*","percentage":100000}]}}});
    let at = |level: Option<featurevisor::LogLevel>| {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(datafile.to_string())),
            log_level: level,
            on_diagnostic: level.map(|_| {
                std::sync::Arc::new(|_: &featurevisor::Diagnostic| {})
                    as featurevisor::DiagnosticHandler
            }),
            ..Default::default()
        });
        assert!(f.is_enabled("flag", Some(&context)));
        counts(|| {
            std::hint::black_box(f.is_enabled("flag", Some(&context)));
        })
    };
    let (nobody, warn, debug) = (
        at(None),
        at(Some(featurevisor::LogLevel::Warn)),
        at(Some(featurevisor::LogLevel::Debug)),
    );
    eprintln!("debug diagnostics: nobody {nobody:?}, warn {warn:?}, debug {debug:?}");
    assert_eq!(
        nobody.0, warn.0,
        "a debug diagnostic nobody receives was built"
    );
    assert!(debug.0 > warn.0, "a received debug diagnostic: {debug:?}");
}
