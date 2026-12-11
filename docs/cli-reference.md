# graydr CLI Reference

## Synopsis

```
graydr <SUBCOMMAND> [OPTIONS]
```

## Subcommands

| Subcommand       | Description                                         |
|------------------|-----------------------------------------------------|
| `compile`        | Compile a `.gtpl` template to IaC output            |
| `validate`       | Validate `.gmod`, `.gtpl`, or `.gfrag` files without compiling |
| `fmt`            | Format `.gmod`, `.gtpl`, or `.gfrag` files (or `--check`) |
| `lint`           | Lint `.gmod` files for rule/style violations        |
| `init module`    | Scaffold a new `.gmod` module file                  |
| `init template`  | Scaffold a new `.gtpl` template file                |
| `lsp`            | Start the Language Server Protocol server over stdio |
| `version`        | Print the graydr version string                     |

## Exit Codes

| Code | Meaning                                                                                       |
|------|-----------------------------------------------------------------------------------------------|
| 0    | Success                                                                                       |
| 1    | Error (parse error, validation error, compile error, missing file), or `fmt --check` found a file that needs reformatting |
| 2    | Usage error: no input files given to `validate` / `fmt` / `lint`, a file `fmt` could not read or parse, or a clap argument/subcommand error |

> **Note:** most error conditions exit 1 — `graydr validate` calls
> `std::process::exit(1)` directly, and `graydr compile` propagates
> `anyhow::Result<()>` through `main()`.
>
> Exit code 2 is reserved for "the command could not run as asked":
> `validate`, `fmt`, or `lint` invoked with no file arguments (e.g. a glob that
> matched nothing) prints `error: no input files given to 'graydr <cmd>' (check
> your glob/arguments)` and exits 2; `fmt`/`fmt --check` exits 2 when any file
> is unreadable or unparseable; and clap exits 2 for unknown subcommands or
> flags.
>
> `graydr fmt --check` distinguishes the two: exit **1** means "would reformat"
> (a normal CI finding), exit **2** means a file could not be parsed at all. A
> hard error wins over "needs reformatting" when both occur in one run.

---

## graydr compile

**Usage:** `graydr compile --template <PATH> [OPTIONS]`

Compiles a `.gtpl` template file by resolving all referenced modules (`.gmod`),
substituting variables, dispatching case arms, and writing the assembled IaC output.

### Flags

| Flag             | Value     | Required | Description                                                                                                                            |
|------------------|-----------|----------|----------------------------------------------------------------------------------------------------------------------------------------|
| `--template`     | PATH      | Yes      | Path to the `.gtpl` template file to compile.                                                                                          |
| `--include-path` | PATH      | No       | Directory to search for `.gmod` module files and `.gfrag` fragment files.                                                              |
| `-D`             | KEY=VALUE | No       | Override a variable value. Repeatable. For a given key, the **last** `-D` value wins. Takes precedence over all properties file values. An argument with no `=` (e.g. `-D region`) is **silently ignored** — no error, no value bound. |
| `--properties`   | FILE      | No       | YAML or JSON properties file. Repeatable. Files are deep-merged in declaration order; later files take precedence on key conflicts.     |
| `--output`       | FILE      | No       | Write compiled output to this file. If omitted, compiled output goes to stdout.                                                        |

### Variable Precedence

Variables are resolved from four sources. When the same key appears in more than one source,
the higher-priority source wins.

| Priority | Source                    | Notes                                                          |
|----------|---------------------------|----------------------------------------------------------------|
| 4 (lowest) | `gmod` default values   | `default = "..."` in `interface.inputs` declarations           |
| 3          | `.gtpl` input overrides | `inputs { key = "literal" }` in the resource block            |
| 2          | `--properties` files    | Deep-merged in declaration order; later file wins on conflict  |
| 1 (highest)| `-D` flags              | Repeatable; for a given key the last `-D` value wins           |

Any variable reference that cannot be resolved from these four sources is a **hard compile error**.
There is no fallback, no null, and no empty-string default. The variable name and file position
are included in the error message.

### Provider and region are required for every resource

Assembly groups resources by provider and physical region, so **every** resource
must resolve both — from its own `inputs`, a properties file, or a `-D` flag.
A resource that cannot fails loudly:

```
Error: resource 'net' has no resolvable 'region' — bind it in the resource inputs, a properties file, or a -D flag
```

(and the equivalent `... has no resolvable 'provider' ...`). When the module
dispatches on `case "provider"`, an unbound `provider` surfaces one step earlier
as `unresolved variable '$provider'` during case dispatch.

### Include paths are not searched recursively

`--include-path <DIR>` looks for `<DIR>/<module_name>.gmod` — it does **not**
descend into subdirectories. With the reference layout
(`modules/<name>/<name>.gmod`), pass one `--include-path` per module directory;
`--include-path modules` fails with `module '<name>' not found in any include
path`.

### Examples

**Multiple `-D` flags (last wins):**

```sh
graydr compile --template infra.gtpl -D provider=aws -D provider=azure
```

Result: `provider` resolves to `azure` (last `-D` wins).

**Multiple `--properties` files (later file wins on conflict):**

```sh
graydr compile --template infra.gtpl --properties base.yaml --properties prod.yaml
```

Result: values in `prod.yaml` take precedence over `base.yaml` on any conflicting key.

**Write output to file:**

```sh
graydr compile --template infra.gtpl --include-path ./modules --output main.tf
```

---

## graydr validate

**Usage:** `graydr validate <FILES...>`

Validates one or more `.gmod`, `.gtpl`, or `.gfrag` files by parsing and checking
structure. Does not compile or resolve cross-file dependencies.

- Accepts one or more file paths.
- Checks **every** file given, but reports only the **first** structural error in
  each file — parsing stops at the first problem per file, so a file may need
  more than one fix/re-run round trip.
- A file whose extension is not `.gmod`, `.gtpl`, or `.gfrag` is skipped with
  `warning: skipping unknown file type: <path>` and does **not** make the run
  fail (a run of only skipped files exits 0).
- Exits 0 if all files are valid; exits 1 if any file has errors or does not
  exist; exits 2 if no file arguments were given at all.

### Examples

```sh
graydr validate storage.gmod cdn.gmod infra.gtpl
```

---

## graydr init module

**Usage:** `graydr init module [--output FILE]`

Writes a `.gmod` scaffold to `FILE` (or stdout if `--output` is omitted).

The scaffold includes all required blocks (`metadata`, `interface`, `validation`, `generate`)
with placeholder `case` arms for at least two variable values and inline comments
explaining each block's purpose.

### Flags

| Flag       | Value | Required | Description                                    |
|------------|-------|----------|------------------------------------------------|
| `--output` | FILE  | No       | Write scaffold to file. Default: stdout.       |

### Example

```sh
graydr init module --output my_module.gmod
```

---

## graydr init template

**Usage:** `graydr init template [--output FILE]`

Writes a `.gtpl` scaffold to `FILE` (or stdout if `--output` is omitted).

The scaffold includes a `metadata` block, a `parameters` block, one placeholder
`resource` block, and an `outputs` block.

### Flags

| Flag       | Value | Required | Description                                    |
|------------|-------|----------|------------------------------------------------|
| `--output` | FILE  | No       | Write scaffold to file. Default: stdout.       |

### Example

```sh
graydr init template --output my_template.gtpl
```

---

## graydr fmt

**Usage:** `graydr fmt <FILES...> [--check]`

Formats graydr source files to their canonical form, rewriting them in place.
The intended inputs are `.gmod`, `.gtpl`, and `.gfrag`, but `fmt` does not check
the extension — it formats **any** file it can parse as HCL, and reports an error
(exit 2) for any file it cannot.

Every file is processed even if an earlier one fails, so a single bad file does
not hide the status of the rest of a CI run.

| Flag       | Value | Required | Description                                                                                     |
|------------|-------|----------|-------------------------------------------------------------------------------------------------|
| `--check`  | —     | No       | Do not rewrite; exit 1 if any file would change (`would reformat: <path>`), exit 2 if any file cannot be read or parsed. Use in CI to enforce format. |

### Examples

```sh
graydr fmt modules/network/network.gmod        # rewrite in place
graydr fmt --check modules/*/*.gmod examples/*.gtpl   # CI check, no rewrite
```

---

## graydr lint

**Usage:** `graydr lint <FILES...> [--strict]`

Lints one or more `.gmod` files against the typed AST. Five checks run, all of
them Warning severity:

| Check                | Flags                                                                 |
|----------------------|-----------------------------------------------------------------------|
| `unused-input`       | An interface input that no case arm references                        |
| `unwired-output`     | An interface output that no case arm maps                             |
| `empty-case-arm`     | A case arm whose `code` is empty                                      |
| `missing-governance` | A governance metadata field that is not set                           |
| `missing-type`       | An input declaration with no `type` attribute                         |

Diagnostics print as `file:line:col: warning: [check-name] message`. There is no
cross-module or type-mismatch analysis — the linter sees one parsed module at a
time.

| Flag       | Value | Required | Description                                                       |
|------------|-------|----------|-------------------------------------------------------------------|
| `--strict` | —     | No       | Exit non-zero for warnings in addition to errors (CI enforcement). Without it, a lint run with only warnings exits 0. |

### Example

```sh
graydr lint --strict modules/*/*.gmod
```

---

## graydr publish — not in the community edition

The module registry is an enterprise feature. The community edition compiles
from the filesystem: modules and fragments resolve from `--include-path`, and
there is no `publish` subcommand and no registry client.

An `include "org/name@1.2.0"` coordinate is therefore an error in CE, not a
silently skipped line:

```
Error: include 'org/name@1.2.0' (from network.gmod) is a registry module
coordinate, but no module registry is configured.
```

To share modules between projects in CE, point `--include-path` at a directory
you vendor or check out — the same way the ten reference modules under
`modules/` are consumed.

### Environment variables

| Variable                | Used by                | Meaning                                                                        |
|-------------------------|------------------------|---------------------------------------------------------------------------------|
No environment variable affects module resolution in the community edition.
`GRAYDR_REGISTRY_URL`, `GRAYDR_REGISTRY_ORG`, and `GRAYDR_REGISTRY_TOKEN` are
read only by the enterprise registry client and are ignored here — setting them
does not change what a CE build does.

---

## graydr lsp

**Usage:** `graydr lsp`

Starts the Language Server Protocol server over stdio for editor integration.
Intended to be launched by an editor's LSP client, not run interactively.

The server advertises exactly four capabilities — full-text document sync,
completion, hover, and go-to-definition — and each is deliberately narrow:

| Capability | Scope |
|------------|-------|
| Diagnostics | `.gmod`: parse errors, plus the five lint checks. `.gtpl`: parse errors only. `.gfrag` and every other extension: none. |
| Completion | `.gtpl` files only, and only inside a `resource` block — it offers the referenced module's declared interface inputs. |
| Hover | A static table of the governance metadata field descriptions (`security_tier`, `compliance_frameworks`, `cost_tier`, `data_classification`, `disaster_recovery_tier`, `approval_required`). Any other word returns nothing. |
| Go-to-definition | `.gtpl` files only, on a `module = "..."` value — jumps to the matching `<name>.gmod` found under the workspace root. |

There is no rename, formatting, references, or workspace-symbol support.

---

## graydr version

**Usage:** `graydr version`

Prints the graydr version string and exits 0. No flags.

### Example

```sh
graydr version
```

---

*CLI reference for graydr 1.0.0. Derived from `graydr/src/cli/args.rs`. Run `graydr --help` for built-in help text.*
