//! Resource-scoped binding, precedence, and per-resource ingredient collection.
//!
//! The compiler renders each resource against its OWN scope: bare input names
//! (`$name`, `$instance_class`, …) resolve to THAT resource's values, so two
//! resources binding the same bare input to different values render
//! independently. This module owns:
//!
//!   * module-`default` collection (per resource),
//!   * template-binding resolution (per resource, against the cross-cutting
//!     base context),
//!   * construction of the per-resource [`ResolveContext`] with precedence
//!     `CLI > properties > template binding > module default`
//!     (docs/language-spec.md §6), and
//!   * the single-value binding resolver used for both scoped bindings and the
//!     later provider/region lookups.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

use crate::ast::common::Literal;
use crate::ast::module::ModuleDefinition;
use crate::ast::span::Span;
use crate::ast::template::TemplateDefinition;
use crate::resolver::context::ResolveContext;

use super::CompileError;

/// Collect each resource's module `default` values, keyed by bare input name.
///
/// This is the LOWEST-precedence layer of every resource's scope.
pub(super) fn collect_resource_defaults(
    module_map: &HashMap<String, ModuleDefinition>,
) -> HashMap<String, HashMap<String, String>> {
    let mut resource_defaults: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (resource_name, module) in module_map {
        let mut defaults: HashMap<String, String> = HashMap::new();
        for input_sw in &module.interface.value.inputs {
            let input = &input_sw.value;
            if let Some(ref default_sw) = input.default {
                let str_val = match &default_sw.value {
                    Literal::String(s) => s.clone(),
                    Literal::Bool(b) => b.to_string(),
                    Literal::Number(n) => n.to_string(),
                };
                defaults.insert(input.name.value.clone(), str_val);
            }
        }
        resource_defaults.insert(resource_name.clone(), defaults);
    }
    resource_defaults
}

/// Collect each resource's template binding values, resolved against `base_ctx`.
///
/// Cross-resource `${producer.output}` refs cannot resolve yet (arms are not
/// dispatched) — they stay literal here and are rewritten during output wiring.
pub(super) fn collect_resource_bindings(
    template: &TemplateDefinition,
    base_ctx: &ResolveContext,
) -> Result<HashMap<String, HashMap<String, String>>, CompileError> {
    let mut resource_bindings: HashMap<String, HashMap<String, String>> = HashMap::new();
    for resource_sw in &template.resources {
        let resource = &resource_sw.value;
        let resource_name = &resource.name.value;
        let mut bindings: HashMap<String, String> = HashMap::new();
        for binding_sw in &resource.inputs {
            let binding = &binding_sw.value;
            match resolve_binding_value(&binding.value.value, base_ctx) {
                Ok(resolved) => {
                    bindings.insert(binding.key.value.clone(), resolved);
                }
                Err(variable) => {
                    return Err(CompileError::UnresolvableBinding {
                        span: binding.value.span.clone(),
                        resource: resource_name.clone(),
                        input: binding.key.value.clone(),
                        variable,
                    });
                }
            }
        }
        resource_bindings.insert(resource_name.clone(), bindings);
    }
    Ok(resource_bindings)
}

/// Build a resource-scoped [`ResolveContext`] from the collected per-resource
/// ingredients.
///
/// Layer order (lowest → highest priority): module defaults, template bindings,
/// properties, CLI flags — preserving `CLI > properties > template binding >
/// module default` (docs/language-spec.md §6) WITHIN this resource's scope. Bare
/// input names (`$name`, `$instance_class`, …) resolve to THIS resource's own
/// values, so each resource renders independently.
pub(super) fn build_scoped_context(
    resource_name: &str,
    resource_defaults: &HashMap<String, HashMap<String, String>>,
    resource_bindings: &HashMap<String, HashMap<String, String>>,
    properties_map: &HashMap<String, String>,
    cli_flags: &HashMap<String, String>,
) -> ResolveContext {
    ResolveContext::build(
        resource_defaults
            .get(resource_name)
            .cloned()
            .unwrap_or_default(),
        resource_bindings
            .get(resource_name)
            .cloned()
            .unwrap_or_default(),
        properties_map.clone(),
        cli_flags.clone(),
    )
}

/// Regex for a `$name` / `$group.field` reference inside a binding value.
///
/// `${...}` is deliberately unmatched: `{` is not in the leading character
/// class, so IaC-native interpolation and cross-resource `${producer.output}`
/// refs pass through for the wiring pass to handle.
fn binding_var_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$([a-zA-Z_][a-zA-Z0-9_]*(?:\.[a-zA-Z_][a-zA-Z0-9_]*)*)").unwrap()
    })
}

/// Resolve every `$variable` reference in a binding value against `ctx`.
///
/// Returns `Err(name)` with the first reference that did not resolve.
///
/// Two behaviors changed here, and both were silent-wrong-output bugs:
///
/// * A value mixing literals and references (`"$net.name-first"`) used to be
///   returned VERBATIM, on the theory that it was a "complex expression". It
///   was then stored as the binding, and render-time substitution is
///   single-pass, so the un-substituted `$net.name` reached the output as
///   literal text. Such values are now substituted here.
/// * A value that looked like a single reference but did not resolve used to
///   yield `None`, and the caller dropped the binding entirely — so the
///   module's own `default` stood in for the value the user explicitly asked
///   for, at exit 0. That is reported to the caller now.
pub(super) fn resolve_binding_value(value: &str, ctx: &ResolveContext) -> Result<String, String> {
    let trimmed = value.trim();
    if !trimmed.contains('$') {
        return Ok(trimmed.to_string());
    }

    // `$$` escapes a literal `$`. Without it, making unresolved references an
    // error (rather than silently dropping the binding) made every literal
    // dollar a hard failure: `name = "p$ssw0rd"` reported that `$ssw0rd` had no
    // value and suggested supplying one — actively misleading for a password,
    // a shell snippet, or a regex.
    //
    // Escapes are consumed FIRST, into a sentinel that cannot appear in the
    // regex's character class, so the `$` they protect is never scanned as a
    // reference and never rescanned after substitution.
    const ESCAPED_DOLLAR: &str = "\u{E004}\u{E005}";
    let masked = trimmed.replace("$$", ESCAPED_DOLLAR);

    let span = Span::synthetic();
    let mut out = String::with_capacity(masked.len());
    let mut last_end = 0;

    for cap in binding_var_regex().captures_iter(&masked) {
        let whole = cap.get(0).unwrap();
        let name = cap.get(1).unwrap().as_str();
        match ctx.resolve(name, &span) {
            Ok(resolved) => {
                out.push_str(&masked[last_end..whole.start()]);
                out.push_str(resolved);
                last_end = whole.end();
            }
            Err(_) => return Err(name.to_string()),
        }
    }
    out.push_str(&masked[last_end..]);
    Ok(out.replace(ESCAPED_DOLLAR, "$"))
}
