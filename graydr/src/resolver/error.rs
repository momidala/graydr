use crate::ast::span::Span;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("{span}: unresolved variable '${name}'")]
    UnresolvedVariable { span: Span, name: String },

    #[error("{span}: required input '{input}' of module '{module}' is not wired in template")]
    MissingRequiredInput {
        span: Span,
        module: String,
        input: String,
    },

    #[error("{span}: module '{module}' has no input named '{input}'")]
    UnknownInput {
        span: Span,
        module: String,
        input: String,
    },

    #[error("{span}: validation rule '{rule}' failed: {message}")]
    ValidationFailed {
        span: Span,
        rule: String,
        message: String,
    },

    #[error("{span}: invalid condition expression in rule '{rule}': {reason}")]
    InvalidCondition {
        span: Span,
        rule: String,
        reason: String,
    },

    #[error("failed to load properties file '{path}': {reason}")]
    PropertiesLoadError { path: String, reason: String },

    #[error("{span}: no matching arm for case on {variable_names:?} = {resolved_values:?}; tried arms: {tried_keys:?}")]
    NoMatchingArm {
        span: Span,
        variable_names: Vec<String>,
        resolved_values: Vec<String>,
        tried_keys: Vec<Vec<String>>,
    },

    #[error("{span}: circular dependency detected; cycle members: {members:?}")]
    CircularDependency { span: Span, members: Vec<String> },

    #[error("{span}: resource '{resource}' has unknown dependency '{unknown}' in depends_on")]
    UnknownDependency {
        span: Span,
        resource: String,
        unknown: String,
    },

    #[error("{span}: resource '{resource}' cannot depend on itself")]
    SelfDependency { span: Span, resource: String },

    #[error("resource '{resource}' has no resolved {kind}; every resource must resolve a provider and region")]
    MissingProviderRegion { resource: String, kind: String },
}
