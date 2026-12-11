//! Nesting-depth guard, applied before the HCL parser sees a source file.
//!
//! `hcl_edit::parser::parse_body` is recursive descent with no depth limit, so
//! sufficiently nested input exhausts the stack and ABORTS the process — not a
//! `ParseError`, but `fatal runtime error: stack overflow` and exit 134. The
//! measured thresholds on a debug build were around 418 nested blocks in a
//! `.gtpl`, 419 in a `.gmod`, and 492 nested lists; a release build merely
//! moves them.
//!
//! That mattered beyond robustness: a `.gmod` is parsed BEFORE any governance
//! or validation logic runs, and modules are registry-distributable, so a
//! hostile module could halt any consumer's build.
//!
//! This is a lexical pre-scan rather than a parser change — the recursion lives
//! in a dependency. It counts bracket depth outside strings and comments, which
//! is an upper bound on the parser's own recursion for the same input.

use super::error::ParseError;

/// Deepest bracket nesting a source file may contain.
///
/// Real infrastructure code nests perhaps a dozen levels; JSON embedded in a
/// heredoc might reach a few dozen. 128 leaves an order of magnitude of
/// headroom over anything legitimate while staying far below the ~400 at which
/// the parser abandons the stack.
pub const MAX_NESTING_DEPTH: usize = 128;

/// Reject `source` if its bracket nesting exceeds [`MAX_NESTING_DEPTH`].
///
/// Brackets inside quoted strings and `#` / `//` comments are ignored so that
/// ordinary content cannot trip the limit. Heredoc bodies are NOT excluded:
/// their contents are emitted verbatim and can nest, and counting them keeps
/// the bound conservative.
pub fn check_nesting_depth(source: &str, file: &str) -> Result<(), ParseError> {
    // A quoted string is NOT opaque to the parser: HCL recurses into `${...}`
    // and `%{...}` template interpolations inside one. Skipping string contents
    // wholesale therefore hid brackets that the parser still descends through,
    // and `a = "${` + `[`×3000 + … still aborted the process. Interpolations are
    // tracked as nested expression contexts so their brackets count.
    #[derive(PartialEq)]
    enum Ctx {
        /// Expression position: brackets count, `"` opens a string.
        Expr,
        /// Inside a double-quoted string: only `${`/`%{` re-enter Expr.
        Str,
    }

    let mut stack: Vec<Ctx> = vec![Ctx::Expr];
    let mut depth: usize = 0;
    let mut line = 1u32;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut escaped = false;
    let mut prev = '\0';

    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            line += 1;
            in_line_comment = false;
            escaped = false;
            prev = c;
            continue;
        }
        if in_line_comment {
            prev = c;
            continue;
        }
        if in_block_comment {
            if c == '/' && prev == '*' {
                in_block_comment = false;
                prev = '\0';
                continue;
            }
            prev = c;
            continue;
        }
        if escaped {
            escaped = false;
            prev = c;
            continue;
        }

        let in_string = *stack.last().unwrap_or(&Ctx::Expr) == Ctx::Str;

        if in_string {
            match c {
                '\\' => escaped = true,
                // `${` / `%{` open an expression the parser descends into.
                '$' | '%' if chars.peek() == Some(&'{') => {
                    chars.next();
                    stack.push(Ctx::Expr);
                    depth += 1;
                    if depth > MAX_NESTING_DEPTH {
                        return Err(ParseError::NestingTooDeep {
                            file: file.to_string(),
                            line,
                            limit: MAX_NESTING_DEPTH,
                        });
                    }
                }
                '"' => {
                    stack.pop();
                }
                _ => {}
            }
            prev = c;
            continue;
        }

        match c {
            // HCL has no single-quoted string, so an apostrophe is ordinary text.
            '"' => stack.push(Ctx::Str),
            '#' => in_line_comment = true,
            '/' if prev == '/' => in_line_comment = true,
            '*' if prev == '/' => in_block_comment = true,
            '{' | '[' | '(' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Err(ParseError::NestingTooDeep {
                        file: file.to_string(),
                        line,
                        limit: MAX_NESTING_DEPTH,
                    });
                }
            }
            '}' | ']' | ')' => {
                depth = depth.saturating_sub(1);
                // A `}` that closes an interpolation returns to the string.
                if stack.len() > 1 && c == '}' {
                    stack.pop();
                }
            }
            _ => {}
        }
        prev = c;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_nesting() {
        let src = r#"
template "t" {
  metadata { description = "x" }
  parameters { g { a = {} } }
  resource "r" { inputs { list = [1, [2, [3]]] } }
}
"#;
        assert!(check_nesting_depth(src, "t.gtpl").is_ok());
    }

    #[test]
    fn rejects_pathological_nesting_instead_of_overflowing() {
        let src = "a = ".to_string() + &"[".repeat(MAX_NESTING_DEPTH + 5);
        let err = check_nesting_depth(&src, "deep.gtpl").unwrap_err();
        assert!(
            matches!(err, ParseError::NestingTooDeep { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn brackets_in_strings_and_comments_do_not_count() {
        let noise = "\"".to_string() + &"[".repeat(500) + "\"";
        let src = format!("a = {noise}\n# {}\n", "[".repeat(500));
        assert!(
            check_nesting_depth(&src, "t.gtpl").is_ok(),
            "brackets inside a string or comment must not count toward depth"
        );
    }

    /// A quoted string is not opaque: HCL descends into `${...}` inside one.
    /// Skipping string contents wholesale let this through the check and
    /// straight into the stack overflow the check exists to prevent.
    #[test]
    fn brackets_inside_a_string_interpolation_do_count() {
        let deep = "[".repeat(MAX_NESTING_DEPTH + 5) + &"]".repeat(MAX_NESTING_DEPTH + 5);
        for src in [
            format!("template \"t\" {{ a = \"${{{deep}}}\" }}"),
            format!("template \"t\" {{ a = \"%{{{deep}}}\" }}"),
        ] {
            let err = check_nesting_depth(&src, "t.gtpl").unwrap_err();
            assert!(
                matches!(err, ParseError::NestingTooDeep { .. }),
                "interpolation brackets must count; got {err:?}"
            );
        }
    }

    /// Leaving an interpolation returns to string context, so brackets after it
    /// are literal again and must not accumulate.
    #[test]
    fn depth_unwinds_when_an_interpolation_closes() {
        let unit = "\"${[1]}\" ";
        let src = format!("a = [{}]", unit.repeat(400));
        assert!(
            check_nesting_depth(&src, "t.gtpl").is_ok(),
            "repeated shallow interpolations must not accumulate depth"
        );
    }

    /// An apostrophe is ordinary text in HCL; treating it as a string delimiter
    /// desynchronized the scan for the rest of the line.
    #[test]
    fn apostrophe_is_not_a_string_delimiter() {
        let src = format!(
            "# Bob's comment\na = \"it's fine\"\nb = {}",
            "[".repeat(200)
        );
        let err = check_nesting_depth(&src, "t.gtpl").unwrap_err();
        assert!(
            matches!(err, ParseError::NestingTooDeep { .. }),
            "an apostrophe must not hide later nesting; got {err:?}"
        );
    }

    #[test]
    fn block_comments_are_skipped() {
        let src = format!("/* {} */\na = 1\n", "[".repeat(500));
        assert!(check_nesting_depth(&src, "t.gtpl").is_ok());
    }

    #[test]
    fn depth_is_nesting_not_total_count() {
        // 500 SIBLING lists are fine; only simultaneous depth is bounded.
        let src = "a = ".to_string() + &"[] ".repeat(500);
        assert!(check_nesting_depth(&src, "t.gtpl").is_ok());
    }

    #[test]
    fn reports_the_line_where_the_limit_was_passed() {
        let src = format!("a = 1\nb = 2\nc = {}\n", "[".repeat(MAX_NESTING_DEPTH + 1));
        match check_nesting_depth(&src, "t.gtpl").unwrap_err() {
            ParseError::NestingTooDeep { line, .. } => assert_eq!(line, 3),
            other => panic!("got {other:?}"),
        }
    }
}
