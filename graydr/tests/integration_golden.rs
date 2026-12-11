//! Golden-output regression guard.
//!
//! This is the safety net for the compile-pipeline refactor AND a permanent
//! regression guard. It drives the REAL entry point (`run_compile` via
//! `CompileArgs` + `CompileHooks::default_ce()`, the same pattern as
//! `integration_wiring.rs` / `integration_output_validity.rs`) and asserts the
//! compiled output is BYTE-IDENTICAL to a committed fixture under
//! `graydr/tests/golden/`.
//!
//! Fixtures cover:
//!   * `examples/web-app-stack.gtpl` for aws, azure, gcp
//!   * each of the 10 reference modules' `modules/<m>/test_compile.gtpl`
//!     for aws, azure, gcp
//!
//! To (re)generate the fixtures after a PROVABLE, intentional behavior change,
//! run with `GRAYDR_UPDATE_GOLDEN=1`:
//!
//! ```text
//! GRAYDR_UPDATE_GOLDEN=1 cargo test --test integration_golden
//! ```
//!
//! Any UNINTENDED change to the compiled output means the assertion fails — do
//! NOT update the fixture to make it pass; fix the regression instead.

use std::path::{Path, PathBuf};

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::CompileHooks;

/// Every module that ships a `test_compile.gtpl` + `test_<provider>.yaml`.
const MODULES: &[&str] = &[
    "cache",
    "container_registry",
    "dns",
    "kubernetes",
    "load_balancer",
    "network",
    "object_storage",
    "queue",
    "relational_db",
    "secret_manager",
];

const PROVIDERS: &[&str] = &["aws", "azure", "gcp"];

fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is graydr/graydr; workspace root (repo root, holding
    // examples/ and modules/) is one level up.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("could not find workspace root")
        .to_path_buf()
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
}

/// Compile via the REAL pipeline and return the emitted output string.
fn compile(template: PathBuf, include_path: Vec<PathBuf>, properties: Vec<PathBuf>) -> String {
    let dir = tempfile::tempdir().expect("create temp dir");
    let output_path = dir.path().join("out.txt");

    let args = CompileArgs {
        template,
        include_path,
        properties,
        defines: vec![],
        output: Some(output_path.clone()),
    };

    let hooks = CompileHooks::default_ce();
    run_compile(args, &hooks).unwrap_or_else(|e| panic!("compile failed: {e:#}"));

    std::fs::read_to_string(&output_path).expect("read compiled output")
}

/// Compare `actual` against the committed fixture `fixture_name`. When
/// `GRAYDR_UPDATE_GOLDEN` is set, (re)writes the fixture instead of asserting.
fn assert_golden(fixture_name: &str, actual: &str) {
    let path = golden_dir().join(fixture_name);

    if std::env::var_os("GRAYDR_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(golden_dir()).expect("create golden dir");
        std::fs::write(&path, actual)
            .unwrap_or_else(|e| panic!("writing golden fixture {}: {e}", path.display()));
        return;
    }

    let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "reading golden fixture {} failed: {e}. \
             Generate fixtures with GRAYDR_UPDATE_GOLDEN=1.",
            path.display()
        )
    });

    assert_eq!(
        actual, expected,
        "compiled output for '{fixture_name}' is NOT byte-identical to the \
         committed golden fixture. If this is an intended, provable correctness \
         improvement, regenerate with GRAYDR_UPDATE_GOLDEN=1; otherwise you \
         introduced a behavior regression — fix it, do NOT edit the fixture."
    );
}

fn compile_web_app_stack(provider: &str) -> String {
    let root = workspace_root();
    compile(
        root.join("examples/web-app-stack.gtpl"),
        vec![
            root.join("modules/network"),
            root.join("modules/relational_db"),
            root.join("modules/object_storage"),
            root.join("modules/load_balancer"),
        ],
        vec![root.join(format!("examples/{provider}.yaml"))],
    )
}

fn compile_module(module: &str, provider: &str) -> String {
    let root = workspace_root();
    let mod_dir = root.join("modules").join(module);
    compile(
        mod_dir.join("test_compile.gtpl"),
        vec![mod_dir.clone()],
        vec![mod_dir.join(format!("test_{provider}.yaml"))],
    )
}

// ── web-app-stack, per provider ────────────────────────────────────────────

#[test]
fn golden_web_app_stack_aws() {
    assert_golden("web-app-stack.aws.txt", &compile_web_app_stack("aws"));
}

#[test]
fn golden_web_app_stack_azure() {
    assert_golden("web-app-stack.azure.txt", &compile_web_app_stack("azure"));
}

#[test]
fn golden_web_app_stack_gcp() {
    assert_golden("web-app-stack.gcp.txt", &compile_web_app_stack("gcp"));
}

// ── each module, per provider ──────────────────────────────────────────────
//
// One test iterating every (module, provider) pair. A single #[test] keeps the
// count stable and still fails loudly (with the offending fixture name) on the
// first mismatch.

#[test]
fn golden_modules_all_providers() {
    for module in MODULES {
        for provider in PROVIDERS {
            let fixture = format!("{module}.{provider}.txt");
            assert_golden(&fixture, &compile_module(module, provider));
        }
    }
}
