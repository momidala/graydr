use crate::cli::args::ValidateArgs;
use crate::hooks::CompileHooks;
use crate::parser::fragment::parse_fragment_file;
use crate::parser::module::parse_module_file;
use crate::parser::template::parse_template_file;
use std::fs;
use std::path::PathBuf;

/// Structural checks a single template file can be held to without resolving
/// its modules: the resource-name grammar and uniqueness.
///
/// Deliberately narrow. Anything needing a module (input wiring, case dispatch,
/// cross-resource outputs) belongs to `compile`, which has the modules in hand.
fn check_template_structure(
    template: &crate::ast::template::TemplateDefinition,
    filename: &str,
) -> Result<(), String> {
    let mut messages: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();

    for resource_sw in &template.resources {
        let name = &resource_sw.value.name;
        if let Err(reason) = crate::naming::validate_resource_name(&name.value) {
            messages.push(format!(
                "{}: invalid resource name \"{}\" — {reason}",
                name.span, name.value
            ));
        }
        if seen.contains(&name.value.as_str()) {
            messages.push(format!(
                "{}: duplicate resource name \"{}\" — resource names must be unique",
                name.span, name.value
            ));
        } else {
            seen.push(name.value.as_str());
        }
    }

    if messages.is_empty() {
        Ok(())
    } else {
        let _ = filename;
        Err(messages.join("\n"))
    }
}

pub fn run_validate(args: ValidateArgs, hooks: &CompileHooks) {
    if args.files.is_empty() {
        eprintln!("error: no input files given to `graydr validate` (check your glob/arguments)");
        std::process::exit(2);
    }

    let mut has_error = false;

    for path in &args.files {
        let filename = path.to_string_lossy();

        // Check the literal path exists before doing anything else. Without this, a
        // typo'd `.gmod` path (e.g. `validate missing.gmod`) fell into the module
        // resolver below and came back as "module not found in include path" — technically
        // accurate, but a confusing way to report a plain file-not-found to someone who
        // just typed a path directly on the command line.
        if !path.exists() {
            eprintln!("error: file not found: {}", filename);
            has_error = true;
            continue;
        }

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let source = match ext {
            "gmod" => {
                // Use module resolver (EXT-1) for .gmod files
                let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let include_dir = path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("."));
                match hooks.module_resolver.resolve(module_name, &[include_dir]) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error reading {}: {}", filename, e);
                        has_error = true;
                        continue;
                    }
                }
            }
            _ => {
                // For .gtpl, .gfrag, and other files, use fs::read_to_string directly
                match fs::read_to_string(path) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error reading {}: {}", filename, e);
                        has_error = true;
                        continue;
                    }
                }
            }
        };
        // Accepted extensions mirror `graydr fmt`, which formats any of .gmod/.gtpl/.gfrag —
        // validate previously rejected .gfrag as an "unknown file type" even though it is a
        // first-class graydr source extension with its own parser.
        let result = match ext {
            "gmod" => parse_module_file(&source, &filename)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            "gtpl" => match parse_template_file(&source, &filename) {
                // Parsing is not the whole of a template's structural validity.
                // `compile` refuses an invalid or duplicated resource name, and
                // both are single-file properties a validator can see — so a
                // pre-commit `graydr validate` used to pass on templates that
                // could never compile.
                Ok(template) => check_template_structure(&template, &filename),
                Err(e) => Err(e.to_string()),
            },
            "gfrag" => parse_fragment_file(&source, &filename)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            _ => {
                eprintln!("warning: skipping unknown file type: {}", filename);
                continue;
            }
        };
        if let Err(e) = result {
            eprintln!("{}", e);
            has_error = true;
        }
    }

    if has_error {
        std::process::exit(1);
    }
}
