// graydr/src/cli/lsp.rs
//
// `graydr lsp` — LSP server over stdio.
//
// CRITICAL: stdout is owned by the LSP transport. No println! anywhere in this
// file or any code path reachable from run_lsp(). Use eprintln! for debug
// output and client.log_message() for user-visible log lines.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_lsp_server::jsonrpc::Result as LspResult;
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer, LspService, Server};

use crate::lint::{lint_module, LintDiagnostic, LintSeverity};
use crate::parser::error::ParseError;
use crate::parser::module::parse_module_file;
use crate::parser::template::parse_template_file;

#[derive(Debug)]
struct Backend {
    client: Client,
    /// In-memory document state: URI -> latest text content.
    /// Populated by did_open/did_change, used by did_save as fallback.
    documents: Arc<RwLock<HashMap<Uri, String>>>,
    /// Workspace root directory from initialize params — used for module file resolution.
    /// Converted to a filesystem `PathBuf` (via `Uri::to_file_path`, which percent-decodes
    /// and handles the Windows `file:///C:/...` form) up front so every lookup site works
    /// with real paths instead of re-deriving them from a raw URI string. None if the
    /// client did not provide a root, or the provided URI could not be converted.
    root_dir: Arc<RwLock<Option<PathBuf>>>,
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
        // Store workspace root for module resolution in completion/definition handlers.
        // `Uri::to_file_path` percent-decodes the path and handles the Windows
        // `file:///C:/...` form; a raw `strip_prefix("file://")` (the previous approach)
        // does neither, so paths with spaces, non-ASCII characters, or a Windows drive
        // letter silently failed to resolve.
        //
        // Prefer `workspace_folders` (the current LSP way to learn the workspace
        // root); `root_uri` is deprecated but some clients (and our own
        // integration tests) still only send it, so fall back to it when no
        // workspace folder was provided.
        if let Some(first) = params
            .workspace_folders
            .and_then(|folders| folders.into_iter().next())
        {
            *self.root_dir.write().await = first.uri.to_file_path().map(|p| p.into_owned());
        } else {
            // `#[allow(deprecated)]`: intentional fallback for clients that only
            // send the deprecated `rootUri` field — not a false positive, just
            // unavoidable backward compatibility.
            #[allow(deprecated)]
            let root_uri = params.root_uri;
            if let Some(uri) = root_uri {
                *self.root_dir.write().await = uri.to_file_path().map(|p| p.into_owned());
            }
        }

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(true),
                        })),
                        ..Default::default()
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    trigger_characters: None,
                    ..Default::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "graydr".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            offset_encoding: None,
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        // Server is ready. Log to stderr to avoid stdout pollution.
        eprintln!("graydr lsp ready");
    }

    async fn shutdown(&self) -> LspResult<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        let text = params.text_document.text.clone();
        let version = Some(params.text_document.version);
        // Update in-memory document state
        self.documents
            .write()
            .await
            .insert(uri.clone(), text.clone());
        self.publish_file_diagnostics(uri, &text, version).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        if let Some(change) = params.content_changes.last() {
            // The server declares `TextDocumentSyncKind::FULL` in `initialize`, so every
            // change event must carry the whole document with no `range` (a `range` would
            // mean the client sent an incremental edit, which we do not support treating
            // `change.text` as the full document). Fail loudly in debug builds if a client
            // disregards the negotiated sync kind rather than silently mis-rendering.
            debug_assert!(
                change.range.is_none(),
                "received an incremental didChange (range={:?}) but server declared FULL sync",
                change.range
            );
            let uri = params.text_document.uri.clone();
            let text = change.text.clone();
            let version = Some(params.text_document.version);
            // Update in-memory document state
            self.documents
                .write()
                .await
                .insert(uri.clone(), text.clone());
            self.publish_file_diagnostics(uri, &text, version).await;
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        // Prefer text sent with save; fall back to in-memory state. Use `Option` all the
        // way through so a document that is genuinely empty (the user deleted everything
        // and saved) is distinguished from "we have no in-memory copy of this document at
        // all" — collapsing both into `String::default()` and then guarding on
        // `is_empty()` (the previous approach) meant saving a truly empty file left
        // whatever diagnostics were published before the deletion stuck around forever.
        let content: Option<String> = match params.text {
            Some(t) => Some(t),
            None => self.documents.read().await.get(&uri).cloned(),
        };
        if let Some(text) = content {
            self.publish_file_diagnostics(uri, &text, None).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        // Remove document from in-memory state; clear diagnostics
        let uri = params.text_document.uri.clone();
        self.documents.write().await.remove(&uri);
        self.client.publish_diagnostics(uri, vec![], None).await;
    }

    async fn completion(&self, params: CompletionParams) -> LspResult<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let position = &params.text_document_position.position;

        // Only provide completions in .gtpl files (inputs block context)
        let uri_str = uri.as_str();
        if !uri_str.ends_with(".gtpl") {
            return Ok(None);
        }

        // Get current document text
        let text = {
            let docs = self.documents.read().await;
            match docs.get(uri) {
                Some(t) => t.clone(),
                None => return Ok(None),
            }
        };

        // Parse the template AST
        let template = match parse_template_file(&text, uri_str) {
            Ok(t) => t,
            Err(_) => return Ok(None), // Incomplete document; no completions
        };

        // Find which resource's block contains the cursor position
        // Span uses 1-indexed lines/cols; LSP position is 0-indexed.
        let cursor_line = position.line + 1; // 0-indexed -> 1-indexed

        let mut module_ref: Option<String> = None;
        for resource in &template.resources {
            let res_span = &resource.span;
            // Check if cursor is inside this resource's span
            if cursor_line < res_span.start_line || cursor_line > res_span.end_line {
                continue;
            }
            // Cursor is inside this resource block — use its module_ref for completions
            module_ref = Some(resource.value.module_ref.value.clone());
            break;
        }

        let module_name = match module_ref {
            Some(m) => m,
            None => return Ok(None),
        };

        // Find the .gmod file: try workspace root first, then document directory as fallback.
        let search_root = match self.resolve_search_root(uri).await {
            Some(r) => r,
            None => return Ok(None),
        };
        let gmod_path = match find_gmod_file(&search_root, &module_name)? {
            Some(p) => p,
            None => return Ok(None),
        };

        // Parse the module to get its interface inputs
        let gmod_text = match std::fs::read_to_string(&gmod_path) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };
        let module = match parse_module_file(&gmod_text, &gmod_path.to_string_lossy()) {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };

        // Build completion items from interface inputs
        let items: Vec<CompletionItem> = module
            .interface
            .value
            .inputs
            .iter()
            .map(|inp| {
                let name = inp.value.name.value.clone();
                let detail = if inp.value.required {
                    "required".to_string()
                } else {
                    "optional".to_string()
                };
                CompletionItem {
                    label: name,
                    kind: Some(CompletionItemKind::FIELD),
                    detail: Some(detail),
                    ..Default::default()
                }
            })
            .collect();

        if items.is_empty() {
            return Ok(None);
        }
        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn hover(&self, params: HoverParams) -> LspResult<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = &params.text_document_position_params.position;

        // Get current document text
        let text = {
            let docs = self.documents.read().await;
            match docs.get(uri) {
                Some(t) => t.clone(),
                None => return Ok(None),
            }
        };

        // Extract the word at the cursor position. `position.character` is a UTF-16 code
        // unit offset per the LSP wire format (we negotiate no other encoding, so UTF-16
        // is the default); `extract_word_at_position` converts it to the `char` index it
        // needs internally.
        let word = extract_word_at_position(&text, position.line as usize, position.character);
        let word = match word {
            Some(w) => w,
            None => return Ok(None),
        };

        // Look up in governance metadata table
        let content = match governance_hover(&word) {
            Some(c) => c,
            None => return Ok(None),
        };

        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: content.to_string(),
            }),
            range: None,
        }))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> LspResult<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = &params.text_document_position_params.position;
        let uri_str = uri.as_str();

        // Only handle .gtpl files (module references live in templates)
        if !uri_str.ends_with(".gtpl") {
            return Ok(None);
        }

        // Get document text
        let text = {
            let docs = self.documents.read().await;
            match docs.get(uri) {
                Some(t) => t.clone(),
                None => return Ok(None),
            }
        };

        // Parse template AST
        let template = match parse_template_file(&text, uri_str) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };

        // Span uses 1-indexed line/char-count columns (see ast::span::Span); LSP position
        // is 0-indexed and its `character` is a UTF-16 code unit offset, so it must be
        // converted against the actual source line before comparing to the span's column.
        let cursor_line = position.line + 1;
        let line_text = text.lines().nth(position.line as usize).unwrap_or("");
        let cursor_col = utf16_offset_to_char_idx(line_text, position.character) as u32 + 1;

        // Check if cursor is on a module_ref attribute span
        for resource in &template.resources {
            let mod_span = &resource.value.module_ref.span;
            if cursor_line >= mod_span.start_line
                && cursor_line <= mod_span.end_line
                && cursor_col >= mod_span.start_col
                && cursor_col <= mod_span.end_col
            {
                let module_name = &resource.value.module_ref.value;
                let search_root = match self.resolve_search_root(uri).await {
                    Some(r) => r,
                    None => return Ok(None),
                };
                let gmod_path = find_gmod_file(&search_root, module_name)?;
                if let Some(path) = gmod_path {
                    // `Uri::from_file_path` percent-encodes the path and produces the
                    // correct Windows `file:///C:/...` form; a raw `format!("file://{}", ..)`
                    // (the previous approach) emitted an invalid URI for any path containing
                    // spaces, non-ASCII characters, or a Windows drive letter.
                    let target_uri = match Uri::from_file_path(&path) {
                        Some(u) => u,
                        None => return Ok(None),
                    };
                    return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                        uri: target_uri,
                        range: Range {
                            start: Position {
                                line: 0,
                                character: 0,
                            },
                            end: Position {
                                line: 0,
                                character: 0,
                            },
                        },
                    })));
                }
            }
        }

        Ok(None)
    }
}

impl Backend {
    /// Run parse + lint on the given file content and push publishDiagnostics.
    /// - `.gmod` files: parse errors + lint warnings/errors
    /// - `.gtpl` files: parse errors only (lint checks operate on ModuleDefinition)
    /// - Other extensions: no diagnostics emitted
    ///
    /// IMPORTANT: No println! here. Stdout belongs to the LSP transport.
    async fn publish_file_diagnostics(&self, uri: Uri, text: &str, version: Option<i32>) {
        let uri_str = uri.as_str();
        let ext = Path::new(uri_str)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        let mut diagnostics: Vec<Diagnostic> = Vec::new();

        match ext {
            "gmod" => {
                // Parse errors
                match parse_module_file(text, uri_str) {
                    Ok(module) => {
                        // Parse succeeded — run lint checks on the in-memory AST
                        let lint_diags = lint_module(&module);
                        for d in &lint_diags {
                            diagnostics.push(lint_diag_to_lsp(d, text));
                        }
                    }
                    Err(e) => {
                        diagnostics.push(parse_error_to_lsp(&e, text));
                    }
                }
            }
            "gtpl" => {
                // Parse errors only
                if let Err(e) = parse_template_file(text, uri_str) {
                    diagnostics.push(parse_error_to_lsp(&e, text));
                }
            }
            _ => {
                // No diagnostics for unsupported file types
            }
        }

        self.client
            .publish_diagnostics(uri, diagnostics, version)
            .await;
    }

    /// Resolve the directory to search for `.gmod` files: prefer the workspace root
    /// recorded at `initialize`, falling back to the parent directory of the document
    /// that triggered the request (`doc_uri`).
    async fn resolve_search_root(&self, doc_uri: &Uri) -> Option<PathBuf> {
        if let Some(root) = self.root_dir.read().await.clone() {
            return Some(root);
        }
        let doc_path = doc_uri.to_file_path()?;
        doc_path.parent().map(|p| p.to_path_buf())
    }
}

/// Search `root` recursively for a `.gmod` file matching `module_name`.
/// Returns the first match found, or None if not found or `root` doesn't exist.
fn find_gmod_file(root: &Path, module_name: &str) -> LspResult<Option<PathBuf>> {
    if !root.exists() {
        return Ok(None);
    }
    let target_filename = format!("{}.gmod", module_name);
    find_gmod_recursive(root, &target_filename, 0)
}

fn find_gmod_recursive(
    dir: &std::path::Path,
    target: &str,
    depth: usize,
) -> LspResult<Option<std::path::PathBuf>> {
    if depth > 5 {
        return Ok(None); // max depth guard
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(None),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path.file_name().and_then(|n| n.to_str()) == Some(target) {
                return Ok(Some(path));
            }
        } else if path.is_dir() {
            if let Some(found) = find_gmod_recursive(&path, target, depth + 1)? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// Convert a UTF-16 code unit offset — the unit `Position.character` uses under the
/// default (and here, only) negotiated `utf-16` position encoding — to the 0-indexed
/// Unicode scalar value (`char`) index within `line` that `ast::span::Span` and this
/// module's `chars()`-based scanning use internally.
///
/// Without this conversion, any line containing a character outside the Basic
/// Multilingual Plane (which takes two UTF-16 code units but one `char`) shifts every
/// subsequent column lookup on that line, breaking hover/goto-definition position
/// matching. Clamps to the end of the line if `utf16_offset` overruns it.
fn utf16_offset_to_char_idx(line: &str, utf16_offset: u32) -> usize {
    let mut utf16_count = 0u32;
    for (char_idx, ch) in line.chars().enumerate() {
        if utf16_count >= utf16_offset {
            return char_idx;
        }
        utf16_count += ch.len_utf16() as u32;
    }
    line.chars().count()
}

/// Convert a 0-indexed `char` index within `line` to the corresponding UTF-16 code unit
/// offset, for encoding diagnostic positions destined for the LSP wire format. Inverse of
/// [`utf16_offset_to_char_idx`].
fn char_idx_to_utf16_offset(line: &str, char_idx: u32) -> u32 {
    line.chars()
        .take(char_idx as usize)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

/// Extract the identifier word at the given 0-indexed line and UTF-16 `character` offset
/// (as sent by the LSP client — see [`utf16_offset_to_char_idx`]).
fn extract_word_at_position(text: &str, line: usize, utf16_character: u32) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let line_str = lines.get(line)?;
    let chars: Vec<char> = line_str.chars().collect();
    let pos = utf16_offset_to_char_idx(line_str, utf16_character).min(chars.len());

    // Scan left to find start of word
    let mut start = pos;
    while start > 0 && (chars[start - 1].is_alphanumeric() || chars[start - 1] == '_') {
        start -= 1;
    }
    // Scan right to find end of word
    let mut end = pos;
    while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
        end += 1;
    }
    if start == end {
        return None;
    }
    Some(chars[start..end].iter().collect())
}

/// Static lookup of governance metadata field descriptions for hover.
fn governance_hover(field_name: &str) -> Option<&'static str> {
    match field_name {
        "security_tier" => Some(
            "**security_tier** — Security classification of this module.\n\nAccepted values: `\"critical\"`, `\"high\"`, `\"medium\"`, `\"low\"`",
        ),
        "compliance_frameworks" => Some(
            "**compliance_frameworks** — Applicable compliance frameworks.\n\nExample: `\"soc2,pci-dss,hipaa\"`",
        ),
        "cost_tier" => Some(
            "**cost_tier** — Cost category of this module.\n\nAccepted values: `\"xl\"`, `\"l\"`, `\"m\"`, `\"s\"`, `\"xs\"`",
        ),
        "data_classification" => Some(
            "**data_classification** — Data sensitivity classification.\n\nAccepted values: `\"sensitive\"`, `\"internal\"`, `\"public\"`",
        ),
        "disaster_recovery_tier" => Some(
            "**disaster_recovery_tier** — Disaster recovery tier requirement.\n\nExample: `\"none\"`, `\"warm\"`, `\"hot\"`",
        ),
        "approval_required" => Some(
            "**approval_required** — Whether this module requires approver sign-off (EE only).\n\nAccepted values: `true`, `false`",
        ),
        _ => None,
    }
}

/// Extract the `Span` carried by span-bearing `ParseError` variants, or `None` for
/// `HclParse` (which wraps an opaque hcl-edit error with no span).
///
/// This is a local helper rather than a method on `ParseError` itself: `parser/error.rs`
/// is owned by a different workstream for this release, so adding an accessor there is
/// out of scope here (see final report for the cross-boundary note). Centralizing the
/// match here at least means the five identical span-extraction arms only need to be
/// written once, instead of once per caller.
fn span_of(e: &ParseError) -> Option<&crate::ast::span::Span> {
    match e {
        ParseError::MissingRequiredBlock { span, .. } => Some(span),
        ParseError::UnknownBlock { span, .. } => Some(span),
        ParseError::InvalidCaseLabel { span } => Some(span),
        ParseError::UnexpectedBlockType { span, .. } => Some(span),
        ParseError::MissingLabel { span, .. } => Some(span),
        ParseError::HclParse { .. } => None,
        // Carries file:line but no full Span; the diagnostic lands at file scope.
        ParseError::NestingTooDeep { .. } => None,
    }
}

/// Convert a 1-indexed (line, char-column) pair — as used throughout `ast::span::Span` —
/// to a 0-indexed LSP `Position`, converting the column from a `char` index to the UTF-16
/// code unit offset the wire format expects. `source` supplies the line text needed for
/// that conversion.
fn line_col_to_lsp_position(source: &str, line_1indexed: u32, col_1indexed: u32) -> Position {
    let line = line_1indexed.saturating_sub(1);
    let char_idx = col_1indexed.saturating_sub(1);
    let line_text = source.lines().nth(line as usize).unwrap_or("");
    let character = char_idx_to_utf16_offset(line_text, char_idx);
    Position { line, character }
}

fn lint_diag_to_lsp(d: &LintDiagnostic, source: &str) -> Diagnostic {
    let position = line_col_to_lsp_position(source, d.line, d.col);
    Diagnostic {
        range: Range {
            start: position,
            end: position,
        },
        severity: Some(match d.severity {
            LintSeverity::Error => DiagnosticSeverity::ERROR,
            LintSeverity::Warning => DiagnosticSeverity::WARNING,
        }),
        source: Some("graydr".to_string()),
        message: format!("[{}] {}", d.check, d.message),
        ..Default::default()
    }
}

fn parse_error_to_lsp(e: &ParseError, source: &str) -> Diagnostic {
    // HclParse carries no span; point to the start of the file.
    let position = match span_of(e) {
        Some(span) => line_col_to_lsp_position(source, span.start_line, span.start_col),
        None => Position {
            line: 0,
            character: 0,
        },
    };

    Diagnostic {
        range: Range {
            start: position,
            end: position,
        },
        severity: Some(DiagnosticSeverity::ERROR),
        source: Some("graydr".to_string()),
        message: e.to_string(),
        ..Default::default()
    }
}

pub fn run_lsp() {
    tokio::runtime::Runtime::new()
        .expect("failed to create tokio runtime for LSP")
        .block_on(async {
            let (service, socket) = LspService::new(|client| Backend {
                client,
                documents: Arc::new(RwLock::new(HashMap::new())),
                root_dir: Arc::new(RwLock::new(None)),
            });
            Server::new(tokio::io::stdin(), tokio::io::stdout(), socket)
                .serve(service)
                .await;
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── URI <-> filesystem path conversion (task: Windows / spaces) ─────────────────

    #[test]
    fn test_find_gmod_file_with_spaces_in_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("has spaces here");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("my_module.gmod"), "module \"my_module\" {}").unwrap();

        let found = find_gmod_file(dir.path(), "my_module").expect("find_gmod_file ok");
        assert!(
            found.is_some(),
            "expected to find my_module.gmod under a directory containing spaces"
        );
        assert_eq!(found.unwrap(), sub.join("my_module.gmod"));
    }

    #[test]
    fn test_uri_from_file_path_roundtrip_with_spaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("has spaces.gmod");
        std::fs::write(&path, "module \"x\" {}").unwrap();

        // Percent-encodes on the way out (e.g. "has%20spaces.gmod")...
        let uri = Uri::from_file_path(&path).expect("from_file_path");
        assert!(
            uri.as_str().contains("%20") || uri.as_str().contains("has spaces"),
            "expected percent-encoded (or literal) space in URI, got: {}",
            uri.as_str()
        );

        // ...and decodes correctly on the way back in, recovering the exact original path.
        // This is the operation `resolve_search_root`/`goto_definition` rely on; the old
        // `strip_prefix("file://")` implementation did not decode `%20` at all and would
        // have produced a path containing a literal "%20" segment that does not exist on
        // disk.
        let roundtrip = uri.to_file_path().expect("to_file_path");
        assert_eq!(roundtrip.as_ref(), path.as_path());
    }

    #[test]
    fn test_uri_from_file_path_percent_encoded_input_decodes() {
        // Simulate a client sending a percent-encoded URI directly (as opposed to us
        // constructing one via `Uri::from_file_path`), e.g. `file:///c%3A/Users/...` on
        // Windows, or any path containing a literal `%20`-worthy space.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a b.gmod");
        std::fs::write(&path, "module \"x\" {}").unwrap();

        // Built from the platform's own file URI rather than by string-pasting
        // the path after `file://`. On Windows a path is `C:\Users\…`, so the
        // hand-built form produced `file://C:\Users\…` — backslashes and no
        // third slash — which is not a valid file URI and failed to parse. The
        // point of the test is that a percent-ENCODED input decodes, so encode
        // the space on top of a correctly-formed URI.
        let base = Uri::from_file_path(&path).expect("path should convert to a file URI");
        let raw = base.to_string().replace("%20", " ").replace(' ', "%20");
        let uri: Uri = raw.parse().expect("uri should parse");
        let decoded = uri.to_file_path().expect("to_file_path should decode %20");
        assert_eq!(decoded.as_ref(), path.as_path());
    }

    // ── UTF-16 <-> char index conversion (task: position encoding) ──────────────────

    #[test]
    fn test_utf16_char_idx_roundtrip_ascii() {
        let line = "security_tier = \"low\"";
        for char_idx in 0..=line.chars().count() as u32 {
            let utf16 = char_idx_to_utf16_offset(line, char_idx);
            assert_eq!(utf16_offset_to_char_idx(line, utf16), char_idx as usize);
        }
    }

    #[test]
    fn test_utf16_char_idx_non_bmp_character() {
        // U+1F600 GRINNING FACE is 1 `char` but 2 UTF-16 code units (a surrogate pair).
        // A client reporting a position after the emoji sends a UTF-16 offset of 3 (2 for
        // the emoji + 1 for "a"), not a char index of 2.
        let line = "😀a";
        assert_eq!(line.chars().count(), 2);
        assert_eq!('😀'.len_utf16(), 2);

        // char index 0 ("😀") -> utf16 offset 0
        assert_eq!(char_idx_to_utf16_offset(line, 0), 0);
        // char index 1 ("a") -> utf16 offset 2 (past the surrogate pair)
        assert_eq!(char_idx_to_utf16_offset(line, 1), 2);
        // char index 2 (end of line) -> utf16 offset 3
        assert_eq!(char_idx_to_utf16_offset(line, 2), 3);

        // And the inverse: utf16 offset 2 (right after the emoji) is char index 1.
        assert_eq!(utf16_offset_to_char_idx(line, 2), 1);
        assert_eq!(utf16_offset_to_char_idx(line, 3), 2);
    }

    #[test]
    fn test_extract_word_at_position_after_non_bmp_character() {
        let text = "😀security_tier";
        // "security_tier" starts at char index 1, i.e. UTF-16 offset 2.
        let word = extract_word_at_position(text, 0, 2);
        assert_eq!(word.as_deref(), Some("security_tier"));
    }

    // ── extract_word_at_position / governance_hover negative paths ──────────────────

    #[test]
    fn test_extract_word_at_position_none_on_whitespace() {
        let text = "   ";
        assert_eq!(extract_word_at_position(text, 0, 1), None);
    }

    #[test]
    fn test_governance_hover_none_for_non_governance_word() {
        assert_eq!(governance_hover("not_a_real_field"), None);
        assert_eq!(governance_hover("module"), None);
    }

    // ── span_of / diagnostic position conversion ─────────────────────────────────────

    #[test]
    fn test_line_col_to_lsp_position_ascii() {
        // 1-indexed (line 2, col 5) in ASCII text -> 0-indexed (line 1, char 4).
        let source = "first line\nsecond line";
        let pos = line_col_to_lsp_position(source, 2, 5);
        assert_eq!(
            pos,
            Position {
                line: 1,
                character: 4
            }
        );
    }
}
