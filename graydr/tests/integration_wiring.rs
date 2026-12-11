//! End-to-end tests that drive the REAL compile pipeline (`run_compile`) rather
//! than hand-building the intermediate state the compiler is responsible for
//! producing.
//!
//! These tests exercise the actual entry point `graydr compile` uses. In
//! particular, `test_cross_resource_output_wiring_end_to_end` is impossible to
//! pass unless `run_compile` genuinely performs cross-resource output wiring —
//! it never injects a resolved output value into a context by hand.

use std::collections::HashMap;
use std::path::PathBuf;

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::{CompileHooks, ModuleResolveError, ModuleResolver, NoOpPostCompileHook};

/// A `ModuleResolver` backed by an in-memory `module_name -> .gmod source` map.
/// Lets a test supply several distinct modules inline without touching the
/// filesystem fixtures directory.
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

/// Write `template_source` to a uniquely-named temp file and run the real
/// compile pipeline against it, capturing the emitted IaC as a String.
///
/// `modules` maps module name -> `.gmod` source. `defines` are `-D key=value`
/// flags. Returns `Ok(output_string)` on success, or the compile error.
fn compile_inline(
    template_source: &str,
    modules: &[(&str, &str)],
    defines: &[&str],
) -> anyhow::Result<String> {
    let dir = tempfile::tempdir().expect("create temp dir");
    let template_path = dir.path().join("template.gtpl");
    std::fs::write(&template_path, template_source).expect("write template");
    let output_path = dir.path().join("out.tf");

    let module_map: HashMap<String, String> = modules
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    let hooks = CompileHooks {
        module_resolver: Box::new(MapModuleResolver(module_map)),
        registry_backend: None,
        post_compile: Box::new(NoOpPostCompileHook),
    };

    let args = CompileArgs {
        template: template_path,
        include_path: vec![],
        properties: vec![],
        defines: defines.iter().map(|s| s.to_string()).collect(),
        output: Some(output_path.clone()),
    };

    run_compile(args, &hooks)?;
    Ok(std::fs::read_to_string(&output_path).expect("read compiled output"))
}

// ───────────────────────────────────────────────────────────────────────────
// GAP 5: genuine end-to-end cross-resource output wiring
// ───────────────────────────────────────────────────────────────────────────

/// Resource B consumes resource A's output via `${a.vpc_id}`. The emitted IaC
/// must contain the TRANSLATED provider address (`aws_vpc.a.id`) and must NOT
/// contain the raw graydr reference `${a.vpc_id}`.
///
/// This test never hand-injects the resolved output into any context — it drives
/// `run_compile` on an inline fixture. If the wiring logic (Step 9.5 / 9.6 in
/// `run_compile`) were removed, `$subnet_ref` would render as the literal
/// `${a.vpc_id}` and this test would fail on both assertions.
#[test]
fn test_cross_resource_output_wiring_end_to_end() {
    // Producer module: emits an aws_vpc and exposes vpc_id = aws_vpc.<instance>.id
    let net = r#"
module "net" {
  metadata {
    description = "network"
    version     = "0.1.0"
  }
  interface {
    inputs {}
    outputs {
      vpc_id = {}
    }
  }
  validation {}
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          resource "aws_vpc" "a" {
            cidr_block = "10.0.0.0/16"
          }
        EOT
        outputs {
          vpc_id = "aws_vpc.${resource_name}.id"
        }
      }
    }
  }
}
"#;

    // Consumer module: wires subnet_ref into an aws_db_instance via a $var.
    let db = r#"
module "db" {
  metadata {
    description = "database"
    version     = "0.1.0"
  }
  interface {
    inputs {
      subnet_ref = {
        required  = true
        sensitive = false
      }
    }
    outputs {}
  }
  validation {}
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          resource "aws_db_instance" "b" {
            vpc_ref = "$subnet_ref"
          }
        EOT
      }
    }
  }
}
"#;

    let template = r#"
template "wiring" {
  metadata {
    description = "cross-resource wiring"
    version     = "0.1.0"
  }
  parameters {}
  resource "a" {
    module = "net"
    inputs {}
  }
  resource "b" {
    module = "db"
    inputs {
      subnet_ref = "${a.vpc_id}"
    }
  }
  outputs {}
}
"#;

    let output = compile_inline(
        template,
        &[("net", net), ("db", db)],
        &["provider=aws", "region=us-east-1"],
    )
    .expect("compile should succeed");

    assert!(
        output.contains("aws_vpc.a.id"),
        "emitted IaC must contain the TRANSLATED provider address 'aws_vpc.a.id' \
         — proving run_compile performed cross-resource output wiring. Got:\n{output}"
    );
    assert!(
        !output.contains("${a.vpc_id}"),
        "raw graydr reference '${{a.vpc_id}}' must be absent from emitted IaC \
         (it must have been translated). Got:\n{output}"
    );
}

// ───────────────────────────────────────────────────────────────────────────
// GAP 2: a module with two case blocks must contribute BOTH blocks' code
// ───────────────────────────────────────────────────────────────────────────

/// A module declaring two separate `case` blocks (`case "provider"` and
/// `case "size"`) must emit the selected arm code from BOTH blocks, not just the
/// last one. Under the pre-fix behaviour the arm_map entry was overwritten per
/// case block, so only the SIZE block survived.
#[test]
fn test_multiple_case_blocks_all_contribute() {
    let svc = r#"
module "svc" {
  metadata {
    description = "service"
    version     = "0.1.0"
  }
  interface {
    inputs {}
    outputs {}
  }
  validation {}
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          resource "aws_network" "net" {
            tag = "PROVIDER_ARM_AWS"
          }
        EOT
      }
    }
    case "size" {
      small {
        code = <<-EOT
          resource "aws_scaling" "sc" {
            tag = "SIZE_ARM_SMALL"
          }
        EOT
      }
    }
  }
}
"#;

    let template = r#"
template "multi-case" {
  metadata {
    description = "two case blocks"
    version     = "0.1.0"
  }
  parameters {}
  resource "svc1" {
    module = "svc"
    inputs {}
  }
  outputs {}
}
"#;

    let output = compile_inline(
        template,
        &[("svc", svc)],
        &["provider=aws", "region=us-east-1", "size=small"],
    )
    .expect("compile should succeed");

    assert!(
        output.contains("PROVIDER_ARM_AWS"),
        "the `case \"provider\"` block's selected arm must appear in the output. Got:\n{output}"
    );
    assert!(
        output.contains("SIZE_ARM_SMALL"),
        "the `case \"size\"` block's selected arm must ALSO appear in the output \
         (both case blocks contribute, not just the last). Got:\n{output}"
    );
}

// ───────────────────────────────────────────────────────────────────────────
// GAP 3: same bare input name, different value per resource — RESOURCE-SCOPED
// ───────────────────────────────────────────────────────────────────────────

/// Two resources binding the SAME bare input name to DIFFERENT values must BOTH
/// render their own value. Rendering is resource-scoped: each resource resolves
/// `$flavor` against its OWN binding, so `r1` emits "vanilla" and `r2` emits
/// "chocolate".
///
/// NOTE: this replaces two former tests (`test_conflicting_bare_binding_is_error`
/// and `..._deterministic_across_runs`) that asserted this case was a HARD ERROR.
/// That hard error existed only because the old compiler flattened all bindings
/// into a single GLOBAL bare-name alias that could hold one value — the very
/// defect behind the per-resource `name` corruption. With resource-scoped
/// rendering the case is legal, so those tests encoded the buggy model and are
/// removed.
#[test]
fn test_same_bare_binding_different_values_renders_per_resource() {
    let m = r#"
module "m" {
  metadata {
    description = "flavored"
    version     = "0.1.0"
  }
  interface {
    inputs {
      flavor = {
        required  = true
        sensitive = false
      }
    }
    outputs {}
  }
  validation {}
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          resource "aws_thing" "${resource_name}" {
            flavor = "$flavor"
          }
        EOT
      }
    }
  }
}
"#;

    let template = r#"
template "scoped" {
  metadata {
    description = "per-resource bare bindings"
    version     = "0.1.0"
  }
  parameters {}
  resource "r1" {
    module = "m"
    inputs {
      flavor = "vanilla"
    }
  }
  resource "r2" {
    module = "m"
    inputs {
      flavor = "chocolate"
    }
  }
  outputs {}
}
"#;

    let output = compile_inline(
        template,
        &[("m", m)],
        &["provider=aws", "region=us-east-1"],
    )
    .expect("two resources binding the same input to different values is legal under resource-scoped rendering");

    assert!(
        output.contains("flavor = \"vanilla\""),
        "r1 must render its OWN flavor 'vanilla'. Got:\n{output}"
    );
    assert!(
        output.contains("flavor = \"chocolate\""),
        "r2 must render its OWN flavor 'chocolate' (not a global first-wins alias). Got:\n{output}"
    );
}
