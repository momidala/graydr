//! Product-level gate for reference modules `cache`, `dns`, `kubernetes`
//! (owned by this workstream) plus a standalone regression check of the four
//! already-fixed example modules (`network`, `relational_db`, `object_storage`,
//! `load_balancer`).
//!
//! Two properties are enforced, per module, per provider (aws / azure / gcp):
//!
//! 1. STANDALONE — compiling the module's own `test_compile.gtpl` harness with
//!    its `test_<provider>.yaml` (via the REAL `run_compile` + default-CE
//!    filesystem resolver) must succeed and produce output that is valid for the
//!    target IaC language: non-empty, no unresolved graydr cross-resource refs
//!    (`${main_x.y}`), no leftover bare `$identifier` substitution placeholders,
//!    valid comment syntax (Bicep/azure has NO `#` comment lines), and no
//!    malformed emitted values (`" "${`, `}""`, `""${`, `= " "`, `= ""`).
//!
//! 2. WIRING (cache / dns / kubernetes — the modules changed here) — when a
//!    consumer resource binds each producer output into a passthrough input, the
//!    emitted gcp (Terraform) value for every *address-reference* output must be
//!    a SINGLE clean provider-native interpolation `"${type.label.attr}"` whose
//!    `type."label"` matches an ACTUALLY-EMITTED resource block — never a
//!    double-quote-wrapped, decor-prefixed, or dangling-hardcoded-label value.
//!    aws / azure wired values must merely be non-empty and unwrapped.
//!
//! The gcp output-mapping defect this gate pins down: an output written as a
//! live HCL interpolation (`endpoint = "${google_redis_instance.cache.host}"`)
//! is re-serialized by the parser WITH surrounding quotes + leading decor, so a
//! consumer that wraps it again gets `wired = " "${google_redis_instance.cache.host}""`
//! — and the hardcoded label (`cache`) dangles because the emitted resource is
//! labelled with the instance name. The fix writes the value as an ESCAPED
//! LITERAL using `$$` with the `${resource_name}` token.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::{CompileHooks, ModuleResolveError, ModuleResolver, NoOpPostCompileHook};

/// (module directory name, resource instance name used in its test harness).
const ALL_MODULES: &[(&str, &str)] = &[
    // Owned by this workstream.
    ("cache", "main_cache"),
    ("dns", "main_dns"),
    ("kubernetes", "main_cluster"),
    // Already-fixed example modules — standalone regression check.
    ("network", "main_network"),
    ("relational_db", "main_db"),
    ("object_storage", "main_storage"),
    ("load_balancer", "main_lb"),
];

fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is graydr/graydr; workspace root (repo root, holding
    // modules/) is one level up.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("could not find workspace root")
        .to_path_buf()
}

// ───────────────────────────────────────────────────────────────────────────
// STANDALONE
// ───────────────────────────────────────────────────────────────────────────

/// Compile `modules/<module>/test_compile.gtpl` for `provider` via the REAL
/// filesystem resolver, exactly as `graydr compile` would.
fn compile_standalone(module: &str, provider: &str) -> String {
    let root = workspace_root();
    let module_dir = root.join("modules").join(module);
    let template = module_dir.join("test_compile.gtpl");
    let properties = module_dir.join(format!("test_{provider}.yaml"));

    let dir = tempfile::tempdir().expect("create temp dir");
    let output_path = dir.path().join(format!("out-{module}-{provider}.txt"));

    let args = CompileArgs {
        template,
        include_path: vec![module_dir],
        properties: vec![properties],
        defines: vec![],
        output: Some(output_path.clone()),
    };
    let hooks = CompileHooks::default_ce();

    run_compile(args, &hooks).unwrap_or_else(|e| {
        panic!("standalone compile failed for module '{module}' provider '{provider}': {e:#}")
    });
    std::fs::read_to_string(&output_path).expect("read compiled output")
}

/// Minimal manual scan for `$identifier` NOT immediately followed by `{`
/// (i.e. not the start of a `${...}` interpolation) — a module input
/// placeholder that never got substituted by `render_raw_code`.
fn find_bare_dollar(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if let Some(c) = bytes.get(i + 1).copied() {
                if c != b'{' && (c.is_ascii_alphabetic() || c == b'_') {
                    let start = i;
                    let mut j = i + 1;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    return Some(s[start..j].to_string());
                }
            }
        }
        i += 1;
    }
    None
}

const MALFORMED_WRAPPERS: &[&str] = &["\" \"${", "}\"\"", "\"\"${", "= \" \""];

fn assert_no_malformed_wrappers(ctx: &str, output: &str) {
    for pat in MALFORMED_WRAPPERS {
        assert!(
            !output.contains(pat),
            "{ctx}: found malformed value wrapper {pat:?} (double-quoted / \
             space-wrapped interpolation) in output:\n{output}"
        );
    }
}

fn run_standalone_gate(module: &str, instance_name: &str, provider: &str) {
    let output = compile_standalone(module, provider);

    assert!(
        !output.trim().is_empty(),
        "[{module}/{provider}] standalone output is empty"
    );

    // No unresolved graydr cross-resource ref for this module's instance name.
    let leaked = format!("${{{instance_name}.");
    assert!(
        !output.contains(&leaked),
        "[{module}/{provider}] leaked unresolved graydr ref {leaked:?} in output:\n{output}"
    );

    // No leftover bare `$identifier` placeholder.
    if let Some(tok) = find_bare_dollar(&output) {
        panic!(
            "[{module}/{provider}] leftover bare $identifier '{tok}' (unsubstituted \
             module input) in output:\n{output}"
        );
    }

    // Bicep (azure): no line whose first non-space chars are `#`.
    if provider == "azure" {
        for (idx, line) in output.lines().enumerate() {
            assert!(
                !line.trim_start().starts_with('#'),
                "[{module}/{provider}] line {} uses '#' comment syntax, invalid in \
                 Bicep (must be '//'): {:?}\nfull output:\n{output}",
                idx + 1,
                line
            );
        }
    }

    // No empty-string assignment to a bound input (`key = ""`).
    for (idx, line) in output.lines().enumerate() {
        assert!(
            !line.trim().ends_with("= \"\""),
            "[{module}/{provider}] line {} assigns an empty string to a bound input:\n{:?}\nfull output:\n{output}",
            idx + 1,
            line
        );
    }

    assert_no_malformed_wrappers(&format!("[{module}/{provider}]"), &output);
}

#[test]
fn test_standalone_all_modules_aws() {
    for (m, inst) in ALL_MODULES {
        run_standalone_gate(m, inst, "aws");
    }
}

#[test]
fn test_standalone_all_modules_azure() {
    for (m, inst) in ALL_MODULES {
        run_standalone_gate(m, inst, "azure");
    }
}

#[test]
fn test_standalone_all_modules_gcp() {
    for (m, inst) in ALL_MODULES {
        run_standalone_gate(m, inst, "gcp");
    }
}

// ───────────────────────────────────────────────────────────────────────────
// WIRING (cache / dns / kubernetes)
// ───────────────────────────────────────────────────────────────────────────

/// A `ModuleResolver` backed by an in-memory `module_name -> .gmod source` map.
struct MapModuleResolver(HashMap<String, String>);

impl ModuleResolver for MapModuleResolver {
    fn resolve(
        &self,
        module_name: &str,
        _include_paths: &[PathBuf],
    ) -> Result<String, ModuleResolveError> {
        self.0
            .get(module_name)
            .cloned()
            .ok_or_else(|| ModuleResolveError::NotFound {
                module_name: module_name.to_string(),
            })
    }
}

/// A passthrough consumer module: binds one input `val` and emits it into a
/// `wired_val` field for every provider. Used to observe how a producer output
/// renders once it crosses a resource boundary.
const PASSTHROUGH: &str = r#"
module "passthrough" {
  metadata {
    description = "passthrough consumer for wiring assertions"
    version     = "0.1.0"
  }
  interface {
    inputs {
      val = { required = true, sensitive = false }
    }
    outputs {}
  }
  validation {}
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          resource "consumer" "${resource_name}" {
            wired_val = "$val"
          }
        EOT
      }
      azure {
        code = <<-EOT
          resource ${resource_name} 'x@1' = {
            wired_val: '$val'
          }
        EOT
      }
      gcp {
        code = <<-EOT
          resource "consumer" "${resource_name}" {
            wired_val = "$val"
          }
        EOT
      }
    }
  }
}
"#;

struct WiringCase {
    module: &'static str,
    instance: &'static str,
    /// Literal input bindings for the producer resource (all declared inputs).
    inputs: &'static [(&'static str, &'static str)],
    /// Producer outputs that are provider-native address references. Each is
    /// wired into its own passthrough consumer and asserted to be a clean,
    /// non-dangling interpolation on gcp.
    address_outputs: &'static [&'static str],
}

const WIRING_CASES: &[WiringCase] = &[
    WiringCase {
        module: "cache",
        instance: "main_cache",
        inputs: &[
            ("name", "web-cache"),
            ("region", "us-central1"),
            ("node_type", "cache.t3.micro"),
        ],
        address_outputs: &["endpoint"],
    },
    WiringCase {
        module: "dns",
        instance: "main_dns",
        // dns declares neither `region` nor `resource_group_name` (DNS zones
        // are global; Bicep resource groups are deployment-scoped) — the
        // resource's mandatory region resolves from the harness -D flag.
        inputs: &[("name", "example.com")],
        address_outputs: &["zone_id", "nameservers"],
    },
    WiringCase {
        module: "kubernetes",
        instance: "main_cluster",
        inputs: &[
            ("name", "web-k8s"),
            ("region", "us-central1"),
            ("vpc_id", "test-network"),
            ("subnet_ids", "test-subnet"),
            ("instance_class", "e2-medium"),
            // kubernetes genuinely uses resource_group_name (kubeconfig_command).
            ("resource_group_name", "rg"),
        ],
        address_outputs: &["cluster_endpoint"],
    },
];

fn read_module_source(module: &str) -> String {
    let path = workspace_root()
        .join("modules")
        .join(module)
        .join(format!("{module}.gmod"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read module source {}: {e}", path.display()))
}

/// Build the wiring template for `case`: the producer resource plus one
/// passthrough consumer per address output.
fn wiring_template(case: &WiringCase) -> String {
    let mut t = String::new();
    t.push_str("template \"wiring\" {\n");
    t.push_str("  metadata {\n    description = \"wiring gate\"\n    version = \"0.1.0\"\n  }\n");
    t.push_str("  parameters {}\n");
    t.push_str(&format!("  resource \"{}\" {{\n", case.instance));
    t.push_str(&format!("    module = \"{}\"\n", case.module));
    t.push_str("    inputs {\n");
    for (k, v) in case.inputs {
        t.push_str(&format!("      {k} = \"{v}\"\n"));
    }
    t.push_str("    }\n  }\n");
    for (i, out) in case.address_outputs.iter().enumerate() {
        t.push_str(&format!("  resource \"cons_{i}\" {{\n"));
        t.push_str("    module = \"passthrough\"\n");
        t.push_str("    inputs {\n");
        t.push_str(&format!("      val = \"${{{}.{out}}}\"\n", case.instance));
        t.push_str("    }\n  }\n");
    }
    t.push_str("  outputs {}\n}\n");
    t
}

fn compile_wiring(case: &WiringCase, provider: &str) -> String {
    let dir = tempfile::tempdir().expect("create temp dir");
    let template_path = dir.path().join("template.gtpl");
    std::fs::write(&template_path, wiring_template(case)).expect("write template");
    let output_path = dir.path().join("out.txt");

    let mut modules: HashMap<String, String> = HashMap::new();
    modules.insert("passthrough".to_string(), PASSTHROUGH.to_string());
    modules.insert(case.module.to_string(), read_module_source(case.module));

    let hooks = CompileHooks {
        module_resolver: Box::new(MapModuleResolver(modules)),
        registry_backend: None,
        post_compile: Box::new(NoOpPostCompileHook),
    };
    let args = CompileArgs {
        template: template_path,
        include_path: vec![],
        properties: vec![],
        defines: vec![
            format!("provider={provider}"),
            "region=us-central1".to_string(),
        ],
        output: Some(output_path.clone()),
    };

    run_compile(args, &hooks).unwrap_or_else(|e| {
        panic!(
            "wiring compile failed for module '{}' provider '{provider}': {e:#}",
            case.module
        )
    });
    std::fs::read_to_string(&output_path).expect("read compiled output")
}

/// Collect the quoted value of every emitted `wired_val` line (works for both
/// the Terraform/CFN `wired_val = "..."` and Bicep `wired_val: '...'` forms).
fn collect_wired_values(output: &str) -> Vec<String> {
    let mut vals = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("wired_val = \"") {
            if let Some(v) = rest.strip_suffix('"') {
                vals.push(v.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("wired_val: '") {
            if let Some(v) = rest.strip_suffix('\'') {
                vals.push(v.to_string());
            }
        }
    }
    vals
}

fn run_wiring_gate(case: &WiringCase, provider: &str) {
    let output = compile_wiring(case, provider);
    let ctx = format!("[{}/{provider} wiring]", case.module);

    // Malformed wrappers must never appear anywhere in the wired output.
    assert_no_malformed_wrappers(&ctx, &output);

    let values = collect_wired_values(&output);
    assert_eq!(
        values.len(),
        case.address_outputs.len(),
        "{ctx}: expected {} wired value(s), found {}: {values:?}\nfull output:\n{output}",
        case.address_outputs.len(),
        values.len()
    );

    // The producer instance's own emitted graydr ref must be gone.
    let leaked = format!("${{{}.", case.instance);
    assert!(
        !output.contains(&leaked),
        "{ctx}: unresolved graydr ref {leaked:?} survived wiring:\n{output}"
    );

    for value in &values {
        assert!(!value.trim().is_empty(), "{ctx}: wired value is empty");

        if provider == "gcp" {
            // gcp address outputs must be a SINGLE clean provider-native
            // interpolation "${type.label.attr}" whose type."label" matches an
            // actually-emitted resource block (no dangling hardcoded label).
            assert!(
                value.starts_with("${") && value.ends_with('}'),
                "{ctx}: gcp wired value {value:?} is not a single ${{...}} \
                 interpolation\nfull output:\n{output}"
            );
            assert_eq!(
                value.matches("${").count(),
                1,
                "{ctx}: gcp wired value {value:?} must contain exactly one \
                 interpolation\nfull output:\n{output}"
            );
            let inner = &value[2..value.len() - 1];
            let segs: Vec<&str> = inner.split('.').collect();
            assert!(
                segs.len() >= 3,
                "{ctx}: gcp wired value {value:?} must be type.label.attr\nfull output:\n{output}"
            );
            let (rtype, label) = (segs[0], segs[1]);
            let emitted = format!("{rtype}\" \"{label}\"");
            assert!(
                output.contains(&emitted),
                "{ctx}: gcp wired value {value:?} references resource label \
                 '{label}' but no emitted `resource \"{rtype}\" \"{label}\"` block \
                 exists (dangling / hardcoded label)\nfull output:\n{output}"
            );
        }
    }
}

#[test]
fn test_wiring_owned_modules_aws() {
    for case in WIRING_CASES {
        run_wiring_gate(case, "aws");
    }
}

#[test]
fn test_wiring_owned_modules_azure() {
    for case in WIRING_CASES {
        run_wiring_gate(case, "azure");
    }
}

#[test]
fn test_wiring_owned_modules_gcp() {
    for case in WIRING_CASES {
        run_wiring_gate(case, "gcp");
    }
}
