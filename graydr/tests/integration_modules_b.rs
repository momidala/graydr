//! Cross-cloud validity gate for the reference modules owned by this worktree:
//! `queue`, `secret_manager`, `container_registry`.
//!
//! For each module × provider (aws / azure / gcp) this gate exercises two things:
//!
//!   1. STANDALONE — compile the module's own `test_compile.gtpl` harness through
//!      the real `run_compile` pipeline and assert the emitted IaC is well formed
//!      (succeeds, non-empty, every `$var` substituted, no stray graydr `${x.y}`
//!      references, provider-correct comment syntax, no malformed value fragments).
//!
//!   2. WIRING / output-mapping — parse the module and, for every provider arm that
//!      declares an `outputs {}` mapping, resolve the mapping through the real
//!      `resolve_output_mapping` function (the code path a consumer would use) and
//!      assert the resulting value is a clean, single, valid reference to a resource
//!      label that is ACTUALLY emitted by that provider's standalone code — no
//!      embedded quotes, no decorative whitespace, no dangling / hardcoded label,
//!      no unresolved bare `$identifier`.
//!
//! NOTE on the "wiring" strategy: cross-resource output wiring is not integrated
//! into `run_compile` (see report — `resolve_output_mapping` is never called by the
//! compile pipeline and `${producer.output}` references pass through literally).
//! We therefore verify the output-mapping contract at the library level via the
//! real resolver function plus the real emitted labels, which is exactly the unit
//! a wiring implementation consumes. This still fully exercises the re-serialization
//! defect (quoted `${...}` output values were stored as ` "${...}"` with embedded
//! quotes) and its `$$`-escaped fix.

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::{CompileHooks, FilesystemModuleResolver, NoOpPostCompileHook};
use graydr::parser::module::parse_module_file;
use graydr::resolver::dispatch::resolve_output_mapping;
use std::collections::HashSet;
use std::path::PathBuf;

const MODULES: &[&str] = &["queue", "secret_manager", "container_registry"];
const PROVIDERS: &[&str] = &["aws", "azure", "gcp"];

fn modules_dir() -> PathBuf {
    // CARGO_MANIFEST_DIR = <repo>/graydr ; modules live at <repo>/modules
    PathBuf::from(format!("{}/../modules", env!("CARGO_MANIFEST_DIR")))
}

fn module_gmod(module: &str) -> PathBuf {
    modules_dir().join(module).join(format!("{module}.gmod"))
}

/// The resource name a module's standalone `test_compile.gtpl` declares.
///
/// Read from the template rather than hardcoded, so this cannot drift from the
/// harness the emitted labels are compared against.
fn standalone_resource_name(module: &str) -> String {
    let path = modules_dir().join(module).join("test_compile.gtpl");
    let src = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    for line in src.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("resource \"") {
            if let Some(end) = rest.find('"') {
                return rest[..end].to_string();
            }
        }
    }
    panic!("no `resource \"...\"` declaration in {}", path.display());
}

/// Compile a module's standalone `test_compile.gtpl` harness for `provider`.
/// Returns the full compiled output (governance header included).
fn compile_standalone(module: &str, provider: &str) -> String {
    let mdir = modules_dir().join(module);
    // Unique per-invocation output path. A previously-shared fixed path
    // (graydr_gate_{module}_{provider}.out) raced when the two gate tests ran on
    // parallel threads — one test's read could observe another's half-written
    // (or truncated) file, yielding an empty emitted-labels set. A per-call
    // tempdir removes the race without changing what is asserted.
    let dir = tempfile::tempdir().expect("create temp dir");
    let out_path = dir
        .path()
        .join(format!("graydr_gate_{module}_{provider}.out"));

    let args = CompileArgs {
        template: mdir.join("test_compile.gtpl"),
        include_path: vec![mdir.clone()],
        properties: vec![mdir.join(format!("test_{provider}.yaml"))],
        defines: vec![],
        output: Some(out_path.clone()),
    };
    let hooks = CompileHooks {
        module_resolver: Box::new(FilesystemModuleResolver),
        registry_backend: None,
        post_compile: Box::new(NoOpPostCompileHook),
    };

    run_compile(args, &hooks)
        .unwrap_or_else(|e| panic!("STANDALONE compile failed for {module}/{provider}: {e:?}"));
    std::fs::read_to_string(&out_path)
        .unwrap_or_else(|e| panic!("could not read compiled output for {module}/{provider}: {e:?}"))
}

/// Strip the leading `#`-prefixed governance metadata header block that the
/// compiler prepends to EVERY provider's output. Returns the remaining body.
///
/// (The `#` header on Bicep/azure output is a compiler-level concern, tracked in
/// the report; it is not part of the module content this gate governs.)
fn strip_governance_header(output: &str) -> String {
    let mut lines = output.lines().peekable();
    // Consume the contiguous leading block of `#`-comment lines (the header).
    while let Some(line) = lines.peek() {
        if line.trim_start().starts_with('#') {
            lines.next();
        } else {
            break;
        }
    }
    lines.collect::<Vec<_>>().join("\n")
}

/// Collect the resource labels a provider's code actually emits.
fn emitted_labels(provider: &str, body: &str) -> HashSet<String> {
    let mut labels = HashSet::new();
    match provider {
        // Terraform/HCL: `resource "TYPE" "LABEL" {`
        "gcp" => {
            for line in body.lines() {
                let t = line.trim_start();
                if let Some(rest) = t.strip_prefix("resource ") {
                    // rest = "\"type\" \"label\" {"
                    let quoted: Vec<&str> = rest.split('"').collect();
                    // quoted = ["", type, " ", label, " {"]
                    if quoted.len() >= 4 {
                        labels.insert(quoted[3].to_string());
                    }
                }
            }
        }
        // Bicep: `resource SYMBOL 'TYPE@ver' = {`
        "azure" => {
            for line in body.lines() {
                let t = line.trim_start();
                if let Some(rest) = t.strip_prefix("resource ") {
                    if let Some(sym) = rest.split_whitespace().next() {
                        labels.insert(sym.to_string());
                    }
                }
            }
        }
        // CloudFormation YAML: logical IDs are the keys directly under `Resources:`
        // (indented exactly two spaces, ending with `:`).
        "aws" => {
            for line in body.lines() {
                if let Some(rest) = line.strip_prefix("  ") {
                    if !rest.starts_with(' ') && rest.ends_with(':') && rest.trim() != "" {
                        labels.insert(rest.trim_end_matches(':').to_string());
                    }
                }
            }
        }
        _ => unreachable!(),
    }
    labels
}

/// Extract the resource-label reference target(s) from an output-mapping value,
/// per provider. Returns the labels the value claims to reference.
fn referenced_labels(provider: &str, value: &str) -> Vec<String> {
    let mut out = Vec::new();
    match provider {
        // gcp: one or more `${TYPE.LABEL.attr...}` interpolations.
        "gcp" => {
            let bytes = value.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    if let Some(end) = value[i..].find('}') {
                        let inner = &value[i + 2..i + end];
                        let parts: Vec<&str> = inner.split('.').collect();
                        if parts.len() >= 2 {
                            out.push(parts[1].to_string());
                        }
                        i += end + 1;
                        continue;
                    }
                }
                i += 1;
            }
        }
        // aws: `!Ref LOGICALID` or `!GetAtt LOGICALID.attr`
        "aws" => {
            let v = value
                .trim()
                .trim_start_matches("!Ref")
                .trim_start_matches("!GetAtt")
                .trim();
            if let Some(tok) = v.split(['.', ' ']).next() {
                if !tok.is_empty() {
                    out.push(tok.to_string());
                }
            }
        }
        // azure: an interpolation-wrapped Bicep expression `${symbol.attr.path}`
        // (nested-resource access uses `::`, e.g. `${vnet::subnet.id}`).
        // Expression outputs are exported `${...}`-wrapped so a consumer's
        // quoted `'$output'` embedding yields a live Bicep string interpolation
        // instead of a string literal.
        "azure" => {
            let trimmed = value.trim();
            let inner = trimmed
                .strip_prefix("${")
                .and_then(|v| v.strip_suffix('}'))
                .unwrap_or(trimmed);
            if let Some(tok) = inner.split(['.', ':']).next() {
                if !tok.is_empty() {
                    out.push(tok.to_string());
                }
            }
        }
        _ => unreachable!(),
    }
    out
}

// ───────────────────────── STANDALONE VALIDITY ─────────────────────────────

#[test]
fn standalone_output_is_valid_for_every_module_and_provider() {
    for &module in MODULES {
        for &provider in PROVIDERS {
            let full = compile_standalone(module, provider);
            let body = strip_governance_header(&full);
            let ctx = format!("{module}/{provider}");

            assert!(!body.trim().is_empty(), "[{ctx}] compiled body is empty",);

            // Every module input `$var` must be substituted into the emitted
            // IaC. Legitimate `$` may appear only as an IaC-native `${...}`
            // interpolation (Terraform values and, since template-outputs
            // emission, Bicep `output x string = '${...}'` statements) — a
            // bare `$identifier` is an unsubstituted input.
            {
                let b = body.as_bytes();
                for i in 0..b.len() {
                    if b[i] == b'$' {
                        assert!(
                            i + 1 < b.len() && b[i + 1] == b'{',
                            "[{ctx}] compiled body contains a bare '$' (unresolved input) at byte {i}:\n{body}",
                        );
                    }
                }
            }
            // No unresolved graydr cross-resource ref may survive either — the
            // standalone harness instance is named `main_<module>`.
            assert!(
                !body.contains(&format!("${{main_{module}.")),
                "[{ctx}] compiled body leaked an unresolved graydr ref:\n{body}",
            );

            // Malformed value fragments produced by the re-serialization defect.
            for bad in ["\" \"${", "}\"\"", "\"\"${", "= \" \""] {
                assert!(
                    !body.contains(bad),
                    "[{ctx}] compiled body contains malformed fragment {bad:?}:\n{body}",
                );
            }

            // Azure output is Bicep: line comments must be `//`, never `#`.
            // (The governance header is stripped above; it is a compiler concern.)
            if provider == "azure" {
                for (n, line) in body.lines().enumerate() {
                    assert!(
                        !line.trim_start().starts_with('#'),
                        "[{ctx}] azure/Bicep body has a '#' comment (must be '//') on line {}: {line:?}",
                        n + 1,
                    );
                }
            }
        }
    }
}

// ───────────────────── WIRING / OUTPUT-MAPPING VALIDITY ─────────────────────

#[test]
fn output_mappings_wire_to_real_emitted_labels() {
    for &module in MODULES {
        let src = std::fs::read_to_string(module_gmod(module)).unwrap();
        let def = parse_module_file(&src, &format!("{module}.gmod")).unwrap();

        // Does this module declare any interface outputs? (All three do.)
        let declares_outputs = !def.interface.value.outputs.is_empty();
        assert!(
            declares_outputs,
            "[{module}] expected interface outputs to drive the wiring test",
        );

        // Pre-compute emitted labels per provider from the standalone compile.
        let mut labels_by_provider = std::collections::HashMap::new();
        for &provider in PROVIDERS {
            let full = compile_standalone(module, provider);
            let body = strip_governance_header(&full);
            labels_by_provider.insert(provider, emitted_labels(provider, &body));
        }

        for case in &def.generate.value.cases {
            for arm in &case.value.arms {
                // The arm key is the provider (single-variable `case "provider"`).
                let provider = arm.value.keys[0].value.as_str();
                if !PROVIDERS.contains(&provider) {
                    continue;
                }
                let emitted = &labels_by_provider[provider];

                for om_sw in &arm.value.outputs {
                    let om = &om_sw.value;
                    // Resolve exactly as a consumer would, using the SAME
                    // instance name the standalone compile used. The emitted
                    // labels being compared against were rendered under that
                    // name, and identifiers now carry it (`${resource_id}`), so
                    // resolving the mapping under a different name would compare
                    // one instance's outputs against another's resources.
                    let value = resolve_output_mapping(om, &standalone_resource_name(module));
                    let ctx = format!("{module}/{provider}::{}", om.name.value);

                    assert!(
                        !value.trim().is_empty(),
                        "[{ctx}] output-mapping value is empty",
                    );
                    // The re-serialization defect embeds literal quotes / leading space.
                    assert!(
                        !value.contains('"'),
                        "[{ctx}] output value has embedded quotes (re-serialization defect): {value:?}",
                    );
                    assert_eq!(
                        value,
                        value.trim(),
                        "[{ctx}] output value has decorative surrounding whitespace: {value:?}",
                    );
                    for bad in ["\" \"${", "}\"\"", "\"\"${", "= \"\""] {
                        assert!(
                            !value.contains(bad),
                            "[{ctx}] output value has malformed fragment {bad:?}: {value:?}",
                        );
                    }

                    // For gcp every `$` must open a `${...}` interpolation — no bare
                    // `$identifier` (e.g. the old `$region-docker.pkg.dev/$name`).
                    if provider == "gcp" {
                        let b = value.as_bytes();
                        for i in 0..b.len() {
                            if b[i] == b'$' {
                                assert!(
                                    i + 1 < b.len() && b[i + 1] == b'{',
                                    "[{ctx}] gcp output value has a bare '$' (unresolved input): {value:?}",
                                );
                            }
                        }
                    }

                    // Every referenced label must be a resource this provider emits.
                    let refs = referenced_labels(provider, &value);
                    assert!(
                        !refs.is_empty(),
                        "[{ctx}] could not extract any resource reference from value: {value:?}",
                    );
                    for r in &refs {
                        assert!(
                            emitted.contains(r),
                            "[{ctx}] output references label {r:?} which is not emitted \
                             (dangling/hardcoded). emitted={emitted:?} value={value:?}",
                        );
                    }
                }
            }
        }
    }
}
