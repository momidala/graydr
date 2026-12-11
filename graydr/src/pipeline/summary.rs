//! Construction of the [`CompileSummary`] fed to the post-compile hook,
//! including sensitive-value redaction.

use std::collections::{HashMap, HashSet};

use crate::ast::module::{CaseArm, ModuleDefinition};
use crate::ast::template::ResourceInstance;
use crate::hooks::{ArmSelection, CompileSummary, ModuleUsage};
use crate::resolver::context::ResolveContext;

/// Build the [`CompileSummary`] fed to the post-compile hook.
///
/// Sensitive inputs are redacted by bare input name AND by the dotted
/// `resource.input` suffix (M7).
pub(super) fn build_summary(
    module_map: &HashMap<String, ModuleDefinition>,
    resource_map: &HashMap<String, ResourceInstance>,
    arm_map: &HashMap<String, CaseArm>,
    render_ctx_map: &HashMap<String, ResolveContext>,
    template_path: &str,
) -> CompileSummary {
    let sensitive_inputs: HashSet<String> = module_map
        .values()
        .flat_map(|m| m.interface.value.inputs.iter())
        .filter(|sw| sw.value.sensitive)
        .map(|sw| sw.value.name.value.clone())
        .collect();
    // M7: redact BOTH the bare input name and the resource-scoped dotted key
    // (e.g. `db.password`). The context holds both, and the dotted entry carried
    // the plaintext secret unredacted into the post-compile hook summary.
    let is_sensitive = |key: &str| -> bool {
        if sensitive_inputs.contains(key) {
            return true;
        }
        match key.rfind('.') {
            Some(idx) => sensitive_inputs.contains(&key[idx + 1..]),
            None => false,
        }
    };
    // Aggregate every resource's scoped context (union across all resources)
    // for the summary. Sensitive inputs are redacted by bare name AND by the
    // dotted `resource.input` suffix (M7).
    let variable_values: HashMap<String, String> = render_ctx_map
        .values()
        .flat_map(|ctx| ctx.all_values())
        .map(|(k, v)| {
            let val = if is_sensitive(k) {
                "[REDACTED]".to_string()
            } else {
                v.to_string()
            };
            (k.to_string(), val)
        })
        .collect();
    let modules_used: Vec<ModuleUsage> = resource_map
        .iter()
        .map(|(res_name, res)| ModuleUsage {
            resource_name: res_name.clone(),
            module_name: res.module_ref.value.clone(),
            // MetadataBlock has no version field in CE — None until EE adds it
            version: None,
        })
        .collect();
    let arms_selected: Vec<ArmSelection> = arm_map
        .iter()
        .map(|(res_name, arm)| ArmSelection {
            resource_name: res_name.clone(),
            arm_keys: arm.keys.iter().map(|k| k.value.clone()).collect(),
        })
        .collect();
    CompileSummary {
        modules_used,
        arms_selected,
        variable_values,
        template_path: template_path.to_string(),
        project: None, // CE always None; EE populates via --project flag
    }
}
