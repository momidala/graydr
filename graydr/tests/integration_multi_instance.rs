//! Two-instance guard: every reference module must survive being used TWICE in
//! one template, on every provider.
//!
//! This is the gate for the defect class the single-instance fixtures could not
//! see. Each module's arms used to hardcode the identifier of the object they
//! emit (CloudFormation logical ID `NetworkVpc`, Bicep symbolic name `vnet`,
//! Terraform label `lb`), so a second instance emitted the SAME identifier. In
//! CloudFormation that is a duplicate YAML key, and a parser keeps only the
//! last — a two-instance compile of the ten reference modules emitted 28
//! resources of which 14 survived a parse, at exit 0.
//!
//! Every fixture in `integration_golden.rs` instantiates each module exactly
//! once, so none of them could catch it. The gap was gate COVERAGE, not gate
//! strength.
//!
//! Two independent assertions per module+provider:
//!   1. The compile SUCCEEDS — the compiler's own emitted-identifier check
//!      passes, meaning the arms label their objects per instance.
//!   2. The emitted CloudFormation is parsed by serde_yaml_ng and the surviving
//!      `Resources` keys are counted. This deliberately does NOT reuse the
//!      compiler's own line-based extractor: a duplicate key is resolved by the
//!      PARSER (last one wins), so only a real parse can show whether anything
//!      was lost, and a copy of the production scan would share its blind spots
//!      rather than check them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::CompileHooks;

/// Every module that ships a `test_compile_twice.gtpl`.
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
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("could not find workspace root")
        .to_path_buf()
}

fn compile_twice(module: &str, provider: &str) -> Result<String, String> {
    let root = workspace_root();
    let mod_dir = root.join("modules").join(module);
    let dir = tempfile::tempdir().expect("create temp dir");
    let output_path = dir.path().join("out.txt");

    let args = CompileArgs {
        template: mod_dir.join("test_compile_twice.gtpl"),
        include_path: vec![mod_dir.clone()],
        properties: vec![mod_dir.join(format!("test_{provider}.yaml"))],
        defines: vec![],
        output: Some(output_path.clone()),
    };

    let hooks = CompileHooks::default_ce();
    run_compile(args, &hooks).map_err(|e| format!("{e:#}"))?;
    Ok(std::fs::read_to_string(&output_path).expect("read compiled output"))
}

/// Parse `output` as YAML and return the `Resources` keys that SURVIVE.
///
/// CloudFormation short-form tags (`!Ref`, `!GetAtt`, `!Select`, …) are not
/// valid plain YAML, so they are neutralized to plain strings before parsing.
/// This keeps the mapping structure — which is all this check needs — without
/// teaching the test every tag AWS defines.
fn parsed_resource_keys(output: &str) -> Vec<String> {
    static TAG: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tag = TAG.get_or_init(|| regex::Regex::new(r"!([A-Za-z:]+)").unwrap());
    let neutralized = tag.replace_all(output, "TAG_$1");

    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&neutralized)
        .unwrap_or_else(|e| panic!("emitted output is not parseable YAML: {e}\n{output}"));
    let Some(resources) = doc.get("Resources").and_then(|r| r.as_mapping()) else {
        return Vec::new();
    };
    resources
        .keys()
        .filter_map(|k| k.as_str().map(str::to_string))
        .collect()
}

/// Compile a module's SINGLE-instance harness, for comparison.
fn compile_once(module: &str, provider: &str) -> Result<String, String> {
    let root = workspace_root();
    let mod_dir = root.join("modules").join(module);
    let dir = tempfile::tempdir().expect("create temp dir");
    let output_path = dir.path().join("out.txt");

    let args = CompileArgs {
        template: mod_dir.join("test_compile.gtpl"),
        include_path: vec![mod_dir.clone()],
        properties: vec![mod_dir.join(format!("test_{provider}.yaml"))],
        defines: vec![],
        output: Some(output_path.clone()),
    };
    run_compile(args, &CompileHooks::default_ce()).map_err(|e| format!("{e:#}"))?;
    Ok(std::fs::read_to_string(&output_path).expect("read compiled output"))
}

#[test]
fn every_module_compiles_twice_on_every_provider() {
    let mut failures: Vec<String> = Vec::new();

    for module in MODULES {
        for provider in PROVIDERS {
            if let Err(e) = compile_twice(module, provider) {
                failures.push(format!("{module}/{provider}: {e}"));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "modules that cannot be instantiated twice ({} of {}):\n  {}",
        failures.len(),
        MODULES.len() * PROVIDERS.len(),
        failures.join("\n  ")
    );
}

/// The compiler's own duplicate check could in principle miss an identifier
/// form it does not recognize, so confirm independently that the emitted
/// CloudFormation loses nothing when a YAML parser resolves it.
#[test]
fn aws_two_instance_output_loses_no_logical_ids() {
    for module in MODULES {
        let output = match compile_twice(module, "aws") {
            Ok(o) => o,
            // Covered by the test above; do not double-report.
            Err(_) => continue,
        };

        let survived = parsed_resource_keys(&output);
        let unique: HashSet<&String> = survived.iter().collect();

        // The invariant, stated only in terms of what a YAML parser sees: two
        // instances of a module must yield exactly twice the resources of one.
        // Anything less means duplicate keys collapsed. This needs no knowledge
        // of the emitted text's shape, so it cannot inherit a blind spot from
        // the compiler's own extractor.
        let single = parsed_resource_keys(
            &compile_once(module, "aws").expect("single-instance compile must succeed"),
        );
        assert_eq!(
            survived.len(),
            single.len() * 2,
            "module '{module}': one instance yields {} resources, so two must yield {}, \
             but only {} survived a real YAML parse — duplicate logical IDs collapsed.\n\
             survived: {survived:?}",
            single.len(),
            single.len() * 2,
            survived.len()
        );
        assert_eq!(
            survived.len(),
            unique.len(),
            "module '{module}' has duplicate surviving keys: {survived:?}"
        );
        assert!(
            survived.len() >= 2,
            "module '{module}' kept only {} resource(s) across two instances — \
             expected at least one per instance.\nsurvived: {survived:?}",
            survived.len()
        );
    }
}

/// The two instances must be genuinely distinct, not merely uniquely named:
/// each instance's identifiers should carry its own resource name.
#[test]
fn two_instances_are_attributable_to_their_resource_names() {
    for module in MODULES {
        let Ok(output) = compile_twice(module, "aws") else {
            continue;
        };
        let ids = parsed_resource_keys(&output);
        if ids.is_empty() {
            continue;
        }

        // `${resource_id}` CamelCases the resource name, so `first_db` becomes
        // `FirstDb`. Every emitted ID should begin with one instance's form.
        let has_first = ids.iter().any(|id| id.starts_with("First"));
        let has_second = ids.iter().any(|id| id.starts_with("Second"));
        assert!(
            has_first && has_second,
            "module '{module}' logical IDs do not carry both instance names — \
             identifiers may still be hardcoded.\nemitted: {ids:?}"
        );
    }
}
