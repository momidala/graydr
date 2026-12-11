//! Typed error kinds produced by the compile pipeline.
//!
//! Replaces the former `pub type CompileError = anyhow::Error;` alias so callers
//! can match on the failure kind. The `#[error(...)]` messages and `#[source]`
//! chains are chosen to reproduce EXACTLY the user-facing text the CLI presented
//! when the pipeline used `anyhow::Context`/`bail!`: `run_compile` propagates
//! these via `?` into an `anyhow::Error`, and `main` prints the error plus its
//! source chain, matching the previous "context → caused by" output byte for byte.

use thiserror::Error;

use crate::codegen::AssembleError;
use crate::resolver::error::ResolveError;

/// A failure raised while running the compile pipeline.
#[derive(Debug, Error)]
pub enum CompileError {
    /// Case dispatch failed for a resource (unresolved case variable, no
    /// matching arm, …). Wraps the underlying [`ResolveError`].
    ///
    /// `source` is boxed (clippy::result_large_err): `ResolveError` has large
    /// variants (e.g. `Vec<String>` fields), and boxing here keeps `Result<_,
    /// CompileError>` small without touching the public shape of `ResolveError`
    /// itself, which several tests match on directly.
    #[error("dispatching case for resource {resource}")]
    Dispatch {
        resource: String,
        #[source]
        source: Box<ResolveError>,
    },

    /// An explicit `depends_on` edge could not be added (unknown/self dependency).
    #[error("adding dependency edge for resource {resource}")]
    DependencyEdge {
        resource: String,
        #[source]
        source: Box<ResolveError>,
    },

    /// The dependency graph could not be topologically ordered (cycle).
    #[error("resolving topological order")]
    TopoOrder {
        #[source]
        source: Box<ResolveError>,
    },

    /// Resources could not be grouped by provider and region.
    #[error("grouping resources by provider and region")]
    Grouping {
        #[source]
        source: Box<ResolveError>,
    },

    /// Codegen/assembly failed for a provider+region group.
    #[error("assembling output for provider={provider} region={region}")]
    Assembly {
        provider: String,
        region: String,
        #[source]
        source: Box<AssembleError>,
    },

    /// A resource has no resolvable `provider` binding.
    #[error("resource '{resource}' has no resolvable 'provider' — bind it in the resource inputs, a properties file, or a -D flag")]
    UnresolvableProvider { resource: String },

    /// A resource has no resolvable `region` binding.
    #[error("resource '{resource}' has no resolvable 'region' — bind it in the resource inputs, a properties file, or a -D flag")]
    UnresolvableRegion { resource: String },

    /// Two resources in the template share the same name. Detected by the CLI
    /// adapter while building the resource/module maps.
    #[error("duplicate resource name \"{resource}\" in template — resource names must be unique")]
    DuplicateResource { resource: String },

    /// The template's resources resolve to more than one provider+region, but a
    /// compile emits ONE artifact in ONE dialect.
    ///
    /// Concatenating the groups is never valid: two CloudFormation groups give a
    /// document with two top-level `Resources:` keys (a parser keeps only the
    /// last), and two different providers give CloudFormation YAML spliced onto
    /// Bicep. Both used to exit 0.
    #[error(
        "template resolves to {} assembly groups ({}), but one compile emits one \
         artifact in one dialect.\n\
         Compile once per target — narrow with `-D provider=…` / `-D region=…`, or \
         split the template.",
        .groups.len(),
        .groups.join(", ")
    )]
    MultipleAssemblyGroups { groups: Vec<String> },

    /// A `$variable` in a template binding did not resolve.
    ///
    /// Previously the binding was dropped, so the module's own `default` stood
    /// in for the value the user explicitly asked for and the compile succeeded
    /// with the wrong value.
    #[error(
        "{span}: resource '{resource}' input '{input}' references '${variable}', \
         which has no value.\n\
         Supply it in a properties file or with `-D {variable}=…`, or check the spelling."
    )]
    UnresolvableBinding {
        span: crate::ast::span::Span,
        resource: String,
        input: String,
        variable: String,
    },

    /// A resource consumes its own output.
    ///
    /// Reported here by name. Left to the graph this became a self-loop, whose
    /// single-node strongly-connected component the cycle reporter filtered
    /// out — producing `circular dependency detected; cycle members: []` with
    /// nothing identifying the resource at fault.
    #[error(
        "resource '{resource}' references its own output — a resource cannot depend on itself"
    )]
    SelfOutputReference { resource: String },

    /// A template `outputs {}` entry references an output the dispatched arm
    /// never maps, so it would be emitted as literal `${…}` text.
    #[error(
        "template output '{output}' references an output of resource '{resource}' that \
         its dispatched arm does not map for provider '{provider}' — it would be emitted \
         unresolved as `{value}`.\n\
         Check the spelling, or confirm the module maps that output for this provider."
    )]
    DanglingTemplateOutput {
        output: String,
        resource: String,
        provider: String,
        value: String,
    },

    /// A template output would carry the value of a `sensitive` input.
    #[error(
        "{span}: template output '{output}' would expose the value of resource \
         '{producer}' input '{input}', which its module declares `sensitive = true`.\n\
         An outputs section is readable far more widely than the template itself — a \
         CloudFormation `Outputs:` value is visible to anyone who can call \
         DescribeStacks. Remove the output, or reference a secret-manager address \
         instead of the secret."
    )]
    SensitiveValueInOutput {
        span: crate::ast::span::Span,
        output: String,
        producer: String,
        input: String,
    },

    /// A resource name is outside the grammar every target dialect can accept.
    #[error("{span}: invalid resource name \"{name}\" — {reason}")]
    InvalidResourceName {
        span: crate::ast::span::Span,
        name: String,
        reason: String,
    },

    /// A `${producer.output}` reference names a declared resource but resolves
    /// to nothing.
    ///
    /// Emitted verbatim (the old behavior) this reached the deployed IaC as the
    /// literal text `${net.vcp_id}` at exit 0. References that do NOT name a
    /// declared resource are still passed through untouched — those are
    /// IaC-native interpolations like `${var.region}`.
    /// Boxed (clippy::result_large_err): five strings plus a span make this the
    /// widest variant, and every `Result<_, CompileError>` in the pipeline would
    /// pay for it.
    #[error("{0}")]
    DanglingOutputRef(Box<DanglingOutputRef>),
}

/// Detail for [`CompileError::DanglingOutputRef`].
#[derive(Debug, Error)]
#[error(
    "{span}: resource '{consumer}' input '{input}' references '{reference}', but \
     resource '{producer}' has no output named '{output}' for this provider.\n\
     Check the spelling, or confirm the module's dispatched arm maps that output."
)]
pub struct DanglingOutputRef {
    pub span: crate::ast::span::Span,
    pub consumer: String,
    pub input: String,
    pub reference: String,
    pub producer: String,
    pub output: String,
}
