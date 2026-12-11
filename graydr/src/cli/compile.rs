//! Thin CLI adapter for the `compile` subcommand.
//!
//! Responsibilities kept here are strictly the shell around the compiler:
//!   * argument handling,
//!   * reading the template and properties files / parsing `-D` flags (file I/O),
//!   * resolving each resource's module via the `ModuleResolver` hook,
//!   * calling [`crate::pipeline::compile`] with the assembled inputs,
//!   * writing the emitted output, and
//!   * error / warning presentation and firing the post-compile hook.
//!
//! All language semantics (binding resolution, precedence, case dispatch,
//! cross-resource wiring, dependency graph, provider/region assembly, codegen)
//! live in [`crate::pipeline`].

use std::collections::HashMap;
use std::fs;
use std::io::Write;

use anyhow::Context;
use serde_yaml_ng::Value;

use crate::cli::args::CompileArgs;
use crate::hooks::CompileHooks;
use crate::parser::module::parse_module_file;
use crate::parser::template::parse_template_file;
use crate::pipeline::{self, CompileError, ResolutionSources};
use crate::resolver::merge::{deep_merge, flatten_to_dotted, parse_cli_flag};

pub fn run_compile(args: CompileArgs, hooks: &CompileHooks) -> anyhow::Result<()> {
    // ── Step 1: Read template file ─────────────────────────────────────────
    let template_path = args.template.to_string_lossy().to_string();
    let template_source = fs::read_to_string(&args.template)
        .with_context(|| format!("reading template file {}", template_path))?;

    // ── Step 2: Parse template ─────────────────────────────────────────────
    let template = parse_template_file(&template_source, &template_path)
        .with_context(|| format!("parsing template {}", template_path))?;

    // ── Step 3: Load and parse each resource's .gmod file ─────────────────
    let mut module_map = HashMap::new();
    let mut resource_map = HashMap::new();

    for resource_sw in &template.resources {
        let resource = &resource_sw.value;
        let resource_name = resource.name.value.clone();
        let module_name = &resource.module_ref.value;

        // Use module resolver (EXT-1): abstracts filesystem or EE override.
        let gmod_path_str = format!("{}.gmod", module_name);
        let gmod_source = hooks
            .module_resolver
            .resolve(module_name, &args.include_path)
            .with_context(|| format!("resolving module {}", module_name))?;

        let module_def = parse_module_file(&gmod_source, &gmod_path_str)
            .with_context(|| format!("parsing module {}", gmod_path_str))?;

        // BUG-4: a duplicate resource name would silently overwrite the earlier
        // definition in both maps, dropping one resource from the output.
        if resource_map.contains_key(&resource_name) {
            return Err(CompileError::DuplicateResource {
                resource: resource_name.clone(),
            }
            .into());
        }

        module_map.insert(resource_name.clone(), module_def);
        resource_map.insert(resource_name, resource.clone());
    }

    // ── Step 4: Multi-file properties merge (CLI-06) ──────────────────────
    let mut merged: Value = Value::Null;

    for props_path in &args.properties {
        let props_path_str = props_path.to_string_lossy().to_string();
        let content = fs::read_to_string(props_path)
            .with_context(|| format!("reading properties file {}", props_path_str))?;

        let v: Value = if props_path.extension().and_then(|e| e.to_str()) == Some("json") {
            let json_val: serde_json::Value = serde_json::from_str(&content)
                .with_context(|| format!("parsing JSON properties {}", props_path_str))?;
            let json_str = serde_json::to_string(&json_val)
                .with_context(|| format!("re-serializing JSON properties {}", props_path_str))?;
            serde_yaml_ng::from_str(&json_str)
                .with_context(|| format!("converting JSON properties to YAML {}", props_path_str))?
        } else {
            serde_yaml_ng::from_str(&content)
                .with_context(|| format!("parsing YAML properties {}", props_path_str))?
        };

        if matches!(merged, Value::Null) {
            merged = v;
        } else {
            deep_merge(&mut merged, v);
        }
    }

    let mut properties_map: HashMap<String, String> = HashMap::new();
    if !matches!(merged, Value::Null) {
        flatten_to_dotted(merged, "", &mut properties_map)
            .with_context(|| "flattening merged properties to dotted map")?;
    }

    // ── Step 5: Parse -D flags ─────────────────────────────────────────────
    // A malformed -D is an error, not something to skip: silently dropping it
    // compiles with the override the user asked for simply absent.
    let mut cli_flags: HashMap<String, String> = HashMap::new();
    for define in &args.defines {
        let (key, value) = parse_cli_flag(define).map_err(anyhow::Error::msg)?;
        if let Some(previous) = cli_flags.insert(key.clone(), value.clone()) {
            if previous != value {
                eprintln!(
                    "warning: -D {key} given more than once ('{previous}' then '{value}'); \
                     using '{value}'"
                );
            }
        }
    }

    // ── Step 6: Run the compile pipeline ───────────────────────────────────
    let sources = ResolutionSources {
        properties: &properties_map,
        cli_flags: &cli_flags,
        include_paths: &args.include_path,
        template_path: &template_path,
    };

    let artifact = pipeline::compile(&template, &module_map, &resource_map, &sources, hooks)?;

    // ── Step 7: Write output ────────────────────────────────────────────────
    if let Some(ref output_path) = args.output {
        fs::write(output_path, &artifact.output)
            .with_context(|| format!("writing output to {}", output_path.display()))?;
    } else {
        std::io::stdout()
            .write_all(artifact.output.as_bytes())
            .with_context(|| "writing output to stdout")?;
    }

    // Surface assembly warnings to stderr.
    for warning in &artifact.warnings {
        eprintln!("warning: {}", warning);
    }

    // Post-compile hook (EXT-2): fire on success after writing output.
    hooks.post_compile.on_compile_success(&artifact.summary);

    Ok(())
}
