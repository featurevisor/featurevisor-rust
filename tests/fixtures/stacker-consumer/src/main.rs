fn main() {
    let sdk = featurevisor::create_featurevisor(Default::default());
    assert!(!stacker::maybe_grow(64 * 1024, 1024 * 1024, || sdk.is_enabled("missing", None)));
    sdk.close();
}
