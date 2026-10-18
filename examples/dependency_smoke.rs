#[path = "../tests/fixtures/dependency_smoke.rs"]
mod dependency_smoke;

fn main() {
    if let Some(profile) = std::env::args().nth(1) {
        assert_eq!(cfg!(panic = "abort"), profile == "dependency-abort");
    }
    dependency_smoke::run();
}
