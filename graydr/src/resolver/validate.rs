use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use evalexpr::{eval_boolean_with_context, ContextWithMutableVariables, HashMapContext};
use regex::Regex;

use crate::ast::module::ModuleDefinition;
use crate::ast::module::{ValidationRule, ValidationSeverity};
use crate::ast::template::ResourceInstance;
use crate::resolver::context::ResolveContext;
use crate::resolver::error::ResolveError;

#[derive(Debug)]
pub enum RuleOutcome {
    Passed,
    Failed {
        message: String,
        severity: ValidationSeverity,
    },
    EvalError {
        reason: String,
    },
}

/// Validate that a resource's input bindings match the module's declared interface.
///
/// Returns errors for:
/// - required inputs that are not wired in the resource
/// - wired keys that are not declared in the module interface
pub fn validate_module_inputs(
    resource: &ResourceInstance,
    module: &ModuleDefinition,
) -> Vec<ResolveError> {
    let module_name = &module.name.value;
    let declared_inputs: HashMap<&str, bool> = module
        .interface
        .value
        .inputs
        .iter()
        .map(|s| (s.value.name.value.as_str(), s.value.required))
        .collect();

    let wired_keys: HashSet<&str> = resource
        .inputs
        .iter()
        .map(|s| s.value.key.value.as_str())
        .collect();

    let mut errors = Vec::new();

    // Pass 1: check required inputs are wired
    for (input_name, required) in &declared_inputs {
        if *required && !wired_keys.contains(input_name) {
            errors.push(ResolveError::MissingRequiredInput {
                span: resource.span.clone(),
                module: module_name.clone(),
                input: input_name.to_string(),
            });
        }
    }

    // Pass 2: check wired keys are declared
    for binding in &resource.inputs {
        let key = binding.value.key.value.as_str();
        if !declared_inputs.contains_key(key) {
            errors.push(ResolveError::UnknownInput {
                span: binding.value.key.span.clone(),
                module: module_name.clone(),
                input: key.to_string(),
            });
        }
    }

    errors
}

/// Detect a comparison against an unquoted numeric or boolean literal.
///
/// Every resolved value is bound to the evaluator as a STRING, because that is
/// what the resolve context stores. A comparison against a bare numeric literal
/// is therefore between a string and a number, and that does not fail loudly —
/// it answers wrongly. `$port != 22` with `port = 22` compares `String("22")`
/// against `Int(22)`, which are unequal because their TYPES differ, so the rule
/// passes and a deny-list guard silently protects nothing.
///
/// Binding numerically instead would just move the wrongness: `$mode != "0755"`
/// would then compare `Int(755)` against `String("0755")` and pass. Neither
/// binding is right for both, so a rule that needs the distinction is refused
/// rather than guessed at.
/// Only a comparison between a VARIABLE and a bare literal is unsound. A
/// comparison of two constants (`1 == 1`) evaluates soundly — both sides are
/// numbers — and must not be refused.
fn numeric_literal_comparison(condition: &str) -> Option<(String, bool)> {
    static VAR_OP_LIT: OnceLock<Regex> = OnceLock::new();
    static LIT_OP_VAR: OnceLock<Regex> = OnceLock::new();

    // String literals are blanked first so a quoted `"timeout > 30"` is not read
    // as a comparison — mirroring what `strip_var_sigils` already does. Length is
    // preserved so reported offsets still line up.
    let masked = mask_string_literals(condition);

    let is_literal = |s: &str| s == "true" || s == "false" || s.parse::<f64>().is_ok();
    let ordering = |op: &str| matches!(op, "<" | ">" | "<=" | ">=");

    let var_op_lit = VAR_OP_LIT.get_or_init(|| {
        Regex::new(
            r"\b([A-Za-z_][A-Za-z0-9_]*)\s*(==|!=|<=|>=|<|>)\s*(-?\d+(?:\.\d+)?|true|false)\b",
        )
        .unwrap()
    });
    // Every match is examined, not just the first: `true == true && $port != 22`
    // has a leading match whose "variable" side is the literal `true`, and
    // stopping there let the unsound second comparison through.
    for cap in var_op_lit.captures_iter(&masked) {
        if !is_literal(&cap[1]) {
            return Some((cap[3].to_string(), ordering(&cap[2])));
        }
    }

    let lit_op_var = LIT_OP_VAR.get_or_init(|| {
        Regex::new(
            r"\b(-?\d+(?:\.\d+)?|true|false)\s*(==|!=|<=|>=|<|>)\s*([A-Za-z_][A-Za-z0-9_]*)\b",
        )
        .unwrap()
    });
    for cap in lit_op_var.captures_iter(&masked) {
        if !is_literal(&cap[3]) {
            return Some((cap[1].to_string(), ordering(&cap[2])));
        }
    }

    None
}

/// Replace the CONTENTS of double-quoted string literals with spaces, keeping
/// the surrounding quotes and the overall length.
fn mask_string_literals(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            escaped = false;
            out.push(' ');
            continue;
        }
        match (in_string, c) {
            (true, '\\') => {
                escaped = true;
                out.push(' ');
            }
            (true, '"') => {
                in_string = false;
                out.push('"');
            }
            (true, _) => out.push(' '),
            (false, '"') => {
                in_string = true;
                out.push('"');
            }
            (false, _) => out.push(c),
        }
    }
    out
}

/// Evaluate a single validation rule condition against the resolved context.
///
/// The `$` sigil is stripped from the condition string before evaluation,
/// since module authors write `$variable_name` but evalexpr expects bare identifiers.
///
/// Values are bound as strings. A condition comparing against a bare numeric or
/// boolean literal cannot be answered soundly and is reported as an evaluation
/// error — see [`numeric_literal_comparison`].
pub fn evaluate_validation_rule(rule: &ValidationRule, context: &ResolveContext) -> RuleOutcome {
    // Build evalexpr context from resolved values
    let mut eval_ctx = HashMapContext::new();
    for (name, value) in context.all_values() {
        let _ = eval_ctx.set_value(name.to_string(), value.to_string().into());
    }

    // Strip the `$` sigil before evaluation, but ONLY where it introduces a
    // variable identifier (`$name`) outside of a quoted string literal. A blanket
    // `replace('$', "")` also corrupts `$` characters that appear inside string
    // literals (e.g. `password != "$ecret"`), changing the compared value.
    let stripped = strip_var_sigils(&rule.condition.value);

    if let Some((literal, is_ordering)) = numeric_literal_comparison(&stripped) {
        // Quoting is only sound advice for equality. A quoted `>` compares
        // LEXICOGRAPHICALLY, so `$port > "1024"` passes for 900 and fails for
        // 100 — recommending it for an ordering operator would trade a rule
        // that refuses to run for one that quietly answers wrongly.
        let remedy = if is_ordering {
            "Ordering comparisons are not supported: every resolved value is a string, \
             and quoting the literal would compare lexicographically (\"900\" > \"1024\"). \
             Enforce numeric bounds in the case-dispatch arms or downstream tooling."
                .to_string()
        } else {
            format!(
                "Quote the literal to compare as text (e.g. `!= \"{literal}\"`); \
                 numeric comparison is not supported."
            )
        };
        return RuleOutcome::EvalError {
            reason: format!(
                "condition compares against the unquoted literal `{literal}`, but every \
                 resolved value is a string — the comparison would answer by TYPE rather \
                 than by value and silently pass. {remedy}"
            ),
        };
    }

    match eval_boolean_with_context(&stripped, &eval_ctx) {
        Ok(true) => RuleOutcome::Passed,
        Ok(false) => RuleOutcome::Failed {
            message: rule.error_message.value.clone(),
            severity: rule.severity.clone(),
        },
        Err(e) => RuleOutcome::EvalError {
            reason: e.to_string(),
        },
    }
}

/// Remove the `$` sigil that introduces a variable identifier (`$name`), while
/// leaving `$` characters that appear inside double-quoted string literals intact.
///
/// A `$` is stripped only when it is outside a string literal and immediately
/// followed by an identifier-start character (`[A-Za-z_]`). Backslash escapes
/// inside string literals are respected so that `\"` does not prematurely end
/// the literal.
fn strip_var_sigils(condition: &str) -> String {
    let chars: Vec<char> = condition.chars().collect();
    let mut out = String::with_capacity(condition.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' {
                // Preserve the escaped character verbatim.
                if let Some(&next) = chars.get(i + 1) {
                    out.push(next);
                    i += 2;
                    continue;
                }
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '$' => {
                // Strip the sigil only if it introduces an identifier.
                let is_ident = chars
                    .get(i + 1)
                    .map(|&n| n.is_ascii_alphabetic() || n == '_')
                    .unwrap_or(false);
                if !is_ident {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::common::Spanned;
    use crate::ast::module::{
        InputDecl, InterfaceBlock, MetadataBlock, ModuleDefinition, ValidationBlock,
    };
    use crate::ast::span::Span;
    use crate::ast::template::{InputBinding, ResourceInstance};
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

    fn make_input_decl(name: &str, required: bool) -> Spanned<InputDecl> {
        spanned(InputDecl {
            span: test_span(),
            name: spanned(name.to_string()),
            required,
            sensitive: false,
            has_type: false,
            default: None,
            variables: vec![],
        })
    }

    fn make_module(inputs: Vec<Spanned<InputDecl>>) -> ModuleDefinition {
        ModuleDefinition {
            span: test_span(),
            name: spanned("storage".to_string()),
            metadata: spanned(MetadataBlock {
                span: test_span(),
                ..Default::default()
            }),
            interface: spanned(InterfaceBlock {
                span: test_span(),
                inputs,
                outputs: vec![],
            }),
            validation: spanned(ValidationBlock {
                span: test_span(),
                rules: vec![],
            }),
            generate: spanned(crate::ast::module::GenerateBlock {
                span: test_span(),
                cases: vec![],
            }),
        }
    }

    fn make_binding(key: &str) -> Spanned<InputBinding> {
        spanned(InputBinding {
            span: test_span(),
            key: spanned(key.to_string()),
            value: spanned("x".to_string()),
            variables: vec![],
        })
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

    fn make_context(pairs: &[(&str, &str)]) -> ResolveContext {
        let mut cli_flags: HashMap<String, String> = HashMap::new();
        for (k, v) in pairs {
            cli_flags.insert(k.to_string(), v.to_string());
        }
        ResolveContext::build(HashMap::new(), HashMap::new(), HashMap::new(), cli_flags)
    }

    // --- validate_module_inputs tests ---

    #[test]
    fn test_required_input_missing() {
        let module = make_module(vec![make_input_decl("name", true)]);
        let resource = make_resource(vec![]);
        let errors = validate_module_inputs(&resource, &module);
        assert_eq!(errors.len(), 1);
        match &errors[0] {
            ResolveError::MissingRequiredInput { module, input, .. } => {
                assert_eq!(module, "storage");
                assert_eq!(input, "name");
            }
            other => panic!("expected MissingRequiredInput, got: {:?}", other),
        }
    }

    #[test]
    fn test_optional_input_unwired() {
        let module = make_module(vec![make_input_decl("name", false)]);
        let resource = make_resource(vec![]);
        let errors = validate_module_inputs(&resource, &module);
        assert!(
            errors.is_empty(),
            "optional unwired input should not produce an error"
        );
    }

    #[test]
    fn test_unknown_input() {
        let module = make_module(vec![make_input_decl("name", false)]);
        let resource = make_resource(vec![make_binding("name"), make_binding("phantom")]);
        let errors = validate_module_inputs(&resource, &module);
        assert_eq!(errors.len(), 1);
        match &errors[0] {
            ResolveError::UnknownInput { module, input, .. } => {
                assert_eq!(module, "storage");
                assert_eq!(input, "phantom");
            }
            other => panic!("expected UnknownInput, got: {:?}", other),
        }
    }

    #[test]
    fn test_valid_wiring() {
        let module = make_module(vec![
            make_input_decl("name", true),
            make_input_decl("region", false),
        ]);
        let resource = make_resource(vec![make_binding("name"), make_binding("region")]);
        let errors = validate_module_inputs(&resource, &module);
        assert!(errors.is_empty(), "valid wiring should not produce errors");
    }

    #[test]
    fn test_multiple_errors() {
        // module: required "name", optional "region"
        // resource: wires "ghost" (unknown) but not "name" (required)
        let module = make_module(vec![
            make_input_decl("name", true),
            make_input_decl("region", false),
        ]);
        let resource = make_resource(vec![make_binding("ghost")]);
        let errors = validate_module_inputs(&resource, &module);
        assert_eq!(
            errors.len(),
            2,
            "expected 2 errors (missing required + unknown), got: {:?}",
            errors.len()
        );
        let has_missing = errors.iter().any(
            |e| matches!(e, ResolveError::MissingRequiredInput { input, .. } if input == "name"),
        );
        let has_unknown = errors
            .iter()
            .any(|e| matches!(e, ResolveError::UnknownInput { input, .. } if input == "ghost"));
        assert!(has_missing, "expected MissingRequiredInput for 'name'");
        assert!(has_unknown, "expected UnknownInput for 'ghost'");
    }

    // --- evaluate_validation_rule tests ---

    #[test]
    fn test_rule_passes() {
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned("provider == \"aws\"".to_string()),
            error_message: spanned("must use aws".to_string()),
            severity: ValidationSeverity::Error,
        };
        let ctx = make_context(&[("provider", "aws")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        assert!(matches!(outcome, RuleOutcome::Passed));
    }

    #[test]
    fn test_rule_error_severity() {
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned("provider == \"aws\"".to_string()),
            error_message: spanned("must use aws".to_string()),
            severity: ValidationSeverity::Error,
        };
        let ctx = make_context(&[("provider", "azure")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        match outcome {
            RuleOutcome::Failed { severity, message } => {
                assert!(matches!(severity, ValidationSeverity::Error));
                assert_eq!(message, "must use aws");
            }
            _ => panic!("expected Failed with Error severity"),
        }
    }

    #[test]
    fn test_rule_warning_severity() {
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned("provider == \"aws\"".to_string()),
            error_message: spanned("prefer aws".to_string()),
            severity: ValidationSeverity::Warning,
        };
        let ctx = make_context(&[("provider", "azure")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        assert!(matches!(
            outcome,
            RuleOutcome::Failed {
                severity: ValidationSeverity::Warning,
                ..
            }
        ));
    }

    #[test]
    fn test_rule_dollar_sigil_stripped() {
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned("$provider == \"aws\"".to_string()),
            error_message: spanned("must use aws".to_string()),
            severity: ValidationSeverity::Error,
        };
        let ctx = make_context(&[("provider", "aws")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        assert!(
            matches!(outcome, RuleOutcome::Passed),
            "$ sigil should be stripped before eval"
        );
    }

    #[test]
    fn test_rule_malformed_condition() {
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned("provider ===".to_string()),
            error_message: spanned("invalid".to_string()),
            severity: ValidationSeverity::Error,
        };
        let ctx = make_context(&[("provider", "aws")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        match outcome {
            RuleOutcome::EvalError { reason } => {
                assert!(!reason.is_empty(), "reason should be non-empty");
            }
            _ => panic!("expected EvalError for malformed condition"),
        }
    }

    #[test]
    fn test_strip_var_sigils_preserves_literal_dollar() {
        // `$` inside a string literal must survive; only the leading `$name` sigil is stripped.
        assert_eq!(
            strip_var_sigils(r#"$password == "$ecret""#),
            r#"password == "$ecret""#
        );
        // A `$` not followed by an identifier is left as-is.
        assert_eq!(strip_var_sigils("cost > $5"), "cost > $5");
        // Escaped quote inside a string does not end the literal early.
        assert_eq!(strip_var_sigils(r#"$x == "a\"$b""#), r#"x == "a\"$b""#);
    }

    #[test]
    fn test_rule_dollar_in_string_literal_not_stripped() {
        // The condition compares `token` to the literal string "$ecret" (with a real `$`).
        // A blanket replace('$',"") would compare against "ecret" and wrongly pass.
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned(r#"$token == "$ecret""#.to_string()),
            error_message: spanned("token mismatch".to_string()),
            severity: ValidationSeverity::Error,
        };
        // token resolves to the literal "$ecret" — rule must PASS (equal).
        let ctx = make_context(&[("token", "$ecret")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        assert!(
            matches!(outcome, RuleOutcome::Passed),
            "literal $ inside the string must be preserved so the comparison holds"
        );
    }

    /// A deny-list guard compared against a bare number used to PASS even when
    /// the value matched: values bind as strings, so `String("22") != Int(22)`
    /// was true by type. Refusing the rule is the only sound answer, since
    /// binding numerically instead would break `$mode != "0755"` symmetrically.
    #[test]
    fn numeric_literal_comparison_is_refused_not_silently_passed() {
        for condition in [
            "$port != 22",
            "$port > 100",
            "$port == 8080",
            "$replicas >= 3",
            "22 != $port",
            "$enabled == true",
            // A leading CONSTANT comparison used to satisfy the first-match-only
            // scan, letting the unsound second comparison through.
            "true == true && $port != 22",
            "1 == 1 && $port > 100",
        ] {
            let rule = ValidationRule {
                span: test_span(),
                condition: spanned(condition.to_string()),
                error_message: spanned("guard".to_string()),
                severity: ValidationSeverity::Error,
            };
            let ctx = make_context(&[("port", "22"), ("replicas", "3"), ("enabled", "true")]);
            let outcome = evaluate_validation_rule(&rule, &ctx);
            assert!(
                matches!(outcome, RuleOutcome::EvalError { .. }),
                "`{condition}` must be refused as unsound, got: {outcome:?}"
            );
        }
    }

    /// The refusal must not catch ordinary string comparisons, including
    /// against quoted literals that happen to look numeric.
    #[test]
    fn string_comparisons_are_unaffected() {
        for (condition, values, expect_pass) in [
            ("$name != \"\"", vec![("name", "web")], true),
            ("$name != \"\"", vec![("name", "")], false),
            // Quoted numeric literal — a string comparison, and sound.
            ("$mode != \"0755\"", vec![("mode", "0755")], false),
            ("$mode != \"0755\"", vec![("mode", "0644")], true),
            // A numeric-looking VALUE is fine; only a bare numeric LITERAL in
            // the condition is refused.
            ("$name != \"\"", vec![("name", "123")], true),
            // Two constants: soundly evaluable, must not be refused.
            ("1 == 1", vec![], true),
            ("2 > 1", vec![], true),
            // A numeric literal INSIDE a string is not a comparison.
            ("$msg != \"timeout > 30\"", vec![("msg", "ok")], true),
            (
                "$msg != \"timeout > 30\"",
                vec![("msg", "timeout > 30")],
                false,
            ),
        ] {
            let rule = ValidationRule {
                span: test_span(),
                condition: spanned(condition.to_string()),
                error_message: spanned("guard".to_string()),
                severity: ValidationSeverity::Error,
            };
            let ctx = make_context(&values);
            let outcome = evaluate_validation_rule(&rule, &ctx);
            if expect_pass {
                assert!(
                    matches!(outcome, RuleOutcome::Passed),
                    "`{condition}` with {values:?} should pass, got: {outcome:?}"
                );
            } else {
                assert!(
                    matches!(outcome, RuleOutcome::Failed { .. }),
                    "`{condition}` with {values:?} should fail, got: {outcome:?}"
                );
            }
        }
    }

    #[test]
    fn test_rule_info_severity() {
        let rule = ValidationRule {
            span: test_span(),
            condition: spanned("environment == \"production\"".to_string()),
            error_message: spanned("not production".to_string()),
            severity: ValidationSeverity::Info,
        };
        let ctx = make_context(&[("environment", "staging")]);
        let outcome = evaluate_validation_rule(&rule, &ctx);
        assert!(matches!(
            outcome,
            RuleOutcome::Failed {
                severity: ValidationSeverity::Info,
                ..
            }
        ));
    }
}
