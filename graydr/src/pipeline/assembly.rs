//! Dependency-graph construction, topological sort, and provider/region
//! assembly grouping.
//!
//! Resources are fed into the graph in TEMPLATE DECLARATION ORDER so
//! compilation is deterministic (petgraph's toposort is deterministic for a
//! fixed graph; the only prior source of run-to-run reordering was random
//! node-insertion order). After explicit `depends_on` edges (and the implicit
//! output-wiring edges added by [`super::wiring`]) are in place, resources are
//! topologically ordered and grouped by resolved provider + physical region for
//! rendering.

use std::collections::HashMap;

use crate::ast::span::Span;
use crate::ast::template::{ResourceInstance, TemplateDefinition};
use crate::graph::{assemble_by_provider_region, AssemblyGroup, DependencyGraph};
use crate::resolver::context::ResolveContext;

use super::CompileError;

/// `(provider_map, region_map)`: resource name -> resolved provider/region value.
type ProviderRegionMaps = (HashMap<String, String>, HashMap<String, String>);

/// Build the [`DependencyGraph`] with nodes in template declaration order and
/// all explicit `depends_on` edges applied (Step 10).
pub(super) fn build_dependency_graph(
    template: &TemplateDefinition,
    resource_map: &HashMap<String, ResourceInstance>,
) -> Result<DependencyGraph, CompileError> {
    let resource_names: Vec<String> = template
        .resources
        .iter()
        .map(|sw| sw.value.name.value.clone())
        .collect();
    let mut graph = DependencyGraph::new(&resource_names);

    for (resource_name, resource) in resource_map {
        for dep_sw in &resource.depends_on {
            graph
                .add_explicit_edge(&dep_sw.value, resource_name, &dep_sw.span)
                .map_err(|source| CompileError::DependencyEdge {
                    resource: resource_name.clone(),
                    source: Box::new(source),
                })?;
        }
    }
    Ok(graph)
}

/// Topologically sort the dependency graph (Step 11).
pub(super) fn topo_order(graph: &DependencyGraph) -> Result<Vec<String>, CompileError> {
    graph
        .topo_order()
        .map_err(|source| CompileError::TopoOrder {
            source: Box::new(source),
        })
}

/// Resolve the `provider` and `region` value for each resource (Step 12).
///
/// Resolution goes through each resource's RENDER-TIME scoped context — the very
/// context `dispatch_case` selects arms with. This is not an optimization but a
/// correctness requirement: when grouping used a different precedence than
/// dispatch (binding-first here, CLI-first there), `-D provider=aws` against a
/// template whose resources bind `provider = "azure"` grouped the output as
/// Azure while dispatching the AWS arms, so CloudFormation was emitted under a
/// Bicep governance header at exit 0. Sharing one context makes the two agree by
/// construction.
///
/// A resource with no resolvable provider/region fails LOUDLY rather than
/// silently vanishing from the output during assembly grouping.
pub(super) fn resolve_provider_region_maps(
    resource_map: &HashMap<String, ResourceInstance>,
    render_ctx_map: &HashMap<String, ResolveContext>,
) -> Result<ProviderRegionMaps, CompileError> {
    let mut provider_map: HashMap<String, String> = HashMap::new();
    let mut region_map: HashMap<String, String> = HashMap::new();

    // Synthetic span for context lookups that have no source location.
    let zero_span = Span::synthetic();

    for resource_name in resource_map.keys() {
        let ctx = render_ctx_map.get(resource_name).ok_or_else(|| {
            CompileError::UnresolvableProvider {
                resource: resource_name.clone(),
            }
        })?;

        match ctx.resolve("provider", &zero_span) {
            Ok(val) => {
                provider_map.insert(resource_name.clone(), val.to_string());
            }
            Err(_) => {
                return Err(CompileError::UnresolvableProvider {
                    resource: resource_name.clone(),
                });
            }
        }
        match ctx.resolve("region", &zero_span) {
            Ok(val) => {
                region_map.insert(resource_name.clone(), val.to_string());
            }
            Err(_) => {
                return Err(CompileError::UnresolvableRegion {
                    resource: resource_name.clone(),
                });
            }
        }
    }

    Ok((provider_map, region_map))
}

/// Group resources by provider + physical region, ordered topologically
/// (Step 14).
pub(super) fn group_resources(
    topo: &[String],
    provider_map: &HashMap<String, String>,
    region_map: &HashMap<String, String>,
    region_mapping: &HashMap<String, String>,
) -> Result<Vec<AssemblyGroup>, CompileError> {
    assemble_by_provider_region(topo, provider_map, region_map, region_mapping).map_err(|source| {
        CompileError::Grouping {
            source: Box::new(source),
        }
    })
}
