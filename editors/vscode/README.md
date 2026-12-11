# graydr for VSCode

Syntax highlighting and language-server support for graydr files (version 1.0.0).

## Requirements

The extension shells out to the `graydr` binary — it must be on your `PATH`.
On activation it runs `graydr version`; if that fails, the extension shows
"graydr: binary not found on PATH" and stops without starting the language
server. Syntax highlighting still works.

## Building

```bash
cd editors/vscode
npm install
node esbuild.js          # bundles src/extension.ts -> out/extension.js
```

Press <kbd>F5</kbd> in VSCode to launch an Extension Development Host with the
extension loaded. `node esbuild.js --production` produces the minified bundle
used for packaging.

## What you get

**Syntax highlighting** via TextMate grammars for `.gmod`, `.gtpl`, `.gfrag`,
and `.grule`. (`.grule` is a highlighting convenience for standalone rule files;
the compiler has no `.grule` support — module validation rules live in the
`.gmod` `validation {}` block.)

**Language server** — the extension launches `graydr lsp` over stdio. Its
features are narrower than the capability names suggest, so here is exactly what
they cover:

| Feature | Scope |
|---------|-------|
| Diagnostics | `.gmod`: parse errors plus the five lint checks (`unused-input`, `unwired-output`, `empty-case-arm`, `missing-governance`, `missing-type`). `.gtpl`: parse errors only. `.gfrag`: none. |
| Completion | `.gtpl` only, inside a `resource` block — completes the referenced module's declared interface inputs. |
| Hover | Governance metadata field names only (`security_tier`, `compliance_frameworks`, `cost_tier`, `data_classification`, `disaster_recovery_tier`, `approval_required`), from a static description table. Hovering anything else returns nothing. |
| Go-to-definition | `.gtpl` only, on a `module = "..."` value — opens the matching `<name>.gmod` found under the workspace root. |

Diagnostics are published on open, change, and save. There is no rename,
formatting, find-references, or workspace-symbol support — use `graydr fmt` from
the terminal for formatting.

## License

AGPL 3.0 — see the repository [`LICENSE`](../../LICENSE).
