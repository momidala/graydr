pub mod rules;

use hcl_edit::visit_mut::VisitMut;
use rules::FormatVisitor;

/// Format an HCL source string and return the canonically-formatted output.
///
/// The formatter operates at the `hcl_edit::Body` layer to preserve comments
/// and whitespace decorations. Heredoc nodes are passed through unmodified.
pub fn format_source(src: &str) -> anyhow::Result<String> {
    // The formatter parses INDEPENDENTLY of the compiler, so it needs the depth
    // guard in its own right. Wiring it into the three `parser::parse_*_file`
    // entry points left this path uncovered, and `graydr fmt` on a deeply
    // nested file still aborted the process (exit 134) rather than reporting an
    // error — on a file `graydr compile` would have rejected cleanly.
    crate::parser::depth::check_nesting_depth(src, "<input>")?;
    let mut body = hcl_edit::parser::parse_body(src)?;
    let mut visitor = FormatVisitor::new();
    visitor.visit_body_mut(&mut body);
    Ok(body.to_string())
}

/// Format an HCL file in-place, or check whether it needs formatting.
///
/// - `check = false`: write canonically-formatted content back to `path`.
/// - `check = true`: do NOT write; just return whether the file would change.
///
/// Returns `Ok(true)` when the file content changed (or would change), `Ok(false)`
/// when it was already canonical.
pub fn format_file(path: &std::path::Path, check: bool) -> anyhow::Result<bool> {
    let original = std::fs::read_to_string(path)?;
    let formatted = format_source(&original)?;
    let changed = original != formatted;
    if changed && !check {
        write_atomic(path, &formatted)?;
    }
    Ok(changed)
}

/// Write `contents` to `path` atomically.
///
/// `std::fs::write` opens `path` truncate-then-write: if the process is killed, the disk
/// fills up, or the write otherwise fails partway through, the user is left with a
/// truncated or corrupted source file and no original to recover. Instead, write the full
/// contents to a sibling temp file in the same directory (so the following rename stays on
/// one filesystem) and rename it over `path`. `std::fs::rename` is atomic on POSIX and
/// replaces the destination via `MOVEFILE_REPLACE_EXISTING` on Windows, so at every point
/// before the rename completes, `path` still holds its original, valid content.
fn write_atomic(path: &std::path::Path, contents: &str) -> anyhow::Result<()> {
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let file_name = path.file_name().ok_or_else(|| {
        anyhow::anyhow!("cannot format a path with no file name: {}", path.display())
    })?;

    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".graydr-fmt.{}.tmp", std::process::id()));
    let tmp_path = dir.join(tmp_name);

    if let Err(e) = std::fs::write(&tmp_path, contents) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `format_file` with `check = true` must not touch the file on disk at all — not
    /// change its content, and (as a proxy for "never opened for writing") not leave any
    /// stray temp file behind in the directory.
    #[test]
    fn test_format_file_check_leaves_bytes_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("basic.gmod");
        let original = "module \"x\" {\n  metadata {\n    name=\"x\"\n  }\n}\n";
        std::fs::write(&path, original).unwrap();

        let changed = format_file(&path, true).expect("format_file --check failed");
        assert!(
            changed,
            "expected the unformatted file to be reported as needing changes"
        );

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, original, "--check must not modify the file on disk");

        let leftover_tmp = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp"));
        assert!(!leftover_tmp, "--check must not create any temp file");
    }

    /// After an in-place format, no `.graydr-fmt.*.tmp` sibling file should remain — the
    /// atomic-write helper must always clean up (via rename) on success.
    #[test]
    fn test_format_file_inplace_no_stray_tmp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("basic.gmod");
        std::fs::write(
            &path,
            "module \"x\" {\n  metadata {\n    name=\"x\"\n  }\n}\n",
        )
        .unwrap();

        let changed = format_file(&path, false).expect("format_file failed");
        assert!(changed);

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec!["basic.gmod".to_string()],
            "expected only the original file to remain after formatting, got: {:?}",
            entries
        );
    }

    fn assert_idempotent(src: &str) {
        let first = format_source(src).expect("first pass failed");
        let second = format_source(&first).expect("second pass failed");
        assert_eq!(
            first, second,
            "formatter is not idempotent:\nfirst:\n{}\nsecond:\n{}",
            first, second
        );
    }

    fn fixture(name: &str) -> String {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        std::fs::read_to_string(format!("{}/tests/fixtures/fmt/{}", manifest_dir, name))
            .unwrap_or_else(|_| panic!("fixture {} not found", name))
    }

    #[test]
    fn test_format_source_empty() {
        assert_eq!(format_source("").unwrap(), "");
    }

    #[test]
    fn test_format_source_roundtrip() {
        let src = r#"module "example" {
  metadata {
    name    = "example"
    version = "1.0.0"
  }
}
"#;
        let formatted = format_source(src).unwrap();
        // Must be parseable after formatting — no parse error
        hcl_edit::parser::parse_body(&formatted).expect("formatted output failed to parse");
    }

    #[test]
    fn test_heredoc_preserved() {
        let src = "code = <<-EOT\n  content line\nEOT\n";
        let formatted = format_source(src).unwrap();
        // Extract bytes between <<-EOT\n and \nEOT in both versions
        let extract_heredoc_body = |s: &str| -> String {
            // Find the first newline after <<-EOT, then everything up to \nEOT
            if let (Some(start), Some(end)) = (s.find("<<-EOT\n"), s.rfind("\nEOT")) {
                let inner_start = start + "<<-EOT\n".len();
                s[inner_start..end].to_string()
            } else {
                panic!("heredoc markers not found in: {}", s)
            }
        };
        let original_body = extract_heredoc_body(src);
        let formatted_body = extract_heredoc_body(&formatted);
        assert_eq!(
            original_body, formatted_body,
            "heredoc content was not preserved byte-identical"
        );
    }

    #[test]
    fn test_comments_preserved() {
        let src = "// comment\nname = \"value\"\n";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("// comment"),
            "comment line was lost in output:\n{}",
            formatted
        );
    }

    #[test]
    fn test_idempotent_empty() {
        assert_idempotent("");
    }

    // ── Fixture-based tests ──────────────────────────────────────────────────

    /// Formatting an already-canonical file must produce byte-identical output.
    #[test]
    fn test_already_formatted_no_change() {
        let src = fixture("already_formatted.gmod");
        let out = format_source(&src).unwrap();
        assert_eq!(
            out, src,
            "already_formatted.gmod changed after formatting:\n---\n{}\n---",
            out
        );
    }

    /// The bytes between <<-CFN and its closing CFN line must survive formatting
    /// byte-identical.
    #[test]
    fn test_heredoc_preserved_against_fixture() {
        let src = fixture("heredoc.gmod");
        let out = format_source(&src).unwrap();

        let extract_cfn_body = |s: &str| -> String {
            let marker_open = "<<-CFN\n";
            let marker_close = "\n        CFN";
            if let (Some(start), Some(end)) = (s.find(marker_open), s.rfind(marker_close)) {
                s[start + marker_open.len()..end].to_string()
            } else {
                // Try alternate close pattern (indented differently after formatting)
                // Fall back to scanning lines.
                let mut lines = s.lines();
                let mut in_heredoc = false;
                let mut body_lines: Vec<&str> = Vec::new();
                for line in lines.by_ref() {
                    if line.contains("<<-CFN") {
                        in_heredoc = true;
                        continue;
                    }
                    if in_heredoc {
                        if line.trim() == "CFN" {
                            break;
                        }
                        body_lines.push(line);
                    }
                }
                body_lines.join("\n")
            }
        };

        let original_body = extract_cfn_body(&src);
        let formatted_body = extract_cfn_body(&out);
        assert_eq!(
            original_body, formatted_body,
            "heredoc CFN content changed after formatting.\nOriginal:\n{}\nFormatted:\n{}",
            original_body, formatted_body
        );
    }

    /// Every comment line (`//`) from the input must appear in the output.
    #[test]
    fn test_comments_preserved_against_fixture() {
        let src = fixture("comments.gmod");
        let out = format_source(&src).unwrap();

        let comment_lines: Vec<&str> = src.lines().filter(|l| l.trim().starts_with("//")).collect();

        for comment in &comment_lines {
            let trimmed = comment.trim();
            assert!(
                out.lines().any(|l| l.trim() == trimmed),
                "comment line lost in output: {:?}\nFull output:\n{}",
                comment,
                out
            );
        }
    }

    /// format_source(format_source(x)) == format_source(x) for all four fixtures.
    #[test]
    fn test_idempotent_all_fixtures() {
        for name in &[
            "basic.gmod",
            "heredoc.gmod",
            "comments.gmod",
            "already_formatted.gmod",
        ] {
            let src = fixture(name);
            assert_idempotent(&src);
        }
    }

    /// After formatting basic.gmod, the `=` signs in the metadata block must be aligned.
    #[test]
    fn test_basic_alignment() {
        let src = fixture("basic.gmod");
        let out = format_source(&src).unwrap();

        // The metadata block contains name (4), version (7), description (11).
        // After alignment: max key is "description" (11 chars).
        // "name" (4) gets 8 spaces padding → "name        = "
        // "version" (7) gets 5 spaces padding → "version     = "
        // "description" (11) gets 1 space padding → "description = "
        assert!(
            out.contains("description ="),
            "Expected aligned '=' for description key.\nFormatted output:\n{}",
            out
        );
        // name should have more padding than description
        assert!(
            out.contains("name ")
                && out.lines().any(|l| {
                    let trimmed = l.trim_start();
                    trimmed.starts_with("name") && trimmed.contains("=") && {
                        // Check that there are multiple spaces before =
                        let after_key = &trimmed["name".len()..];
                        after_key.starts_with("  ") // at least 2 spaces before =
                    }
                }),
            "Expected 'name' key to have padding before '='.\nFormatted output:\n{}",
            out
        );
    }
}
