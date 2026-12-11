//! Cross-resource output wiring: producer output maps, `${producer.output}`
//! reference translation, and the implicit dependency edges they induce.
//!
//! For every resource, each `outputs { name = "<iac-expr>" }` entry in its
//! selected arm becomes an addressable output `producer.name` whose value is the
//! translated provider address. Consumer bindings that reference
//! `${producer.output}` are rewritten to that address (folded into the
//! consumer's scoped bindings), and each such reference adds a real
//! producer → consumer dependency edge (BUG-3).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::ast::module::CaseArm;
use crate::ast::template::TemplateDefinition;
use crate::graph::DependencyGraph;
use crate::resolver::dispatch::resolve_output_mapping;

use super::CompileError;

/// Build each producer's output map from its selected arm (Step 9.5).
///
/// Returns `(output_ref_map, output_var_map)`:
///   * `output_ref_map`: `producer.output` → translated provider address.
///   * `output_var_map`: `producer.output` → producer resource name, used for
///     implicit dependency edges.
pub(super) fn build_output_ref_maps(
    arm_map: &HashMap<String, CaseArm>,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut output_ref_map: HashMap<String, String> = HashMap::new();
    let mut output_var_map: HashMap<String, String> = HashMap::new();
    for (resource_name, arm) in arm_map {
        for out_sw in &arm.outputs {
            let mapping = &out_sw.value;
            let resolved = resolve_output_mapping(mapping, resource_name);
            let key = format!("{}.{}", resource_name, mapping.name.value);
            output_ref_map.insert(key.clone(), resolved);
            output_var_map.insert(key, resource_name.clone());
        }
    }
    (output_ref_map, output_var_map)
}

/// Resolve `${producer.output}` refs in consumer bindings (Step 9.6).
///
/// A binding value such as `subnet_ids = "${net.subnet_ids}"` must render the
/// producer's translated address, not the literal `${net.subnet_ids}`. The
/// resolved value is folded into the CONSUMER's scoped binding map under its bare
/// input name (overriding the literal captured during binding collection).
///
/// Returns the referenced `producer.output` keys per consumer so implicit
/// dependency edges can be added (BUG-3).
pub(super) fn resolve_consumer_output_refs(
    template: &TemplateDefinition,
    output_ref_map: &HashMap<String, String>,
    resource_bindings: &mut HashMap<String, HashMap<String, String>>,
) -> Result<Vec<(String, Vec<String>)>, CompileError> {
    let resource_names: HashSet<String> = template
        .resources
        .iter()
        .map(|sw| sw.value.name.value.clone())
        .collect();

    let mut consumer_output_refs: Vec<(String, Vec<String>)> = Vec::new();
    for resource_sw in &template.resources {
        let resource = &resource_sw.value;
        let consumer_name = &resource.name.value;
        let mut refs_for_consumer: Vec<String> = Vec::new();
        for binding_sw in &resource.inputs {
            let binding = &binding_sw.value;
            let (resolved_value, referenced, dangling) =
                resolve_output_refs(&binding.value.value, output_ref_map, &resource_names);

            if let Some(bad) = dangling.into_iter().next() {
                return Err(CompileError::DanglingOutputRef(Box::new(
                    super::error::DanglingOutputRef {
                        span: binding.value.span.clone(),
                        consumer: consumer_name.clone(),
                        input: binding.key.value.clone(),
                        reference: bad.reference,
                        producer: bad.producer,
                        output: bad.output,
                    },
                )));
            }

            if !referenced.is_empty() {
                // Override the raw literal stored in this consumer's scope.
                if let Some(bindings) = resource_bindings.get_mut(consumer_name) {
                    bindings.insert(binding.key.value.clone(), resolved_value);
                }
                refs_for_consumer.extend(referenced);
            }
        }
        if !refs_for_consumer.is_empty() {
            consumer_output_refs.push((consumer_name.clone(), refs_for_consumer));
        }
    }
    Ok(consumer_output_refs)
}

/// Refuse a template `outputs {}` entry whose value carries a sensitive input.
///
/// A template output is emitted into the artifact's outputs section, and a
/// CloudFormation `Outputs:` value is readable by anyone who can call
/// `DescribeStacks` — a far wider audience than whoever may read the template.
/// So a module input marked `sensitive` reaching one is a real escalation, not
/// just an untidy artifact.
///
/// This is checked WITHOUT needing value provenance, which the flat resolve
/// context cannot supply. The producer's output mapping has not yet had its
/// `$input` references substituted at this point, so the mapping can be read
/// directly: if it names a sensitive input of the producing module, the output
/// derives from a secret no matter what the value turns out to be. Matching
/// against resolved secret VALUES instead would miss any value transformed on
/// the way through — the failure mode of a security check that reports success.
pub(super) fn check_sensitive_template_outputs(
    template: &TemplateDefinition,
    output_ref_map: &HashMap<String, String>,
    output_var_map: &HashMap<String, String>,
    module_map: &HashMap<String, crate::ast::module::ModuleDefinition>,
) -> Result<(), CompileError> {
    let re = output_ref_regex();

    for mapping_sw in &template.outputs.value.mappings {
        let mapping = &mapping_sw.value;
        for cap in re.captures_iter(&mapping.template.value) {
            let key = format!("{}.{}", &cap[1], &cap[2]);
            let (Some(unsubstituted), Some(producer)) =
                (output_ref_map.get(&key), output_var_map.get(&key))
            else {
                continue;
            };
            let Some(module) = module_map.get(producer) else {
                continue;
            };

            for input_sw in &module.interface.value.inputs {
                let input = &input_sw.value;
                if !input.sensitive {
                    continue;
                }
                if references_variable(unsubstituted, &input.name.value) {
                    return Err(CompileError::SensitiveValueInOutput {
                        span: mapping.template.span.clone(),
                        output: mapping.name.value.clone(),
                        producer: producer.clone(),
                        input: input.name.value.clone(),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Whether `text` contains a `$name` reference to exactly `name`.
///
/// Bounded on the right so `$db` does not match a mapping that references
/// `$db_password`.
fn references_variable(text: &str, name: &str) -> bool {
    let needle = format!("${name}");
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(idx) = text[from..].find(&needle) {
        let start = from + idx;
        let after = start + needle.len();
        let next_is_ident = bytes
            .get(after)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
        if !next_is_ident {
            return true;
        }
        from = after;
    }
    false
}

/// Add implicit dependency edges (producer → consumer) from cross-resource
/// output references, so `${producer.output}` wiring creates a real dependency
/// ordering (BUG-3).
pub(super) fn add_implicit_edges(
    graph: &mut DependencyGraph,
    output_var_map: &HashMap<String, String>,
    consumer_output_refs: &[(String, Vec<String>)],
) -> Result<(), CompileError> {
    for (consumer_name, refs) in consumer_output_refs {
        if let Some(resource) = graph.add_implicit_edges(output_var_map, consumer_name, refs) {
            return Err(CompileError::SelfOutputReference { resource });
        }
    }
    Ok(())
}

/// Resolve `${producer.output}` references inside a binding value string.
///
/// For each `${resource.output}` sequence whose `resource.output` key is present in
/// `output_ref_map`, the whole `${...}` is replaced with the producer's translated
/// output value. Any `${...}` that does NOT match a known producer output is left
/// verbatim (it is ordinary IaC-native interpolation, e.g. `${var.region}`).
///
/// Returns the rewritten string and the list of `producer.output` keys that were
/// actually resolved (used to add implicit dependency edges).
fn output_ref_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$\{([a-zA-Z_][a-zA-Z0-9_-]*)\.([a-zA-Z_][a-zA-Z0-9_.-]*)\}").unwrap()
    })
}

/// A `${a.b}` that named a declared resource but did not resolve.
///
/// Distinguishing this from IaC-native interpolation is what makes the check
/// safe: `${var.region}` and `${aws_s3_bucket.foo.id}` name no declared
/// resource and are left alone, while `${net.vcp_id}` — where `net` IS a
/// resource in this template — can only be a mistake.
pub(super) struct DanglingRef {
    pub reference: String,
    pub producer: String,
    pub output: String,
}

fn resolve_output_refs(
    value: &str,
    output_ref_map: &HashMap<String, String>,
    resource_names: &HashSet<String>,
) -> (String, Vec<String>, Vec<DanglingRef>) {
    let re = output_ref_regex();

    let mut out = String::with_capacity(value.len());
    let mut referenced: Vec<String> = Vec::new();
    let mut dangling: Vec<DanglingRef> = Vec::new();
    let mut last_end = 0;

    for cap in re.captures_iter(value) {
        let whole = cap.get(0).unwrap();
        let producer = cap.get(1).unwrap().as_str();
        let output = cap.get(2).unwrap().as_str();
        let key = format!("{}.{}", producer, output);
        if let Some(replacement) = output_ref_map.get(&key) {
            out.push_str(&value[last_end..whole.start()]);
            out.push_str(replacement);
            last_end = whole.end();
            referenced.push(key);
        } else if resource_names.contains(producer) {
            // Names a real resource but resolves to nothing: a typo'd output
            // name, or an output this provider's dispatched arm never maps.
            // Left verbatim this shipped `${net.vcp_id}` into deployed IaC.
            dangling.push(DanglingRef {
                reference: whole.as_str().to_string(),
                producer: producer.to_string(),
                output: output.to_string(),
            });
        }
        // Non-matching ${...} is left untouched (do not advance last_end).
    }
    out.push_str(&value[last_end..]);
    (out, referenced, dangling)
}

/// Resolve the template-level `outputs {}` block for one assembly group
/// (Step 15.5).
///
/// Each template output value is resolved like a consumer binding —
/// `${producer.output}` refs are rewritten to the producer's translated
/// provider address — with one addition: because template outputs never go
/// through a consumer render pass, any `$input` references embedded in the
/// producer's mapping value are substituted here against the PRODUCER's
/// scoped context. Group scoping: an output that references producers is
/// emitted only in the group that contains ALL of them (refs across groups
/// would emit a dangling address into the wrong dialect); a literal output
/// (no refs) is emitted in the first group only, so a multi-group compile
/// does not duplicate it.
pub(super) fn resolve_template_outputs_for_group(
    template: &TemplateDefinition,
    output_ref_map: &HashMap<String, String>,
    output_var_map: &HashMap<String, String>,
    render_ctx_map: &HashMap<String, crate::resolver::context::ResolveContext>,
    group_resources: &[String],
    is_first_group: bool,
) -> Vec<(String, String)> {
    let re = output_ref_regex();
    let mut outputs: Vec<(String, String)> = Vec::new();
    for mapping_sw in &template.outputs.value.mappings {
        let mapping = &mapping_sw.value;
        let value = &mapping.template.value;

        let mut resolved = String::with_capacity(value.len());
        let mut referenced: Vec<String> = Vec::new();
        let mut last_end = 0;
        for cap in re.captures_iter(value) {
            let whole = cap.get(0).unwrap();
            let key = format!("{}.{}", &cap[1], &cap[2]);
            if let Some(replacement) = output_ref_map.get(&key) {
                let producer = &output_var_map[&key];
                let substituted = match render_ctx_map.get(producer) {
                    Some(ctx) => crate::codegen::substitute_output_value(replacement, ctx),
                    None => replacement.clone(),
                };
                resolved.push_str(&value[last_end..whole.start()]);
                resolved.push_str(&substituted);
                last_end = whole.end();
                referenced.push(key);
            }
        }
        resolved.push_str(&value[last_end..]);

        let emit_here = if referenced.is_empty() {
            is_first_group
        } else {
            referenced.iter().all(|key| {
                output_var_map
                    .get(key)
                    .is_some_and(|producer| group_resources.iter().any(|r| r == producer))
            })
        };
        if emit_here {
            outputs.push((mapping.name.value.clone(), resolved));
        }
    }
    outputs
}
