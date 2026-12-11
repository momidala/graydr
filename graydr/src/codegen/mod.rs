use crate::ast::module::{CaseArm, MetadataBlock, ModuleDefinition, ValidationSeverity};
use crate::ast::span::Span;
use crate::ast::template::ResourceInstance;
use crate::graph::AssemblyGroup;
use crate::hooks::RegistryBackend;
use crate::resolver::context::ResolveContext;
use crate::resolver::error::ResolveError;
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use thiserror::Error;

/// Errors that can occur during code generation / rendering.
#[derive(Debug, Error)]
pub enum CodegenError {
    #[error("{span}: unresolved variable during rendering: {reason}")]
    UnresolvedVariable { span: Span, reason: String },
    #[error("{span}: Tera render error: {reason}")]
    TeraRender { span: Span, reason: String },
    #[error(
        "{span}: `{function}()` is not available in graydr code blocks — \
         module code is compiled, not executed, and may come from an untrusted registry"
    )]
    ForbiddenTeraFunction { span: Span, function: String },
    /// A resolved value would alter the structure of the emitted document.
    #[error(
        "{span}: the value of `${variable}` cannot be substituted safely: {reason}.\n\
         Supply a value without it, or quote the interpolation in the module so the \
         value lands inside a string."
    )]
    UnsafeSubstitution {
        span: Span,
        variable: String,
        reason: String,
    },
    /// A code block rendered to more output than any real artifact needs.
    #[error(
        "{span}: code block rendered to {bytes} bytes, over the {limit}-byte limit — \
         check for an unbounded loop in the module's template expressions"
    )]
    RenderedOutputTooLarge {
        span: Span,
        bytes: usize,
        limit: usize,
    },
    /// A `range()` call asked for more items than [`MAX_RANGE_SPAN`].
    #[error(
        "{span}: range() asked for {requested} items, over the limit of {limit} — \
         a code block is compiled into an artifact, not used to generate bulk data"
    )]
    RangeTooLarge {
        span: Span,
        requested: i64,
        limit: i64,
    },
    /// Nested `range()` calls together exceeded [`MAX_TOTAL_RANGE_ITEMS`].
    #[error(
        "{span}: template loops produced more than {limit} total iterations — \
         nested `range()` calls multiply"
    )]
    RangeBudgetExhausted { span: Span, limit: usize },
}

/// Severity of a validation issue produced by the pipeline.
#[derive(Debug, Clone, PartialEq)]
pub enum IssueKind {
    Error,
    Warning,
    Info,
}

/// A single issue emitted by the validation pipeline or code-generation step.
#[derive(Debug, Clone)]
pub struct ValidationIssue {
    pub span: Span,
    pub message: String,
    pub severity: IssueKind,
}

// ─── private helpers ──────────────────────────────────────────────────────────

fn severity_to_kind(s: &ValidationSeverity) -> IssueKind {
    match s {
        ValidationSeverity::Error => IssueKind::Error,
        ValidationSeverity::Warning => IssueKind::Warning,
        ValidationSeverity::Info => IssueKind::Info,
    }
}

fn resolve_error_to_issue(e: ResolveError, kind: IssueKind) -> ValidationIssue {
    let span = match &e {
        ResolveError::UnresolvedVariable { span, .. } => span.clone(),
        ResolveError::MissingRequiredInput { span, .. } => span.clone(),
        ResolveError::UnknownInput { span, .. } => span.clone(),
        _ => Span::synthetic(),
    };
    ValidationIssue {
        span,
        message: e.to_string(),
        severity: kind,
    }
}

// ─── public API ───────────────────────────────────────────────────────────────

/// Perform variable substitution and Tera rendering on an arbitrary code string,
/// using the variable declarations from `arm` for resolution.
///
/// This is the core rendering logic shared by both `render_code_block` (which
/// uses `arm.code.value`) and the fragment-expanded path in `assemble_output`
/// (which may provide a different code string after `expand_includes`).
fn render_raw_code(
    code: &str,
    arm: &CaseArm,
    ctx: &ResolveContext,
) -> Result<String, CodegenError> {
    // Order of operations matters for correctness and security:
    //
    //   1. Run Tera on the RAW author code FIRST. Any author-written `{{ }}`
    //      expression is evaluated here, against an empty context. Because no
    //      `$variable` values have been substituted yet, a variable VALUE that
    //      happens to contain Tera syntax (e.g. `{{ get_env("SECRET") }}`) can
    //      never be interpreted by Tera — it is injected only in step 2.
    //   2. Substitute `$variable` references into the Tera output in a SINGLE
    //      left-to-right pass, so an already-substituted value is never rescanned
    //      (e.g. `bucket = "logs-$env"` cannot re-trigger on a later `$` inside
    //      the inserted value). Scanning the (possibly fragment-expanded) code
    //      directly — rather than a pre-scanned variable list — also ensures that
    //      `$variable` references originating in an included fragment are resolved.
    let tera_out = render_tera(code, &arm.code.span)?;
    substitute_variables(&tera_out, ctx, &arm.code.span)
}

/// Private-use sentinels used to shield author-escaped literal braces from Tera.
const ESCAPED_OPEN: &str = "\u{E000}\u{E001}";
const ESCAPED_CLOSE: &str = "\u{E002}\u{E003}";

/// Tera builtins that author code may not call.
///
/// `get_env` reads the compiling user's environment — a module fetched from the
/// registry could exfiltrate credentials into the emitted IaC. `now` and
/// `get_random` are non-deterministic: a compiler whose regression guard is 33
/// byte-identical fixtures cannot allow author code to produce a different
/// output on every run.
///
/// Everything else Tera exposes (filters, testers, `range`, `throw`, control
/// flow) is pure and stays available.
const FORBIDDEN_TERA_FUNCTIONS: &[&str] = &["get_env", "now", "get_random"];

/// Largest output a single code block may render to.
///
/// Tera loops are unbounded, so ~10 lines of author code using nested `range`
/// rendered 15.5 MB across 1.2 M lines in under two seconds. Neither the loop
/// count nor the output size was capped anywhere.
const MAX_RENDERED_BYTES: usize = 4 * 1024 * 1024;

/// Largest span a single `range()` call may produce.
const MAX_RANGE_SPAN: i64 = 10_000;

/// Total items all `range()` calls in ONE render may produce.
///
/// The per-call span limit does not bound nested loops, and
/// [`MAX_RENDERED_BYTES`] cannot either: it is checked after `render_str`
/// RETURNS, so the work has already been done — two nested `range(end=9000)`
/// burned 13s and 100MB before the cap could fire, and three did not finish.
/// A cumulative budget bounds the work itself, because an inner range is
/// re-invoked once per outer iteration and trips the counter almost
/// immediately.
const MAX_TOTAL_RANGE_ITEMS: usize = 100_000;

/// A refusal recorded by a stubbed Tera function during rendering.
enum TeraRefusal {
    /// An entry of [`FORBIDDEN_TERA_FUNCTIONS`] was called.
    Forbidden(String),
    /// `range()` was asked for more than [`MAX_RANGE_SPAN`] items.
    RangeTooLarge(i64),
    /// Cumulative `range()` items exceeded [`MAX_TOTAL_RANGE_ITEMS`].
    RangeBudgetExhausted,
}

/// Evaluate author-written Tera expressions in `code` against an empty context.
///
/// Three safety properties:
/// - Literal `{{` / `}}` can be emitted by escaping them as `\{\{` / `\}\}` in the
///   author code; the escape is shielded from Tera and restored afterwards.
/// - If Tera fails to parse `code` (for example, legitimate IaC that contains a
///   literal `{{` which is not a valid Tera expression), the code is passed through
///   unchanged rather than aborting the whole compile — so such IaC survives.
/// - Calling any [`FORBIDDEN_TERA_FUNCTIONS`] entry is a hard error. Each is
///   re-registered with a stub that records the attempt, so the call is caught
///   even though a Tera failure would otherwise fall through to the
///   pass-through branch above — a silent literal `{{ get_env(…) }}` in the
///   output would hide the attempt rather than report it.
fn render_tera(code: &str, span: &Span) -> Result<String, CodegenError> {
    use std::sync::{Arc, Mutex};

    let escaped = code
        .replace(r"\{\{", ESCAPED_OPEN)
        .replace(r"\}\}", ESCAPED_CLOSE);

    // A refusal recorded here must fail the compile even though `render_str`'s
    // error is otherwise swallowed: the fallback below deliberately passes
    // unparseable input through verbatim (legitimate IaC contains literal
    // `{{`), which would turn a refusal into raw template text in the output
    // instead of an error.
    let refusal: Arc<Mutex<Option<TeraRefusal>>> = Arc::new(Mutex::new(None));

    let mut tera = tera::Tera::default();
    for name in FORBIDDEN_TERA_FUNCTIONS {
        let refusal = Arc::clone(&refusal);
        let name = *name;
        tera.register_function(
            name,
            move |_args: &HashMap<String, tera::Value>| -> tera::Result<tera::Value> {
                let mut slot = refusal.lock().expect("tera refusal slot poisoned");
                if slot.is_none() {
                    *slot = Some(TeraRefusal::Forbidden(name.to_string()));
                }
                Err(tera::Error::msg(format!(
                    "`{}()` is not available in graydr code blocks",
                    name
                )))
            },
        );
    }

    // `range` is Tera's only iteration source, so bounding its span bounds the
    // straightforward amplification. Registered over the builtin, which is
    // otherwise unlimited.
    {
        let refusal = Arc::clone(&refusal);
        let spent = Arc::new(Mutex::new(0usize));
        tera.register_function(
            "range",
            move |args: &HashMap<String, tera::Value>| -> tera::Result<tera::Value> {
                let get = |k: &str, d: i64| args.get(k).and_then(|v| v.as_i64()).unwrap_or(d);
                let (start, end, step) = (get("start", 0), get("end", 0), get("step_by", 1).max(1));
                let span = end.saturating_sub(start);
                {
                    let mut used = spent.lock().expect("range budget poisoned");
                    *used = used.saturating_add(span.max(0) as usize);
                    if *used > MAX_TOTAL_RANGE_ITEMS {
                        let mut slot = refusal.lock().expect("tera refusal slot poisoned");
                        if slot.is_none() {
                            *slot = Some(TeraRefusal::RangeBudgetExhausted);
                        }
                        return Err(tera::Error::msg("range() budget exhausted"));
                    }
                }
                if span > MAX_RANGE_SPAN {
                    let mut slot = refusal.lock().expect("tera refusal slot poisoned");
                    if slot.is_none() {
                        *slot = Some(TeraRefusal::RangeTooLarge(span));
                    }
                    return Err(tera::Error::msg(format!(
                        "range() span of {span} exceeds the limit of {MAX_RANGE_SPAN}"
                    )));
                }
                Ok(tera::Value::Array(
                    (start..end)
                        .step_by(step as usize)
                        .map(tera::Value::from)
                        .collect(),
                ))
            },
        );
    }

    let rendered = match tera.render_str(&escaped, &tera::Context::new()) {
        Ok(s) => s,
        // Not valid Tera — treat the braces as literal text (they survive verbatim).
        Err(_) => escaped,
    };

    if rendered.len() > MAX_RENDERED_BYTES {
        return Err(CodegenError::RenderedOutputTooLarge {
            span: span.clone(),
            bytes: rendered.len(),
            limit: MAX_RENDERED_BYTES,
        });
    }

    // Checked after rendering, not from the error chain: a forbidden call inside
    // a `{% if %}` branch Tera never took is not an attempt, and one that did run
    // must fail the compile whether or not Tera surfaced it as an error.
    let taken = refusal.lock().expect("tera refusal slot poisoned").take();
    match taken {
        Some(TeraRefusal::Forbidden(function)) => {
            return Err(CodegenError::ForbiddenTeraFunction {
                span: span.clone(),
                function,
            });
        }
        Some(TeraRefusal::RangeTooLarge(span_len)) => {
            return Err(CodegenError::RangeTooLarge {
                span: span.clone(),
                requested: span_len,
                limit: MAX_RANGE_SPAN,
            });
        }
        Some(TeraRefusal::RangeBudgetExhausted) => {
            return Err(CodegenError::RangeBudgetExhausted {
                span: span.clone(),
                limit: MAX_TOTAL_RANGE_ITEMS,
            });
        }
        None => {}
    }

    Ok(rendered
        .replace(ESCAPED_OPEN, "{{")
        .replace(ESCAPED_CLOSE, "}}"))
}

/// The quote character enclosing byte offset `pos`, if any.
///
/// Scans only `pos`'s own line, tracking backslash escapes. Both `"` and `'`
/// are tracked regardless of dialect: inside a YAML double-quoted scalar a `'`
/// is ordinary text and vice versa, which falls out of tracking whichever
/// opened first.
///
/// A quote only OPENS a string at a scalar position — start of line, or after
/// one of `:,[{(=-`. Treating every apostrophe as a delimiter desynchronized
/// the scan for the rest of the line: in `Tags: [{Key: Bob's, Value: "$name"}]`
/// the apostrophe in `Bob's` opened a phantom `'` context, so the guard believed
/// `$name` sat inside single quotes and allowed a value containing `"` — which
/// closed the real double-quoted string and injected a sibling key.
///
/// This matches how the emitted dialects actually lex: in YAML a quote is only
/// a delimiter at the start of a scalar, and in Bicep and HCL only after an
/// operator or opening bracket. Mid-word it is literal text.
fn enclosing_quote(code: &str, pos: usize) -> Option<char> {
    let line_start = code[..pos].rfind('\n').map_or(0, |i| i + 1);
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut prev_significant: Option<char> = None;

    for c in code[line_start..pos].chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match in_quote {
            Some(q) => {
                if c == '\\' {
                    escaped = true;
                } else if c == q {
                    in_quote = None;
                    prev_significant = Some(c);
                }
            }
            None => {
                if (c == '"' || c == '\'')
                    && matches!(
                        prev_significant,
                        None | Some(':' | ',' | '[' | '{' | '(' | '=' | '-')
                    )
                {
                    in_quote = Some(c);
                } else if !c.is_whitespace() {
                    prev_significant = Some(c);
                }
            }
        }
    }
    in_quote
}

/// Reject a resolved value that would change the STRUCTURE of the emitted
/// document rather than supply a value in it.
///
/// graydr substitution is deliberately textual: a wired `${producer.output}`
/// arrives here as provider IaC (`[!Ref NetSubnetA, !Ref NetSubnetB]`,
/// `${google_compute_network.Net.id}`) and must paste through untouched. So
/// structural characters cannot be rejected wholesale — only the two cases
/// where a value escapes its own slot:
///
/// * A newline. Every emitted dialect is line-oriented, so a value carrying one
///   can open a new key, resource, or block. This was not cosmetic: a value of
///   `"x\n  AdminRole:\n    Type: AWS::IAM::Role\n..."` injected a complete,
///   valid IAM role into the compiled template at exit 0. No legitimate value —
///   including every wired output the reference modules produce — spans lines.
/// * The quote character that encloses the substitution point, which would
///   terminate the string early and leave the remainder as syntax.
///
/// Values that merely MISPARSE in an unquoted YAML slot (`Prod: Primary #1`,
/// `yes`, `0755`) are not caught here. Doing that correctly needs to know
/// whether a value is user data or compiler-generated IaC, and the resolve
/// context is a flat string map with no provenance — the typed-scope refactor
/// tracked in docs/known-issues.md. Authors quote the interpolation in the
/// module to make such values safe.
fn check_substitution_safety(
    name: &str,
    value: &str,
    quote: Option<char>,
    span: &Span,
) -> Result<(), CodegenError> {
    if let Some(idx) = value.find(['\n', '\r']) {
        return Err(CodegenError::UnsafeSubstitution {
            span: span.clone(),
            variable: name.to_string(),
            reason: format!(
                "the value contains a line break at byte {idx}, which would add \
                 structure to the emitted document rather than a value in it"
            ),
        });
    }

    if let Some(q) = quote {
        if value.contains(q) {
            return Err(CodegenError::UnsafeSubstitution {
                span: span.clone(),
                variable: name.to_string(),
                reason: format!(
                    "the value contains {q:?}, which would close the string it is \
                     substituted into and leave the rest as syntax"
                ),
            });
        }
        // Inside a string, brackets are ordinary characters.
        return Ok(());
    }

    // Unquoted, a value with UNBALANCED brackets escapes its slot without ever
    // needing a newline: in flow-style YAML, `Tags: [{Key: env, Value: $name}]`
    // with a value of `x}, {Key: Owner, Value: attacker` closes the mapping and
    // opens a sibling. The same shape works in JSON, HCL inline objects, and
    // single-line Bicep.
    //
    // Balance, not presence, is the test — a wired `${producer.output}` is
    // provider IaC and legitimately arrives as `[!Ref NetSubnetA, !Ref NetSubnetB]`,
    // which is balanced and must paste through untouched.
    if let Some(reason) = unbalanced_brackets(value) {
        return Err(CodegenError::UnsafeSubstitution {
            span: span.clone(),
            variable: name.to_string(),
            reason,
        });
    }

    Ok(())
}

/// Describe the first bracket imbalance in `value`, if any.
///
/// Only `{}`/`[]` are considered: those delimit flow-style collections in every
/// dialect graydr emits. Parentheses are left alone because they appear
/// unbalanced in legitimate prose values.
fn unbalanced_brackets(value: &str) -> Option<String> {
    let mut stack: Vec<char> = Vec::new();
    for c in value.chars() {
        match c {
            '{' | '[' => stack.push(c),
            '}' | ']' => {
                let expected = if c == '}' { '{' } else { '[' };
                match stack.pop() {
                    Some(open) if open == expected => {}
                    _ => {
                        return Some(format!(
                            "the value contains an unmatched {c:?}, which would close a \
                             collection it did not open and leave the rest as syntax"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    stack.pop().map(|open| {
        format!(
            "the value contains an unclosed {open:?}, which would swallow the syntax \
             that follows it"
        )
    })
}

/// Substitute `$variable` / `$group.field` references in `code` with their resolved
/// values in a single pass. `${...}` IaC-native interpolation is left untouched.
///
/// Every `$identifier` found (that is not part of a `${...}` sequence) must resolve,
/// or a [`CodegenError::UnresolvedVariable`] is returned — matching the language
/// spec's "missing = fail" rule. Each resolved value is additionally checked by
/// [`check_substitution_safety`] before it is pasted in.
fn substitute_variables(
    code: &str,
    ctx: &ResolveContext,
    span: &Span,
) -> Result<String, CodegenError> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\$([a-zA-Z_][a-zA-Z0-9_]*(?:\.[a-zA-Z_][a-zA-Z0-9_]*)*)").unwrap()
    });

    let bytes = code.as_bytes();
    let mut out = String::with_capacity(code.len());
    let mut last_end = 0;

    for cap in re.captures_iter(code) {
        let full = cap.get(0).unwrap();
        let name = cap.get(1).unwrap().as_str();

        // Post-filter: a `$name{` sequence is IaC-native (`${...}`) — leave verbatim.
        if bytes.get(full.end()) == Some(&b'{') {
            continue;
        }

        let value = ctx
            .resolve(name, span)
            .map_err(|e| CodegenError::UnresolvedVariable {
                span: span.clone(),
                reason: e.to_string(),
            })?;

        check_substitution_safety(name, value, enclosing_quote(code, full.start()), span)?;

        out.push_str(&code[last_end..full.start()]);
        out.push_str(value);
        last_end = full.end();
    }
    out.push_str(&code[last_end..]);
    Ok(out)
}

/// Lenient `$variable` substitution for an output-mapping value being emitted
/// as a template-level output. An output mapping may embed the producer's own
/// input references (e.g. the kubernetes module's
/// `kubeconfig_command = "aws eks update-kubeconfig --region $region --name $name"`);
/// on the consumer-wiring path those resolve during the consumer's render pass,
/// but a template output has no render pass — so resolve them here against the
/// PRODUCER's scoped context. Unresolvable references are kept verbatim rather
/// than failing the compile (the surrounding gates flag leftover `$` tokens).
pub fn substitute_output_value(value: &str, ctx: &ResolveContext) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\$([a-zA-Z_][a-zA-Z0-9_]*(?:\.[a-zA-Z_][a-zA-Z0-9_]*)*)").unwrap()
    });
    let span = Span::synthetic();
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut last_end = 0;
    for cap in re.captures_iter(value) {
        let full = cap.get(0).unwrap();
        let name = cap.get(1).unwrap().as_str();
        // `$name{` is the start of IaC-native `${...}` — leave verbatim.
        if bytes.get(full.end()) == Some(&b'{') {
            continue;
        }
        if let Ok(resolved) = ctx.resolve(name, &span) {
            out.push_str(&value[last_end..full.start()]);
            out.push_str(resolved);
            last_end = full.end();
        }
    }
    out.push_str(&value[last_end..]);
    out
}

/// Render the code template for one case arm, substituting `$variable_name`
/// references via `ctx` before handing the result to Tera.
///
/// IaC `${...}` interpolation sequences are left untouched.
pub fn render_code_block(arm: &CaseArm, ctx: &ResolveContext) -> Result<String, CodegenError> {
    render_raw_code(&arm.code.value, arm, ctx)
}

/// Run the full validation pipeline for a module + resource pair.
///
/// Collects ALL validation issues (does not fail-fast). Returns every
/// issue found, including semantic errors from input binding checks and
/// rule evaluation failures.
pub fn run_validation_pipeline(
    module: &ModuleDefinition,
    resource: &ResourceInstance,
    ctx: &ResolveContext,
) -> Vec<ValidationIssue> {
    use crate::resolver::validate::{
        evaluate_validation_rule, validate_module_inputs, RuleOutcome,
    };

    let mut issues: Vec<ValidationIssue> = Vec::new();

    // Stage 1: built-in semantic validation (collect all, never ?)
    for err in validate_module_inputs(resource, module) {
        issues.push(resolve_error_to_issue(err, IssueKind::Error));
    }

    // Stage 2: custom module validation rules
    for rule_sw in &module.validation.value.rules {
        match evaluate_validation_rule(&rule_sw.value, ctx) {
            RuleOutcome::Passed => {}
            RuleOutcome::Failed { message, severity } => {
                issues.push(ValidationIssue {
                    span: rule_sw.value.span.clone(),
                    message,
                    severity: severity_to_kind(&severity),
                });
            }
            RuleOutcome::EvalError { reason } => {
                issues.push(ValidationIssue {
                    span: rule_sw.value.span.clone(),
                    message: format!("validation rule eval error: {}", reason),
                    severity: IssueKind::Error,
                });
            }
        }
    }

    issues
}

/// Return the line-comment prefix used by the target provider's IaC dialect.
///
/// Bicep (azure) uses `//`; Terraform (gcp) and CloudFormation-YAML (aws)
/// both use `#`. Unrecognized providers default to `#` (the more common
/// convention among current targets) rather than panicking, so a future
/// target added without updating this table still emits *some* comment
/// rather than failing compilation outright.
fn comment_prefix(provider: &str) -> &'static str {
    match provider.to_ascii_lowercase().as_str() {
        "azure" | "bicep" => "//",
        _ => "#",
    }
}

/// Merge repeated top-level `Resources:` headers into one.
///
/// A CloudFormation template has exactly one top-level `Resources:` mapping.
/// Each module's aws arm carries its own header so the module compiles to a
/// standalone deployable template; when several modules are assembled into one
/// output, the concatenation would repeat the header — YAML parsers keep only
/// the last mapping, silently dropping every earlier module's resources. Keep
/// the first header, drop the rest; the entries (already indented under it)
/// merge into a single section.
fn merge_cloudformation_resources(output: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_end();
        if CFN_SECTIONS.iter().any(|(header, _)| trimmed == *header) {
            if seen.contains(&trimmed) {
                continue;
            }
            seen.push(trimmed);
        }
        lines.push(line);
    }
    let mut merged = lines.join("\n");
    if output.ends_with('\n') {
        merged.push('\n');
    }
    merged
}

/// The top-level CloudFormation sections whose entries are named objects.
///
/// `Resources` and `Outputs` were the only two considered, which let a repeated
/// `Parameters:` / `Conditions:` / `Mappings:` section through.
const CFN_SECTIONS: &[(&str, &str)] = &[
    ("Resources:", "CloudFormation logical ID"),
    ("Outputs:", "CloudFormation output"),
    ("Parameters:", "CloudFormation parameter"),
    ("Conditions:", "CloudFormation condition"),
    ("Mappings:", "CloudFormation mapping"),
];

/// The entry-kind label for a top-level CFN section header line, if it is one.
fn cfn_section_kind(line: &str) -> Option<&'static str> {
    CFN_SECTIONS
        .iter()
        .find(|(header, _)| line.trim_end() == *header)
        .map(|(_, kind)| *kind)
}

/// Extract the identifiers a rendered block declares in `provider`'s dialect,
/// as `(kind, identifier)` pairs.
///
/// This is a line scan, deliberately at the same level as
/// [`merge_cloudformation_resources`] — the compiler assembles text, so the
/// duplicate check reads text. It is used only to REJECT collisions, so a miss
/// costs a defect we already had and a false positive would have to invent an
/// identifier that is not there.
fn emitted_identifiers(provider: &str, block: &str) -> Vec<(&'static str, String)> {
    static TF_RESOURCE: OnceLock<Regex> = OnceLock::new();
    static TF_SINGLE: OnceLock<Regex> = OnceLock::new();
    static BICEP_DECL: OnceLock<Regex> = OnceLock::new();

    let mut found = Vec::new();

    match provider.to_ascii_lowercase().as_str() {
        "aws" | "cloudformation" => {
            // Entries are the keys one level under a top-level section header.
            //
            // Every top-level CFN section is tracked, not just Resources and
            // Outputs: a module emitting `Parameters:` twice produced a document
            // with two top-level `Parameters:` keys, and since the merge below
            // only ever dropped a repeated `Resources:` header, the second
            // instance's resources were re-parented under the second
            // `Parameters:` block and then lost to last-key-wins — at exit 0.
            //
            // The entry indent is taken from the first entry seen rather than
            // assumed to be 2, since 4-space indentation under a section is
            // equally valid YAML and previously slipped past the check entirely.
            let mut section: Option<&'static str> = None;
            let mut entry_indent: Option<usize> = None;
            for line in block.lines() {
                if let Some(kind) = cfn_section_kind(line) {
                    section = Some(kind);
                    entry_indent = None;
                    continue;
                }
                // Any other column-0 content closes the current section.
                if !line.trim().is_empty() && !line.starts_with(char::is_whitespace) {
                    section = None;
                    entry_indent = None;
                    continue;
                }
                let Some(kind) = section else { continue };
                let trimmed = line.trim_end();
                if trimmed.trim().is_empty() {
                    continue;
                }
                let indent = trimmed.len() - trimmed.trim_start().len();
                let body = trimmed.trim_start();
                if body.starts_with('#') || body.starts_with('-') {
                    continue;
                }
                match entry_indent {
                    None => entry_indent = Some(indent),
                    Some(expected) if indent != expected => continue,
                    Some(_) => {}
                }
                if let Some(name) = body.strip_suffix(':') {
                    if !name.is_empty() && !name.contains(' ') {
                        found.push((kind, name.to_string()));
                    }
                }
            }
        }
        "gcp" | "terraform" => {
            let re = TF_RESOURCE.get_or_init(|| {
                Regex::new(r#"(?m)^(resource|data)\s+"([^"]+)"\s+"([^"]+)""#).unwrap()
            });
            for cap in re.captures_iter(block) {
                found.push((
                    "Terraform address",
                    format!("{}.{}.{}", &cap[1], &cap[2], &cap[3]),
                ));
            }
            let re = TF_SINGLE.get_or_init(|| {
                Regex::new(r#"(?m)^(output|variable|module|provider)\s+"([^"]+)""#).unwrap()
            });
            for cap in re.captures_iter(block) {
                found.push(("Terraform block", format!("{} {}", &cap[1], &cap[2])));
            }
        }
        "azure" | "bicep" => {
            let re = BICEP_DECL.get_or_init(|| {
                Regex::new(r"(?m)^(resource|module|output|param|var)\s+([A-Za-z_][A-Za-z0-9_]*)")
                    .unwrap()
            });
            for cap in re.captures_iter(block) {
                found.push(("Bicep symbolic name", format!("{} {}", &cap[1], &cap[2])));
            }
        }
        _ => {}
    }

    found
}

/// Reject any identifier emitted by more than one rendered block.
///
/// `blocks` is `(resource_name, rendered_code)` in render order.
fn check_identifier_collisions(
    provider: &str,
    blocks: &[(String, String)],
) -> Result<(), AssembleError> {
    // Insertion-ordered so the error is deterministic across runs.
    let mut seen: Vec<((&'static str, String), Vec<String>)> = Vec::new();

    for (resource_name, code) in blocks {
        for ident in emitted_identifiers(provider, code) {
            match seen.iter_mut().find(|(key, _)| *key == ident) {
                Some((_, owners)) => owners.push(resource_name.clone()),
                None => seen.push((ident, vec![resource_name.clone()])),
            }
        }
    }

    for ((kind, identifier), owners) in seen {
        if owners.len() < 2 {
            continue;
        }
        // A single resource can collide with ITSELF when a module declares more
        // than one `case` block and the composed arms emit the same object.
        let mut unique: Vec<&String> = Vec::new();
        for owner in &owners {
            if !unique.contains(&owner) {
                unique.push(owner);
            }
        }
        let emitters = match unique.as_slice() {
            [single] => format!(
                "resource '{}' {} times (its module composes several `case` blocks)",
                single,
                owners.len()
            ),
            many => many
                .iter()
                .map(|r| format!("resource '{r}'"))
                .collect::<Vec<_>>()
                .join(" and "),
        };
        return Err(AssembleError::DuplicateEmittedIdentifier {
            provider: provider.to_string(),
            kind,
            identifier,
            emitters,
        });
    }
    Ok(())
}

/// Render the template-level `outputs {}` block as a native outputs section
/// for `provider`'s target dialect. Values arrive already resolved (cross-
/// resource refs rewritten to provider addresses by the pipeline).
///
/// Returns an empty string when there is nothing to emit — including for an
/// unrecognized provider, where guessing a dialect would corrupt the output.
///
/// CloudFormation output logical IDs must be alphanumeric, so snake_case
/// template output names are converted to CamelCase (`vpc_id` → `VpcId`);
/// the original name is kept as a trailing comment.
pub fn render_template_outputs(provider: &str, outputs: &[(String, String)]) -> String {
    if outputs.is_empty() {
        return String::new();
    }
    let mut s = String::new();
    match provider.to_ascii_lowercase().as_str() {
        "aws" | "cloudformation" => {
            s.push_str("Outputs:\n");
            for (name, value) in outputs {
                let logical_id: String = name
                    .split(['_', '-'])
                    .filter(|part| !part.is_empty())
                    .map(|part| {
                        let mut chars = part.chars();
                        match chars.next() {
                            Some(first) => {
                                first.to_uppercase().collect::<String>() + chars.as_str()
                            }
                            None => String::new(),
                        }
                    })
                    .collect();
                s.push_str(&format!("  {logical_id}: # template output: {name}\n"));
                s.push_str(&format!("    Value: {value}\n"));
            }
        }
        "azure" | "bicep" => {
            for (name, value) in outputs {
                // Single-quoted Bicep string: a resolved `${...}` reference
                // renders as a live string interpolation, a literal stays a
                // literal.
                s.push_str(&format!("output {name} string = '{value}'\n"));
            }
        }
        "gcp" | "terraform" => {
            for (name, value) in outputs {
                s.push_str(&format!(
                    "output \"{name}\" {{\n  value = \"{value}\"\n}}\n"
                ));
            }
        }
        _ => {}
    }
    s
}

/// Format a governance comment block from the module's metadata, using the
/// comment syntax appropriate for `provider`'s target IaC dialect.
///
/// Returns `Some(String)` if at least one governance field is set;
/// `None` if no governance fields are present (no comment emitted).
pub fn format_governance_comment(meta: &MetadataBlock, provider: &str) -> Option<String> {
    let c = comment_prefix(provider);
    let mut lines: Vec<String> = Vec::new();
    if let Some(ref v) = meta.security_tier {
        lines.push(format!("{c} security_tier: {v}"));
    }
    if let Some(ref v) = meta.compliance_frameworks {
        lines.push(format!("{c} compliance_frameworks: {v}"));
    }
    if let Some(ref v) = meta.cost_tier {
        lines.push(format!("{c} cost_tier: {v}"));
    }
    if let Some(ref v) = meta.data_classification {
        lines.push(format!("{c} data_classification: {v}"));
    }
    if let Some(ref v) = meta.disaster_recovery_tier {
        lines.push(format!("{c} disaster_recovery_tier: {v}"));
    }
    if let Some(v) = meta.approval_required {
        lines.push(format!("{c} approval_required: {v}"));
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!(
            "{c} graydr governance metadata\n{}\n",
            lines.join("\n")
        ))
    }
}

/// The successful result of `assemble_output`.
#[derive(Debug)]
pub struct AssembleResult {
    /// Combined IaC output string (governance comment prepended if metadata present).
    pub output: String,
    /// Warnings and infos from the validation pipeline (errors are never present here —
    /// they abort rendering and are returned as `AssembleError::ValidationErrors`).
    pub issues: Vec<ValidationIssue>,
}

/// Render the issue list for `AssembleError::ValidationErrors` — without this
/// the CLI reports only "validation errors prevented rendering" and swallows
/// every actual diagnostic.
fn format_validation_issues(issues: &[ValidationIssue]) -> String {
    issues
        .iter()
        .map(|i| {
            format!(
                "  - {}:{}:{}: {}",
                i.span.file, i.span.start_line, i.span.start_col, i.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Error returned by `assemble_output`.
#[derive(Debug, Error)]
pub enum AssembleError {
    /// One or more `IssueKind::Error` issues — rendering was aborted.
    #[error("validation errors prevented rendering:\n{}", format_validation_issues(.0))]
    ValidationErrors(Vec<ValidationIssue>),
    // These two interpolate nothing: each wraps a `#[source]`, which the CLI's
    // error-chain printer already emits on the following line. Including `{0}`
    // as well printed the identical sentence twice (three times for a fragment
    // error, which nests another layer).
    /// A Tera or variable-substitution failure during rendering.
    #[error("render error")]
    RenderError(#[from] CodegenError),
    /// Fragment expansion failed (circular include, file not found, etc.).
    #[error("fragment expansion error")]
    FragmentExpansion(#[from] crate::fragment::FragmentError),
    /// An internal-consistency invariant was violated — a resource named in the
    /// assembly group is missing from the module/resource/arm maps. This indicates
    /// a pipeline bug (or a dropped resource) rather than a user error.
    #[error("internal consistency error: {0}")]
    InternalConsistency(String),
    /// Two rendered blocks emit the same identifier in the target dialect.
    ///
    /// Left unchecked this is silent data loss: a CloudFormation template with a
    /// repeated logical ID is a YAML mapping with a duplicate key, and a parser
    /// keeps only the last one — so an entire resource vanishes between compile
    /// and deploy, at exit 0.
    #[error(
        "{provider}: duplicate {kind} '{identifier}' emitted by {emitters}.\n\
         Each instance of a module must emit uniquely-named objects. Use the \
         `${{resource_id}}` token in the identifier position of the module's code \
         block (and in its `outputs` mappings) so every instance is distinct."
    )]
    DuplicateEmittedIdentifier {
        provider: String,
        kind: &'static str,
        identifier: String,
        emitters: String,
    },
}

/// Assemble the final IaC output for one `AssemblyGroup`.
///
/// # Pipeline
///
/// 1. Run `run_validation_pipeline` for every resource in topo order,
///    accumulating ALL issues across all resources.
/// 2. If any accumulated issue has `IssueKind::Error`, abort and return
///    `Err(AssembleError::ValidationErrors(...))` — rendering is skipped.
/// 3. For each resource, optionally run `expand_includes` on the arm's code
///    (when `include_path` is `Some`), then render via `render_raw_code`.
///    Registry-coordinate deferred includes are surfaced as `Warning` issues.
/// 4. Prepend a governance comment from the first resource's module metadata
///    (if any governance fields are set). Using the first module's metadata is
///    correct for the community tier: a single template typically uses one module;
///    multi-module templates surface metadata from the first resource's module.
/// 5. Return `Ok(AssembleResult)` with the combined output and non-error issues.
///
/// # Parameters
///
/// `include_path` — when `Some`, enables the fragment pre-pass: every `include`
/// directive in each arm's code is expanded before Tera rendering. Pass `None`
/// to skip the pre-pass (identical behaviour to Phase 5).
pub fn assemble_output(
    group: &AssemblyGroup,
    module_map: &HashMap<String, ModuleDefinition>,
    arm_map: &HashMap<String, CaseArm>,
    ctx_map: &HashMap<String, ResolveContext>,
    resource_map: &HashMap<String, ResourceInstance>,
    include_paths: &[PathBuf],
    registry: Option<&dyn RegistryBackend>,
) -> Result<AssembleResult, AssembleError> {
    // Look up a resource's SCOPED context. Each resource resolves its bare input
    // names against its OWN bindings/defaults (see `run_compile` Step 6-9.6), so
    // `$name` renders that resource's name — not a leaked global alias.
    let ctx_for = |resource_name: &str| -> Result<&ResolveContext, AssembleError> {
        ctx_map.get(resource_name).ok_or_else(|| {
            AssembleError::InternalConsistency(format!(
                "resource '{}' has no scoped resolve context",
                resource_name
            ))
        })
    };

    // ── Stage 1: validation across all resources (collect-all, no fail-fast) ──
    let mut all_issues: Vec<ValidationIssue> = Vec::new();

    for resource_name in &group.resources_in_order {
        let module = module_map.get(resource_name).ok_or_else(|| {
            AssembleError::InternalConsistency(format!(
                "resource '{}' is missing from the module map",
                resource_name
            ))
        })?;
        let resource = resource_map.get(resource_name).ok_or_else(|| {
            AssembleError::InternalConsistency(format!(
                "resource '{}' is missing from the resource map",
                resource_name
            ))
        })?;
        let issues = run_validation_pipeline(module, resource, ctx_for(resource_name)?);
        all_issues.extend(issues);
    }

    // ── Stage 2: abort if any Error-severity issue found ──────────────────────
    let has_errors = all_issues.iter().any(|i| i.severity == IssueKind::Error);
    if has_errors {
        let error_issues: Vec<ValidationIssue> = all_issues
            .into_iter()
            .filter(|i| i.severity == IssueKind::Error)
            .collect();
        return Err(AssembleError::ValidationErrors(error_issues));
    }

    // ── Stage 3: render each resource in topo order ───────────────────────────
    // Kept paired with the emitting resource name so Stage 3.5 can attribute a
    // collision to the resources that caused it.
    let mut rendered_blocks: Vec<(String, String)> = Vec::new();

    for resource_name in &group.resources_in_order {
        let arm = arm_map.get(resource_name).ok_or_else(|| {
            AssembleError::InternalConsistency(format!(
                "resource '{}' has no dispatched case arm",
                resource_name
            ))
        })?;
        {
            let code_to_render = if !include_paths.is_empty() {
                let source_file = arm.code.span.file.as_ref();
                let paths_ref: Vec<&Path> = include_paths.iter().map(|p| p.as_path()).collect();
                let (expanded, _source_map) = crate::fragment::expand_includes(
                    &arm.code.value,
                    source_file,
                    &paths_ref,
                    &mut Vec::new(),
                    registry,
                )?;

                expanded
            } else {
                arm.code.value.clone()
            };

            // Substitute the `${resource_name}` template token with this resource's
            // instance name, mirroring `resolve_output_mapping` (which does the same for
            // output-mapping values). This lets a module label its emitted resource by the
            // unique instance name (e.g. `resource "google_compute_network" "${resource_name}"`)
            // so that a cross-resource output reference built from `${resource_name}` points at
            // the ACTUAL emitted label. Left untouched by `substitute_variables` (which only
            // handles bare `$name`) and by Tera, so without this it would leak verbatim.
            // `${resource_id}` first: it is the dialect-safe identifier form
            // (CamelCased, alphanumeric) that CloudFormation logical IDs require,
            // since those may not contain the underscores a resource name may.
            let code_to_render = code_to_render
                .replace("${resource_id}", &crate::naming::resource_id(resource_name))
                .replace("${resource_name}", resource_name);

            let rendered = render_raw_code(&code_to_render, arm, ctx_for(resource_name)?)?;
            rendered_blocks.push((resource_name.clone(), rendered));
        }
    }

    // ── Stage 3.5: reject colliding identifiers ───────────────────────────────
    // Must run BEFORE the blocks are concatenated: once merged, a repeated
    // CloudFormation logical ID is just a duplicate YAML key that a parser
    // resolves by keeping the last, so the loss is invisible downstream.
    check_identifier_collisions(&group.provider, &rendered_blocks)?;

    // ── Stage 4: governance comment from first resource's module ──────────────
    let governance_comment = group
        .resources_in_order
        .first()
        .and_then(|name| module_map.get(name))
        .and_then(|module| format_governance_comment(&module.metadata.value, &group.provider));

    // ── Stage 5: combine output ───────────────────────────────────────────────
    let code_output = rendered_blocks
        .iter()
        .map(|(_, code)| code.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let code_output = match group.provider.to_ascii_lowercase().as_str() {
        "aws" | "cloudformation" => merge_cloudformation_resources(&code_output),
        _ => code_output,
    };
    let output = match governance_comment {
        Some(comment) => format!("{}{}", comment, code_output),
        None => code_output,
    };

    // non-error issues (warnings, infos) pass through to caller
    let non_error_issues: Vec<ValidationIssue> = all_issues
        .into_iter()
        .filter(|i| i.severity != IssueKind::Error)
        .collect();

    Ok(AssembleResult {
        output,
        issues: non_error_issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::common::Spanned;
    use crate::ast::module::{
        CaseArm, GenerateBlock, InterfaceBlock, MetadataBlock, ModuleDefinition, ValidationBlock,
        ValidationRule, ValidationSeverity,
    };
    use crate::ast::span::Span;
    use crate::ast::template::{InputBinding, ResourceInstance};
    use crate::resolver::context::ResolveContext;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn test_span() -> Span {
        Span {
            file: Arc::from("test.gmod"),
            start_line: 1,
            start_col: 1,
            end_line: 1,
            end_col: 10,
        }
    }

    fn spanned<T>(value: T) -> Spanned<T> {
        Spanned {
            value,
            span: test_span(),
        }
    }

    fn make_context(pairs: &[(&str, &str)]) -> ResolveContext {
        let mut cli_flags: HashMap<String, String> = HashMap::new();
        for (k, v) in pairs {
            cli_flags.insert(k.to_string(), v.to_string());
        }
        ResolveContext::build(HashMap::new(), HashMap::new(), HashMap::new(), cli_flags)
    }

    fn make_case_arm(code: &str, variable_names: &[&str]) -> CaseArm {
        use crate::ast::common::{SpannedVariable, Variable};
        let variables: Vec<SpannedVariable> = variable_names
            .iter()
            .map(|name| Spanned {
                value: Variable {
                    name: name.to_string(),
                },
                span: test_span(),
            })
            .collect();
        CaseArm {
            span: test_span(),
            keys: vec![spanned("aws".to_string())],
            code: spanned(code.to_string()),
            variables,
            outputs: vec![],
        }
    }

    fn make_module_with_rules(rules: Vec<Spanned<ValidationRule>>) -> ModuleDefinition {
        ModuleDefinition {
            span: test_span(),
            name: spanned("storage".to_string()),
            metadata: spanned(MetadataBlock {
                span: test_span(),
                ..Default::default()
            }),
            interface: spanned(InterfaceBlock {
                span: test_span(),
                inputs: vec![],
                outputs: vec![],
            }),
            validation: spanned(ValidationBlock {
                span: test_span(),
                rules,
            }),
            generate: spanned(GenerateBlock {
                span: test_span(),
                cases: vec![],
            }),
        }
    }

    fn make_resource(inputs: Vec<Spanned<InputBinding>>) -> ResourceInstance {
        ResourceInstance {
            span: test_span(),
            name: spanned("my_resource".to_string()),
            module_ref: spanned("storage".to_string()),
            inputs,
            depends_on: vec![],
        }
    }

    fn make_rule(
        condition: &str,
        message: &str,
        severity: ValidationSeverity,
    ) -> Spanned<ValidationRule> {
        spanned(ValidationRule {
            span: test_span(),
            condition: spanned(condition.to_string()),
            error_message: spanned(message.to_string()),
            severity,
        })
    }

    // COMP-07: IaC passthrough — `${var.region}` must survive rendering untouched.
    #[test]
    fn test_iac_interpolation_passthrough() {
        // Code contains a bare $bucket_name graydr var AND an IaC ${var.region} sequence.
        // After render_code_block: $bucket_name → "my-bucket"; ${var.region} untouched.
        let code = r#"resource "aws_s3_bucket" "$bucket_name" {
  region = "${var.region}"
}"#;
        let arm = make_case_arm(code, &["bucket_name"]);
        let ctx = make_context(&[("bucket_name", "my-bucket")]);
        let result = render_code_block(&arm, &ctx).expect("render must succeed");
        assert!(
            result.contains("my-bucket"),
            "bucket_name must be substituted — got: {result}"
        );
        assert!(
            result.contains("${var.region}"),
            "IaC ${{var.region}} must pass through untouched — got: {result}"
        );
        assert!(
            !result.contains("$bucket_name"),
            "$bucket_name must be fully replaced — got: {result}"
        );
    }

    // Task 3(a): a $var VALUE containing Tera syntax must NOT be evaluated — it must
    // appear literally in the output.
    //
    // Scope: this covers VALUES only (Tera runs before substitution, so an injected
    // value is never re-scanned). Author CODE calling a forbidden builtin is a
    // separate threat, covered by the `forbidden_tera_*` tests below.
    #[test]
    fn test_var_value_with_tera_syntax_not_evaluated() {
        let code = r#"aws_secret_key = "$secret""#;
        let arm = make_case_arm(code, &["secret"]);
        // The value itself contains a Tera function call. Single-quoted inside,
        // because the double-quoted spelling would ALSO be refused — by the
        // substitution guard, for breaking out of the enclosing `"` (see
        // `value_cannot_break_out_of_its_quotes`). Keeping this case quote-free
        // isolates what it is here to prove: Tera never runs on a value.
        let ctx = make_context(&[("secret", "{{ get_env(name='AWS_SECRET_ACCESS_KEY') }}")]);
        let result = render_code_block(&arm, &ctx).expect("render must succeed");
        assert!(
            result.contains("{{ get_env(name='AWS_SECRET_ACCESS_KEY') }}"),
            "Tera syntax inside a variable value must appear literally — got: {result}"
        );
    }

    // Author CODE calling `get_env` must be refused, not rendered and not passed
    // through as a literal. This is the registry supply-chain case: a third-party
    // .gmod reading the compiling user's environment into the emitted IaC.
    #[test]
    fn forbidden_tera_get_env_in_author_code_is_rejected() {
        std::env::set_var("GRAYDR_TEST_SECRET_VALUE", "super-secret");
        let code = r#"BucketName: {{ get_env(name="GRAYDR_TEST_SECRET_VALUE") }}"#;
        let arm = make_case_arm(code, &[]);
        let ctx = make_context(&[]);
        let err =
            render_code_block(&arm, &ctx).expect_err("get_env in author code must be a hard error");
        assert!(
            matches!(&err, CodegenError::ForbiddenTeraFunction { function, .. } if function == "get_env"),
            "expected ForbiddenTeraFunction(get_env), got: {err:?}"
        );
        assert!(
            !err.to_string().contains("super-secret"),
            "the error must not itself leak the environment value — got: {err}"
        );
        std::env::remove_var("GRAYDR_TEST_SECRET_VALUE");
    }

    // Non-determinism is refused for the same reason: the golden fixtures are a
    // byte-identical guard, and author code that varies per run defeats it.
    #[test]
    fn forbidden_tera_nondeterministic_functions_are_rejected() {
        for (call, expected) in [
            ("{{ now() }}", "now"),
            ("{{ get_random(end=100) }}", "get_random"),
        ] {
            let arm = make_case_arm(call, &[]);
            let ctx = make_context(&[]);
            let err = match render_code_block(&arm, &ctx) {
                Ok(out) => panic!("`{call}` must be a hard error, got output: {out}"),
                Err(e) => e,
            };
            assert!(
                matches!(&err, CodegenError::ForbiddenTeraFunction { function, .. } if function == expected),
                "expected ForbiddenTeraFunction({expected}) for `{call}`, got: {err:?}"
            );
        }
    }

    // The block must stay usable: pure Tera control flow and filters are NOT
    // forbidden, so restricting the builtins must not break legitimate authoring.
    #[test]
    fn pure_tera_control_flow_still_works() {
        let code = "{% for i in range(end=3) %}item{{ i }}\n{% endfor %}";
        let arm = make_case_arm(code, &[]);
        let ctx = make_context(&[]);
        let result = render_code_block(&arm, &ctx).expect("pure Tera must still render");
        assert!(
            result.contains("item0") && result.contains("item2"),
            "range/for must still work — got: {result}"
        );
    }

    // A value carrying a newline could add structure to the emitted document.
    // The concrete attack: an input value that appends a fully-formed IAM role
    // with an over-broad policy to a CloudFormation template, at exit 0.
    #[test]
    fn value_with_newline_cannot_inject_a_resource() {
        let code = "Resources:\n  Bucket:\n    Properties:\n      BucketName: $name";
        let arm = make_case_arm(code, &["name"]);
        let ctx = make_context(&[(
            "name",
            "legit\n  AdminRole:\n    Type: AWS::IAM::Role\n    Properties:\n      RoleName: pwned",
        )]);
        let err = match render_code_block(&arm, &ctx) {
            Ok(out) => panic!("newline injection must be refused, got output:\n{out}"),
            Err(e) => e,
        };
        assert!(
            matches!(&err, CodegenError::UnsafeSubstitution { variable, .. } if variable == "name"),
            "expected UnsafeSubstitution(name), got: {err:?}"
        );
    }

    // A value containing the enclosing quote would terminate the string and
    // leave the remainder as syntax.
    #[test]
    fn value_cannot_break_out_of_its_quotes() {
        let code = r#"bucket = "$name""#;
        let arm = make_case_arm(code, &["name"]);
        let ctx = make_context(&[("name", r#"a" + injected + ""#)]);
        let err = match render_code_block(&arm, &ctx) {
            Ok(out) => panic!("quote break-out must be refused, got output:\n{out}"),
            Err(e) => e,
        };
        assert!(
            matches!(&err, CodegenError::UnsafeSubstitution { .. }),
            "expected UnsafeSubstitution, got: {err:?}"
        );
    }

    // The same character is harmless in the other quoting style, and must not
    // be rejected there — Bicep single-quoted strings carry apostrophe-free
    // values while YAML double-quoted ones may hold `'`.
    #[test]
    fn value_with_a_different_quote_char_is_allowed() {
        let code = r#"owner = "$name""#;
        let arm = make_case_arm(code, &["name"]);
        let ctx = make_context(&[("name", "O'Brien")]);
        let result = render_code_block(&arm, &ctx).expect("apostrophe inside \" is fine");
        assert!(result.contains("O'Brien"), "got: {result}");
    }

    // Wired cross-resource values are provider IaC and legitimately carry
    // structural characters. They must paste through untouched — this is why
    // the check targets line breaks and quote break-out, not YAML metacharacters.
    #[test]
    fn wired_iac_expressions_still_substitute() {
        let code = "      Subnets: $subnet_ids\n      Vpc: $vpc_id";
        let arm = make_case_arm(code, &["subnet_ids", "vpc_id"]);
        let ctx = make_context(&[
            ("subnet_ids", "[!Ref NetSubnetA, !Ref NetSubnetB]"),
            ("vpc_id", "${google_compute_network.Net.id}"),
        ]);
        let result = render_code_block(&arm, &ctx).expect("wired IaC must substitute");
        assert!(
            result.contains("[!Ref NetSubnetA, !Ref NetSubnetB]"),
            "got: {result}"
        );
        assert!(
            result.contains("${google_compute_network.Net.id}"),
            "got: {result}"
        );
    }

    /// An apostrophe mid-word is not a string delimiter. Treating it as one
    /// desynchronized the scan, so a value containing `"` was believed to be
    /// inside single quotes and allowed to close the real double-quoted string.
    #[test]
    fn apostrophe_does_not_open_a_quote_context() {
        let code = r#"Tags: [{Key: Bob's, Value: "$name"}]"#;
        let arm = make_case_arm(code, &["name"]);
        let ctx = make_context(&[("name", r#"x", Injected: "yes"#)]);
        let err = match render_code_block(&arm, &ctx) {
            Ok(out) => panic!("break-out must be refused, got:\n{out}"),
            Err(e) => e,
        };
        assert!(
            matches!(&err, CodegenError::UnsafeSubstitution { .. }),
            "got {err:?}"
        );

        // …and a benign value in the same slot still compiles.
        let ok = make_context(&[("name", "OBrien")]);
        assert!(render_code_block(&arm, &ok).is_ok());
    }

    /// Flow-style collections let a value escape its slot with no newline at
    /// all, so balance — not the mere presence of brackets — is the test.
    #[test]
    fn unbalanced_brackets_cannot_escape_a_flow_collection() {
        let code = "Tags: [{Key: env, Value: $name}]";
        let arm = make_case_arm(code, &["name"]);

        let hostile = make_context(&[("name", "x}, {Key: Owner, Value: attacker")]);
        let err = match render_code_block(&arm, &hostile) {
            Ok(out) => panic!("flow-style injection must be refused, got:\n{out}"),
            Err(e) => e,
        };
        assert!(
            matches!(&err, CodegenError::UnsafeSubstitution { .. }),
            "got {err:?}"
        );

        // A wired provider expression is balanced and must paste through.
        let wired = make_context(&[("name", "[!Ref NetSubnetA, !Ref NetSubnetB]")]);
        let out = render_code_block(&arm, &wired).expect("balanced IaC must substitute");
        assert!(
            out.contains("[!Ref NetSubnetA, !Ref NetSubnetB]"),
            "got: {out}"
        );
    }

    #[test]
    fn enclosing_quote_tracks_state_per_line() {
        //            0123456789
        let code = "a = \"x$v\"\nb = $w";
        assert_eq!(enclosing_quote(code, code.find("$v").unwrap()), Some('"'));
        // `$w` is on the next line, outside any quote — state must not leak.
        assert_eq!(enclosing_quote(code, code.find("$w").unwrap()), None);
    }

    // Task 3(b): author code containing a literal `{{` that is not valid Tera must survive.
    #[test]
    fn test_literal_double_brace_survives() {
        // Unbalanced/non-Tera braces — Tera cannot parse this; it must pass through verbatim.
        let code = "location = {{ literal_braces_here";
        let arm = make_case_arm(code, &[]);
        let ctx = make_context(&[]);
        let result = render_code_block(&arm, &ctx).expect("render must succeed");
        assert!(
            result.contains("{{ literal_braces_here"),
            "literal {{ must survive rendering — got: {result}"
        );
    }

    // Task 3(b): explicit escape `\{\{` / `\}\}` yields literal braces in the output.
    #[test]
    fn test_escaped_braces_become_literal() {
        let code = r#"tags = "\{\{ team \}\}""#;
        let arm = make_case_arm(code, &[]);
        let ctx = make_context(&[]);
        let result = render_code_block(&arm, &ctx).expect("render must succeed");
        assert_eq!(
            result, r#"tags = "{{ team }}""#,
            "escaped braces must render as literal {{ }} — got: {result}"
        );
    }

    // Task 6(M1): single-pass substitution — a `$name` appearing inside an already
    // substituted value must NOT be re-substituted.
    #[test]
    fn test_single_pass_no_resubstitution() {
        // env resolves to a value that itself contains "$region"; region must NOT be
        // substituted inside the already-inserted env value.
        let code = r#"bucket = "$env""#;
        let arm = make_case_arm(code, &["env", "region"]);
        let ctx = make_context(&[("env", "logs-$region"), ("region", "us-east-1")]);
        let result = render_code_block(&arm, &ctx).expect("render must succeed");
        assert_eq!(
            result, r#"bucket = "logs-$region""#,
            "value must be substituted exactly once (no rescanning) — got: {result}"
        );
    }

    // COMP-07: Collect-all pipeline — two failing rules → 2 issues, not 1.
    #[test]
    fn test_pipeline_collects_all_errors() {
        let rule1 = make_rule(
            "provider == \"aws\"",
            "must be aws",
            ValidationSeverity::Error,
        );
        let rule2 = make_rule(
            "region == \"us-east-1\"",
            "must be us-east-1",
            ValidationSeverity::Warning,
        );
        let module = make_module_with_rules(vec![rule1, rule2]);
        let resource = make_resource(vec![]);
        // ctx resolves provider=azure, region=eu-west-1 → both rules fail
        let ctx = make_context(&[("provider", "azure"), ("region", "eu-west-1")]);
        let issues = run_validation_pipeline(&module, &resource, &ctx);
        assert_eq!(
            issues.len(),
            2,
            "two failing rules must produce 2 issues, not fail-fast — got: {:?}",
            issues.iter().map(|i| &i.message).collect::<Vec<_>>()
        );
        let has_error = issues.iter().any(|i| i.severity == IssueKind::Error);
        let has_warning = issues.iter().any(|i| i.severity == IssueKind::Warning);
        assert!(has_error, "must have at least one Error severity issue");
        assert!(has_warning, "must have at least one Warning severity issue");
    }

    // COMP-07: Custom module validation rule produces ValidationIssue same format as built-ins.
    #[test]
    fn test_custom_rules_in_pipeline() {
        let rule = make_rule(
            "provider == \"gcp\"",
            "must use gcp",
            ValidationSeverity::Error,
        );
        let module = make_module_with_rules(vec![rule]);
        let resource = make_resource(vec![]);
        let ctx = make_context(&[("provider", "aws")]); // rule will fail
        let issues = run_validation_pipeline(&module, &resource, &ctx);
        assert_eq!(issues.len(), 1, "one failing rule → one issue");
        assert_eq!(issues[0].message, "must use gcp");
        assert_eq!(issues[0].severity, IssueKind::Error);
    }

    // COMP-07: Semantic error carries a non-zero span (file:line:col).
    #[test]
    fn test_semantic_error_has_span() {
        use crate::ast::module::InputDecl;
        // Module requires "bucket_name"; resource wires nothing → MissingRequiredInput
        let module = ModuleDefinition {
            span: test_span(),
            name: spanned("storage".to_string()),
            metadata: spanned(MetadataBlock {
                span: test_span(),
                ..Default::default()
            }),
            interface: spanned(InterfaceBlock {
                span: test_span(),
                inputs: vec![spanned(InputDecl {
                    span: test_span(),
                    name: spanned("bucket_name".to_string()),
                    required: true,
                    sensitive: false,
                    has_type: false,
                    default: None,
                    variables: vec![],
                })],
                outputs: vec![],
            }),
            validation: spanned(ValidationBlock {
                span: test_span(),
                rules: vec![],
            }),
            generate: spanned(GenerateBlock {
                span: test_span(),
                cases: vec![],
            }),
        };
        let resource = make_resource(vec![]);
        let ctx = make_context(&[]);
        let issues = run_validation_pipeline(&module, &resource, &ctx);
        assert_eq!(
            issues.len(),
            1,
            "missing required input must produce one issue"
        );
        // The span must have a non-zero file (from the resource span set in test_span())
        assert_eq!(
            issues[0].span.file.as_ref(),
            "test.gmod",
            "issue span must carry the source file name"
        );
        assert!(
            issues[0].span.start_line > 0,
            "issue span must have non-zero start_line — got: {}",
            issues[0].span.start_line
        );
    }

    // LANG-11: Governance comment output — security_tier="high" → Some(String) containing key.
    #[test]
    fn test_governance_comment_output() {
        let meta = MetadataBlock {
            span: test_span(),
            security_tier: Some("high".to_string()),
            ..Default::default()
        };
        let result = format_governance_comment(&meta, "aws");
        assert!(
            result.is_some(),
            "must return Some when security_tier is set"
        );
        let comment = result.unwrap();
        assert!(
            comment.contains("# graydr governance metadata"),
            "must start with header — got: {comment}"
        );
        assert!(
            comment.contains("security_tier: high"),
            "must contain security_tier value — got: {comment}"
        );
    }

    // Azure targets Bicep, which uses `//` line comments, not `#`. The
    // governance header must respect the target dialect.
    #[test]
    fn test_governance_comment_azure_uses_slash_slash() {
        let meta = MetadataBlock {
            span: test_span(),
            security_tier: Some("high".to_string()),
            ..Default::default()
        };
        let comment = format_governance_comment(&meta, "azure")
            .expect("must return Some when security_tier is set");
        assert!(
            comment.contains("// graydr governance metadata"),
            "azure governance header must use '//' — got: {comment}"
        );
        assert!(
            comment.contains("// security_tier: high"),
            "azure governance field lines must use '//' — got: {comment}"
        );
        assert!(
            !comment.lines().any(|l| l.trim_start().starts_with('#')),
            "azure governance comment must contain no '#'-prefixed lines — got: {comment}"
        );
    }

    // FRAG-01: assemble_output with include_path=None and no includes → no regression.
    #[test]
    fn test_assemble_output_none_include_path_no_regression() {
        use crate::graph::AssemblyGroup;
        // A simple arm with no include directives — None include_path must behave like Phase 5.
        let code = r#"resource "aws_s3_bucket" "$bucket_name" {}"#;
        let arm = make_case_arm(code, &["bucket_name"]);
        let ctx = make_context(&[("bucket_name", "my-bucket")]);

        let mut arm_map = HashMap::new();
        arm_map.insert("res1".to_string(), arm);

        let module = make_module_with_rules(vec![]);
        let mut module_map = HashMap::new();
        module_map.insert("res1".to_string(), module);

        let resource = make_resource(vec![]);
        let mut resource_map = HashMap::new();
        resource_map.insert("res1".to_string(), resource);

        let group = AssemblyGroup {
            provider: "aws".to_string(),
            region: "us-east-1".to_string(),
            resources_in_order: vec!["res1".to_string()],
        };

        let ctx_map = HashMap::from([("res1".to_string(), ctx)]);
        let result = assemble_output(
            &group,
            &module_map,
            &arm_map,
            &ctx_map,
            &resource_map,
            &[],
            None,
        )
        .expect("assemble_output with no includes must succeed");
        assert!(
            result.output.contains("my-bucket"),
            "output must contain substituted variable value; got: {:?}",
            result.output
        );
    }

    // FRAG-03: AssembleError::FragmentExpansion variant wraps FragmentError.
    #[test]
    fn test_assemble_error_fragment_expansion_variant() {
        use crate::graph::AssemblyGroup;
        use std::path::PathBuf;

        // An arm whose code tries to include a non-existent file → FragmentExpansion error.
        let code = r#"include "nonexistent_file.gfrag""#;
        let arm = make_case_arm(code, &[]);
        let ctx = make_context(&[]);

        let mut arm_map = HashMap::new();
        arm_map.insert("res1".to_string(), arm);

        let module = make_module_with_rules(vec![]);
        let mut module_map = HashMap::new();
        module_map.insert("res1".to_string(), module);

        let resource = make_resource(vec![]);
        let mut resource_map = HashMap::new();
        resource_map.insert("res1".to_string(), resource);

        let group = AssemblyGroup {
            provider: "aws".to_string(),
            region: "us-east-1".to_string(),
            resources_in_order: vec!["res1".to_string()],
        };

        // Use a temp dir as include_path so the file won't be found.
        let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures");
        let ctx_map = HashMap::from([("res1".to_string(), ctx)]);
        let result = assemble_output(
            &group,
            &module_map,
            &arm_map,
            &ctx_map,
            &resource_map,
            &[PathBuf::from("/nonexistent_include_path")],
            None,
        );
        // Must fail — include path doesn't contain "nonexistent_file.gfrag".
        assert!(
            result.is_err(),
            "assemble_output must fail when include file is not found"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(err, AssembleError::FragmentExpansion(_)),
            "error must be AssembleError::FragmentExpansion; got: {:?}",
            err
        );
        let _ = tmp; // suppress unused warning
    }

    // LANG-11: All six governance fields appear in the comment block when set.
    #[test]
    fn test_all_governance_fields_in_output() {
        let meta = MetadataBlock {
            span: test_span(),
            security_tier: Some("high".to_string()),
            compliance_frameworks: Some("SOC2,PCI".to_string()),
            cost_tier: Some("premium".to_string()),
            data_classification: Some("confidential".to_string()),
            disaster_recovery_tier: Some("tier1".to_string()),
            approval_required: Some(true),
        };
        let result =
            format_governance_comment(&meta, "aws").expect("must return Some when all fields set");
        assert!(
            result.contains("security_tier: high"),
            "missing security_tier"
        );
        assert!(
            result.contains("compliance_frameworks: SOC2,PCI"),
            "missing compliance_frameworks"
        );
        assert!(result.contains("cost_tier: premium"), "missing cost_tier");
        assert!(
            result.contains("data_classification: confidential"),
            "missing data_classification"
        );
        assert!(
            result.contains("disaster_recovery_tier: tier1"),
            "missing disaster_recovery_tier"
        );
        assert!(
            result.contains("approval_required: true"),
            "missing approval_required"
        );

        // None case — must return None
        let empty_meta = MetadataBlock {
            span: test_span(),
            ..Default::default()
        };
        let none_result = format_governance_comment(&empty_meta, "aws");
        assert!(
            none_result.is_none(),
            "must return None when all fields are None"
        );
    }

    #[test]
    fn test_render_template_outputs_per_dialect() {
        let outs = vec![
            ("vpc_id".to_string(), "!Ref NetworkVpc".to_string()),
            ("db_endpoint".to_string(), "${x.y}".to_string()),
        ];
        let aws = render_template_outputs("aws", &outs);
        assert!(aws.starts_with("Outputs:\n"), "aws: {aws}");
        assert!(
            aws.contains("  VpcId: # template output: vpc_id\n    Value: !Ref NetworkVpc\n"),
            "aws: {aws}"
        );
        assert!(aws.contains("  DbEndpoint:"), "aws CamelCase: {aws}");

        let azure = render_template_outputs("azure", &outs);
        assert!(
            azure.contains("output vpc_id string = '!Ref NetworkVpc'\n"),
            "azure: {azure}"
        );
        assert!(
            azure.contains("output db_endpoint string = '${x.y}'\n"),
            "azure: {azure}"
        );

        let gcp = render_template_outputs("gcp", &outs);
        assert!(
            gcp.contains("output \"vpc_id\" {\n  value = \"!Ref NetworkVpc\"\n}\n"),
            "gcp: {gcp}"
        );

        assert!(
            render_template_outputs("ibm", &outs).is_empty(),
            "unknown provider must emit nothing"
        );
        assert!(
            render_template_outputs("aws", &[]).is_empty(),
            "empty outputs must emit nothing"
        );
    }

    #[test]
    fn test_merge_cloudformation_resources_dedupes_headers() {
        let concatenated = "Resources:\n  VpcA:\n    Type: AWS::EC2::VPC\n\nResources:\n  BucketB:\n    Type: AWS::S3::Bucket\n";
        let merged = merge_cloudformation_resources(concatenated);
        assert_eq!(
            merged,
            "Resources:\n  VpcA:\n    Type: AWS::EC2::VPC\n\n  BucketB:\n    Type: AWS::S3::Bucket\n"
        );
    }

    #[test]
    fn test_merge_cloudformation_resources_single_block_unchanged() {
        let single = "Resources:\n  VpcA:\n    Type: AWS::EC2::VPC\n";
        assert_eq!(merge_cloudformation_resources(single), single);
    }
}
