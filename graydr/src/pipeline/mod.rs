//! The compile pipeline: pure language semantics, extracted from the CLI adapter.
//!
//! This module owns everything the graydr compiler does AFTER the template and
//! its modules have been read from disk and parsed, and BEFORE the emitted IaC
//! is written back to disk:
//!
//!   * module-`default` collection (per resource) — [`scope`],
//!   * resource-scoped binding/context construction with precedence
//!     (`CLI > properties > template binding > module default`) — [`scope`],
//!   * case dispatch and multi-case composition (this module's orchestrator),
//!   * cross-resource output wiring (`resolve_output_mapping` + implicit edges) —
//!     [`wiring`],
//!   * dependency-graph construction, topological sort, and provider/region
//!     assembly — [`assembly`], and
//!   * the codegen invocation plus [`CompileSummary`] construction — [`summary`].
//!
//! It performs NO file I/O and does NOT resolve modules — the CLI adapter
//! (`crate::cli::compile`) handles reading files, resolving modules via hooks,
//! writing output, and error/exit presentation. The seam is [`compile`], driven
//! by prebuilt `module_map`/`resource_map` maps plus a [`ResolutionSources`]
//! bundle.
//!
//! This is a behavior-preserving extraction of the logic that previously lived
//! inline in `cli/compile.rs`; the compiled output is byte-for-byte identical
//! (locked by `tests/integration_golden.rs`).

mod assembly;
mod error;
mod scope;
mod summary;
mod wiring;

use std::collections::HashMap;
use std::path::PathBuf;

use crate::ast::module::{CaseArm, ModuleDefinition};
use crate::ast::template::{ResourceInstance, TemplateDefinition};
use crate::codegen::assemble_output;
use crate::hooks::{CompileHooks, CompileSummary};
use crate::resolver::context::ResolveContext;
use crate::resolver::dispatch::dispatch_case;

pub use error::CompileError;

/// Cross-cutting resolution inputs shared by every resource.
///
/// These are the ingredients the CLI adapter derives from files and flags:
/// the flattened `--properties` map (dotted keys), the parsed `-D` CLI flags,
/// the `--include-path` list, and the template path (for the post-compile
/// summary). They are threaded, unchanged, through the whole pipeline.
pub struct ResolutionSources<'a> {
    /// Flattened properties (dotted keys such as `primary.region` / `db_params.name`).
    pub properties: &'a HashMap<String, String>,
    /// `-D key=value` overrides (highest precedence).
    pub cli_flags: &'a HashMap<String, String>,
    /// Fragment/module include search paths.
    pub include_paths: &'a [PathBuf],
    /// Original template path string, surfaced in the post-compile summary.
    pub template_path: &'a str,
}

/// The output of a successful [`compile`] run.
pub struct CompiledArtifact {
    /// The full, concatenated emitted IaC (governance comments included).
    pub output: String,
    /// Non-fatal warnings surfaced during assembly, in emission order. The CLI
    /// prints these to stderr.
    pub warnings: Vec<String>,
    /// Post-compile summary for the `PostCompileHook`. The CLI fires the hook
    /// after writing the output file (preserving the original ordering).
    pub summary: CompileSummary,
}

/// Run the compile pipeline over a parsed template and its resolved modules.
///
/// `module_map` / `resource_map` are keyed by resource name and are built by the
/// CLI adapter from the template (module resolution + parsing happens there).
/// `sources` bundles the cross-cutting resolution inputs; `hooks` supplies the
/// registry backend used during codegen.
///
/// Behavior is identical to the former inline `run_compile` body — see the
/// step-numbered comments, which mirror the original.
pub fn compile(
    template: &TemplateDefinition,
    module_map: &HashMap<String, ModuleDefinition>,
    resource_map: &HashMap<String, ResourceInstance>,
    sources: &ResolutionSources,
    hooks: &CompileHooks,
) -> Result<CompiledArtifact, CompileError> {
    let properties_map = sources.properties;
    let cli_flags = sources.cli_flags;

    // ── Step 5.5: Resource names must be identifier-safe ───────────────────
    // Checked before anything consumes a name. A resource name reaches the
    // output as a Terraform label / Bicep symbolic name (and, via
    // `${resource_id}`, a CloudFormation logical ID), and it is what the
    // cross-resource `${producer.output}` regex matches on. Names outside the
    // grammar used to emit invalid identifiers — or silently fail to match the
    // ASCII-only reference regex — at exit 0.
    for resource_sw in &template.resources {
        let name = &resource_sw.value.name;
        if let Err(reason) = crate::naming::validate_resource_name(&name.value) {
            return Err(CompileError::InvalidResourceName {
                span: name.span.clone(),
                name: name.value.clone(),
                reason: reason.to_string(),
            });
        }
    }

    // ── Step 6: Base context of cross-cutting values ──────────────────────
    // RESOURCE-SCOPED rendering. `ResolveContext` is a flat map, so a single
    // GLOBAL bare-name alias (`$name`) can hold only ONE value — but each resource
    // binds `name` to a different parameter (net→web-app, db→web-db, lb→web-app-lb).
    // The old flat model rendered every module's `$name` as the first-wins global
    // value, producing semantically WRONG output. We now build a SEPARATE context
    // per resource whose bare input names resolve against THAT resource's own
    // bindings/defaults. `base_ctx` holds only the genuinely cross-cutting values —
    // provider, region-mapping entries, flattened properties (dotted keys such as
    // `primary.region` / `db_params.name`), and CLI flags — used to resolve each
    // resource's binding VALUES (e.g. `$db_params.name`) and, later, provider/region.
    let base_ctx = ResolveContext::build(
        HashMap::new(),
        HashMap::new(),
        properties_map.clone(),
        cli_flags.clone(),
    );

    // ── Step 7: Per-resource scoped ingredients (defaults + resolved bindings) ──
    // For each resource R we collect, keyed by BARE input name, R's module
    // `default` values and R's template binding values (resolved against
    // `base_ctx`). Cross-resource `${producer.output}` refs cannot resolve yet
    // (arms not dispatched); they stay literal here and are rewritten in Step 9.6.
    // Layered per resource as gmod_defaults < gtpl_bindings < properties < cli_flags
    // (Step 8/15), preserving precedence CLI > properties > template binding > module
    // default WITHIN each resource's scope (docs/language-spec.md §6). Because each
    // resource is independent, two resources binding the same bare input to different
    // values is no longer a conflict — the old global-alias hard error is gone.
    let resource_defaults = scope::collect_resource_defaults(module_map);
    let mut resource_bindings = scope::collect_resource_bindings(template, &base_ctx)?;

    // ── Step 9: Dispatch case blocks, collect arm_map ─────────────────────
    // A module may declare MORE THAN ONE case block (e.g. `case "provider"` then
    // `case "engine"`). Each contributes code for the same resource, so the
    // dispatched arms are composed (code concatenated, outputs/variables merged)
    // rather than the last one overwriting the earlier ones. Dispatch resolves the
    // case variables against the resource's OWN scoped context.
    let mut arm_map: HashMap<String, CaseArm> = HashMap::new();
    for (resource_name, module) in module_map {
        let scoped = scope::build_scoped_context(
            resource_name,
            &resource_defaults,
            &resource_bindings,
            properties_map,
            cli_flags,
        );
        let mut combined: Option<CaseArm> = None;
        for case_sw in &module.generate.value.cases {
            let arm = dispatch_case(&case_sw.value, &scoped).map_err(|source| {
                CompileError::Dispatch {
                    resource: resource_name.clone(),
                    source: Box::new(source),
                }
            })?;
            match combined {
                None => combined = Some(arm.clone()),
                Some(ref mut acc) => {
                    if !acc.code.value.is_empty() {
                        acc.code.value.push('\n');
                    }
                    acc.code.value.push_str(&arm.code.value);
                    acc.variables.extend(arm.variables.iter().cloned());
                    acc.outputs.extend(arm.outputs.iter().cloned());
                }
            }
        }
        if let Some(arm) = combined {
            arm_map.insert(resource_name.clone(), arm);
        }
    }

    // ── Step 9.5: Build each producer's output map from its selected arm ────
    let (output_ref_map, output_var_map) = wiring::build_output_ref_maps(&arm_map);

    // ── Step 9.6: Resolve ${producer.output} refs in consumer bindings ─────
    // Folds resolved producer addresses into each consumer's scoped bindings and
    // returns the referenced `producer.output` keys per consumer for implicit edges.
    let consumer_output_refs =
        wiring::resolve_consumer_output_refs(template, &output_ref_map, &mut resource_bindings)?;

    // Build the final render-time scoped context for every resource, now that
    // cross-resource output wiring has been folded into each consumer's bindings.
    let render_ctx_map: HashMap<String, ResolveContext> = resource_map
        .keys()
        .map(|name| {
            let ctx = scope::build_scoped_context(
                name,
                &resource_defaults,
                &resource_bindings,
                properties_map,
                cli_flags,
            );
            (name.clone(), ctx)
        })
        .collect();

    // ── Step 9.7: Refuse template outputs that would carry a secret ────────
    wiring::check_sensitive_template_outputs(
        template,
        &output_ref_map,
        &output_var_map,
        module_map,
    )?;

    // ── Step 10: Build DependencyGraph, add explicit + implicit edges ──────
    let mut graph = assembly::build_dependency_graph(template, resource_map)?;
    wiring::add_implicit_edges(&mut graph, &output_var_map, &consumer_output_refs)?;

    // ── Step 11: Topological sort ──────────────────────────────────────────
    let topo = assembly::topo_order(&graph)?;

    // ── Step 12: Build provider_map and region_map ─────────────────────────
    let (provider_map, region_map) =
        assembly::resolve_provider_region_maps(resource_map, &render_ctx_map)?;

    // ── Step 13: Build region_mapping from ResolveContext ──────────────────
    let region_mapping = base_ctx.extract_region_mapping();

    // ── Step 14: Group resources by provider+region ────────────────────────
    let groups = assembly::group_resources(&topo, &provider_map, &region_map, &region_mapping)?;

    // ── Step 14.5: one compile emits one artifact ──────────────────────────
    // The loop below concatenates group outputs into a single string, which is
    // only meaningful for a single group. Two groups produced either a document
    // with repeated top-level sections (one region's stack silently lost to
    // last-key-wins) or two different dialects spliced together — both at exit 0.
    if groups.len() > 1 {
        return Err(CompileError::MultipleAssemblyGroups {
            groups: groups
                .iter()
                .map(|g| format!("{}/{}", g.provider, g.region))
                .collect(),
        });
    }

    // ── Step 15+16: Render each group and concatenate output ──────────────
    let include_path = sources.include_paths;

    let mut all_output = String::new();
    let mut warnings: Vec<String> = Vec::new();

    for (group_index, group) in groups.iter().enumerate() {
        // Use registry_backend from hooks (EXT-3): abstracted behind RegistryBackend trait.
        let result = assemble_output(
            group,
            module_map,
            &arm_map,
            &render_ctx_map,
            resource_map,
            include_path,
            hooks.registry_backend.as_deref(),
        )
        .map_err(|source| CompileError::Assembly {
            provider: group.provider.clone(),
            region: group.region.clone(),
            source: Box::new(source),
        })?;
        if !all_output.is_empty() {
            all_output.push('\n');
        }
        all_output.push_str(&result.output);

        // ── Step 15.5: Emit the template-level outputs {} block ────────────
        // Resolved like consumer bindings and rendered in the group's target
        // dialect (CFN Outputs: / Bicep output statements / Terraform output
        // blocks). See wiring::resolve_template_outputs_for_group for the
        // group-scoping rules.
        let template_outputs = wiring::resolve_template_outputs_for_group(
            template,
            &output_ref_map,
            &output_var_map,
            &render_ctx_map,
            &group.resources_in_order,
            group_index == 0,
        );
        // A `${resource.output}` that survives resolution names a DECLARED
        // resource whose dispatched arm never mapped that output, so it would
        // reach the deployed IaC as literal `${net.vpc_id}` text. This is the
        // same defect as a dangling reference in a binding (which is an error),
        // reached by a different code path — it used to warn and exit 0, so a
        // typo in an `outputs {}` block still shipped.
        for (name, value) in &template_outputs {
            for res in resource_map.keys() {
                if value.contains(&format!("${{{res}.")) {
                    return Err(CompileError::DanglingTemplateOutput {
                        output: name.clone(),
                        resource: res.clone(),
                        provider: group.provider.clone(),
                        value: value.clone(),
                    });
                }
            }
        }
        let outputs_section =
            crate::codegen::render_template_outputs(&group.provider, &template_outputs);
        if !outputs_section.is_empty() {
            if !all_output.ends_with('\n') {
                all_output.push('\n');
            }
            all_output.push('\n');
            all_output.push_str(&outputs_section);
        }

        // Collect warnings; the CLI surfaces them to stderr.
        for issue in &result.issues {
            warnings.push(issue.message.clone());
        }
    }

    // ── Build CompileSummary for the post-compile hook (EXT-2) ─────────────
    let summary = summary::build_summary(
        module_map,
        resource_map,
        &arm_map,
        &render_ctx_map,
        sources.template_path,
    );

    Ok(CompiledArtifact {
        output: all_output,
        warnings,
        summary,
    })
}

// ---------------------------------------------------------------------------
// Unit tests at the pipeline boundary.
//
// These exercise behaviour that was previously only integration-tested: the
// four-layer binding precedence (module default < template binding < properties
// < CLI) and resource-scoped rendering (two resources binding the same bare
// input to different values each render their own). They drive the real
// `compile` entry point with inline template/module sources parsed the same way
// the CLI adapter parses them.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::CompileHooks;
    use crate::parser::module::parse_module_file;
    use crate::parser::template::parse_template_file;

    /// Parse inline template + module sources into the maps the pipeline expects,
    /// then run `compile` and return the emitted output. `properties` and `cli`
    /// are `(key, value)` pairs; `provider`/`region` are supplied via `cli` so
    /// every resource has a resolvable provider/region.
    fn run(
        template_src: &str,
        modules: &[(&str, &str)],
        properties: &[(&str, &str)],
        cli: &[(&str, &str)],
    ) -> String {
        let template = parse_template_file(template_src, "t.gtpl").expect("parse template");

        let mut module_map: HashMap<String, ModuleDefinition> = HashMap::new();
        let mut resource_map: HashMap<String, ResourceInstance> = HashMap::new();
        for rsw in &template.resources {
            let r = &rsw.value;
            let module_name = r.module_ref.value.clone();
            let src = modules
                .iter()
                .find(|(k, _)| *k == module_name)
                .unwrap_or_else(|| panic!("missing module source for {module_name}"))
                .1;
            let md = parse_module_file(src, &format!("{module_name}.gmod")).expect("parse module");
            module_map.insert(r.name.value.clone(), md);
            resource_map.insert(r.name.value.clone(), r.clone());
        }

        let props: HashMap<String, String> = properties
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let flags: HashMap<String, String> = cli
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        let sources = ResolutionSources {
            properties: &props,
            cli_flags: &flags,
            include_paths: &[],
            template_path: "t.gtpl",
        };

        let hooks = CompileHooks::default_ce();
        compile(&template, &module_map, &resource_map, &sources, &hooks)
            .expect("pipeline compile should succeed")
            .output
    }

    /// A single-input module that emits `tier = "$tier"`. `tier` has a module
    /// default so the lowest precedence layer is always present.
    const TIER_MODULE: &str = r#"
module "m" {
  metadata {
    description = "tier module"
    version     = "0.1.0"
  }
  interface {
    inputs {
      tier = {
        required  = false
        sensitive = false
        default   = "from-default"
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
            tier = "$tier"
          }
        EOT
      }
    }
  }
}
"#;

    fn tier_template(binding: Option<&str>) -> String {
        let inputs = match binding {
            Some(v) => format!("    inputs {{\n      tier = \"{v}\"\n    }}"),
            None => "    inputs {}".to_string(),
        };
        format!(
            r#"
template "prec" {{
  metadata {{
    description = "precedence"
    version     = "0.1.0"
  }}
  parameters {{}}
  resource "r" {{
    module = "m"
{inputs}
  }}
  outputs {{}}
}}
"#
        )
    }

    // ── Precedence: module default < template binding < properties < CLI ──────

    #[test]
    fn precedence_module_default_used_when_nothing_else_binds() {
        let out = run(
            &tier_template(None),
            &[("m", TIER_MODULE)],
            &[],
            &[("provider", "aws"), ("region", "us-east-1")],
        );
        assert!(
            out.contains("tier = \"from-default\""),
            "with no binding/property/flag, the module default must render. Got:\n{out}"
        );
    }

    #[test]
    fn precedence_template_binding_beats_module_default() {
        let out = run(
            &tier_template(Some("from-binding")),
            &[("m", TIER_MODULE)],
            &[],
            &[("provider", "aws"), ("region", "us-east-1")],
        );
        assert!(
            out.contains("tier = \"from-binding\""),
            "template binding must override the module default. Got:\n{out}"
        );
        assert!(
            !out.contains("from-default"),
            "module default must NOT survive once a template binding is present. Got:\n{out}"
        );
    }

    #[test]
    fn precedence_properties_beat_template_binding() {
        let out = run(
            &tier_template(Some("from-binding")),
            &[("m", TIER_MODULE)],
            &[("tier", "from-properties")],
            &[("provider", "aws"), ("region", "us-east-1")],
        );
        assert!(
            out.contains("tier = \"from-properties\""),
            "properties must override the template binding. Got:\n{out}"
        );
        assert!(
            !out.contains("from-binding") && !out.contains("from-default"),
            "neither binding nor default may survive once properties bind the input. Got:\n{out}"
        );
    }

    #[test]
    fn precedence_cli_flag_beats_everything() {
        let out = run(
            &tier_template(Some("from-binding")),
            &[("m", TIER_MODULE)],
            &[("tier", "from-properties")],
            &[
                ("tier", "from-cli"),
                ("provider", "aws"),
                ("region", "us-east-1"),
            ],
        );
        assert!(
            out.contains("tier = \"from-cli\""),
            "CLI flag (-D) must have the highest precedence. Got:\n{out}"
        );
        assert!(
            !out.contains("from-properties")
                && !out.contains("from-binding")
                && !out.contains("from-default"),
            "no lower-precedence layer may survive a CLI flag. Got:\n{out}"
        );
    }

    // ── Resource-scoping: same bare input, different value per resource ───────

    #[test]
    fn resource_scoping_same_input_different_values_render_independently() {
        let module = r#"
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
        let out = run(
            template,
            &[("m", module)],
            &[],
            &[("provider", "aws"), ("region", "us-east-1")],
        );
        assert!(
            out.contains("flavor = \"vanilla\""),
            "r1 must render its OWN flavor 'vanilla' (resource-scoped). Got:\n{out}"
        );
        assert!(
            out.contains("flavor = \"chocolate\""),
            "r2 must render its OWN flavor 'chocolate', not a global first-wins alias. Got:\n{out}"
        );
    }

    // ── Cross-resource output wiring folds into the consumer's scope ──────────

    #[test]
    fn cross_resource_output_ref_is_translated() {
        let producer = r#"
module "net" {
  metadata {
    description = "net"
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
        let consumer = r#"
module "db" {
  metadata {
    description = "db"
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
    description = "wiring"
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
        let out = run(
            template,
            &[("net", producer), ("db", consumer)],
            &[],
            &[("provider", "aws"), ("region", "us-east-1")],
        );
        assert!(
            out.contains("aws_vpc.a.id"),
            "consumer binding must render the producer's translated address. Got:\n{out}"
        );
        assert!(
            !out.contains("${a.vpc_id}"),
            "the raw graydr ref must be gone after wiring. Got:\n{out}"
        );
    }
}
