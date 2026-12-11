# Changelog

All notable changes to graydr are documented here.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).
graydr uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [1.0.0] — 2026-12-11

First public release of the **community edition**: a compile-time preprocessor
that turns provider-neutral `.gmod` modules and `.gtpl` templates into native
CloudFormation (aws), Bicep (azure), and Terraform/google (gcp), with no
runtime and no graydr dependency in the compiled output. Ships a 10-module
reference library validated against the real provider tooling on all three
clouds, plus DX tooling (LSP, formatter, linter).

Scope: CE is the compiler and its extension hooks. Module and fragment
resolution is filesystem-only via `--include-path`. A hosted module registry is
an enterprise feature; `CompileHooks::registry_backend` is the public seam for
it and CE supplies none.

Correctness is guarded by 351 tests including a byte-identical golden-output
suite, per-provider output-validity gates that run cfn-lint / `bicep build` /
`terraform validate` over every emitted artifact, a two-instance gate that
compiles every reference module twice on every provider, a security-regression
gate over each attack class below, and a parser robustness harness. All gates
run in CI on Linux, macOS, and Windows.

### Security

- Author code can no longer read the compiling user's environment. Tera's
  `get_env` is refused, as are the non-deterministic `now` and `get_random`.
- `module = "…"` and fragment `include "…"` are contained to their include
  directory. Absolute paths, `..` components, and symlinks leaving the root are
  refused, and a fragment include must name a `.gfrag`. Previously an escape
  was an arbitrary-file-read oracle, because a parse error echoes the offending
  source line.
- A substituted value can no longer add structure to the emitted document: line
  breaks, the enclosing quote character, and unbalanced `{}`/`[]` are refused.
  A value could previously inject a complete IAM role at exit 0.
- Deeply nested input is refused rather than aborting the process. This covers
  the formatter as well as the compiler.
- Fragment expansion and template loops are bounded by depth, size, and total
  count, so neither can become a denial of service.
- A `sensitive = true` input reaching a template output is a hard error — a
  CloudFormation `Outputs:` value is readable by anyone who can call
  DescribeStacks.

### Fixed — silent wrong output, now compile errors

Each of these previously produced a wrong or incomplete artifact at exit 0.

- Using one module twice emitted duplicate CloudFormation logical IDs / Bicep
  symbolic names / Terraform addresses, and a parser kept only the last. All 30
  reference module arms now label objects per instance with `${resource_id}`,
  and colliding identifiers are refused at assembly.
- A compile resolving to more than one provider+region concatenated
  incompatible dialects into one artifact.
- Assembly grouping and case dispatch disagreed about the provider, emitting
  CloudFormation under a Bicep governance header.
- A typo'd `${producer.output}` reached the deployed IaC verbatim.
- An unresolvable `$variable` in a binding was dropped, letting the module
  default stand in for the value the user asked for. A literal `$` is now
  written `$$`.
- A validation rule comparing against a bare numeric literal answered by type,
  so `$port != 22` passed when the port WAS 22.
- A resource name that is illegal in a target dialect is refused; names are
  restricted to the intersection the three dialects accept.
- An include whose filename merely contained an `@` was misread as a registry
  coordinate and its content dropped.
- A self-referencing resource reported `cycle members: []` naming nothing.
- A malformed `-D` flag was silently discarded, so the compile proceeded
  without the override.

### Changed

- The module registry is an enterprise component. `graydr publish` is not in
  the CE CLI, no `GRAYDR_REGISTRY_*` variable affects a CE build, and an
  `org/name@version` include is a compile error rather than a silently skipped
  line. `graydr-registry` is excluded from the root workspace and absent from
  community distributions.
- One HCL parser. `hcl-rs` was a dependency solely so `hcl::edit::…` re-exported
  hcl-edit, and it re-exported a different version than the direct dependency —
  so `.gmod` and the formatter used 0.8 while `.gtpl` and `.gfrag` used 0.9.

### Compiler

- Full typed AST for `.gmod`, `.gtpl`, and `.gfrag` file types with
  span-preserving parser and per-node source positions
- Four-source variable resolution chain: module defaults → template
  parameters → properties files (YAML/JSON) → `-D` flags, with deep merge
  and missing=fail enforcement
- `evalexpr`-driven module validation rules, declared in the `.gmod`
  `validation {}` block, with configurable severity (error / warning / info)
- Compile-time case arm dispatch on one or more variables, with cross-resource
  output reference injection. A resolved value with no matching arm is a hard
  `NoMatchingArm` error — there is no fallback arm and no completeness warning
- `petgraph`-based dependency graph with topological sort, cycle detection,
  and per-provider-per-region assembly grouping
- Tera rendering pipeline with IaC-native `${}` passthrough and
  collect-all validation
- `.gfrag` fragment inliner with cycle detection and byte-range source map
  for error attribution; supports diamond-shaped include graphs
- Governance metadata block emitted as structured comments, with target-correct
  comment syntax (`//` for Bicep, `#` for CloudFormation/Terraform)
- Resource-scoped rendering: each resource resolves its bare inputs against its
  own bindings/defaults, so two resources may bind the same input differently
- Cross-resource output wiring that genuinely works: `${producer.output}`
  references resolve to provider-native addresses and induce implicit dependency
  edges, so resource declaration order does not matter
- CloudFormation multi-module assembly merges per-module `Resources:` sections
  into a single top-level mapping, so the compiled stack is one valid YAML
  document instead of duplicate keys that parsers silently drop
- Azure expression outputs are interpolation-wrapped, so wired references land
  in Bicep as live string interpolations (`'${vnet::subnet.id}'`) rather than
  string literals
- Template-level `outputs {}` blocks are emitted as a native outputs section in
  the compiled file — a CloudFormation `Outputs:` section (names CamelCased),
  Bicep `output` statements, or Terraform `output` blocks — with cross-resource
  references resolved to provider addresses and producer `$input` references
  substituted
- CLI subcommands: `compile`, `validate`, `fmt`, `lint`, `init module`,
  `init template`, `publish`, `lsp`, `version`
- Multi-file `--properties` merge (later files take precedence)
- `--include-path` flag is repeatable — multiple module directories without
  symlink workarounds

### Formatter and Linter

- `graydr fmt`: opinionated formatter for `.gmod`, `.gtpl`, and `.gfrag` files
  with `--check` mode for CI (exit 1 = would reformat, exit 2 = unparseable)
- `graydr lint`: standalone linter for `.gmod` files with a `--strict` mode.
  Five checks, all Warning severity, all single-module: `unused-input`,
  `unwired-output`, `empty-case-arm`, `missing-governance`, `missing-type`.
  There is no type checking — `missing-type` only notes that an input declared
  no `type` at all, and no check looks across module boundaries

### Registry — not in the community edition

The module registry is an enterprise component and ships no part of it here:
no server, no client, no `publish` subcommand. `CompileHooks::registry_backend`
is the public extension seam and CE supplies `None`.

### Language Server

- LSP server (`graydr lsp`) with stdio transport for editor integration,
  advertising four capabilities: full-text sync, completion, hover, and
  go-to-definition
- Diagnostics published on open/change/save: parse errors plus the five lint
  checks for `.gmod`, parse errors only for `.gtpl`, none for `.gfrag`
- Completion of a module's declared interface inputs, inside a `.gtpl`
  `resource` block
- Hover over a governance metadata field name, from a static description table
- Go-to-definition on a `.gtpl` `module = "..."` value, jumping to the matching
  `.gmod` under the workspace root

### VSCode Extension

- TextMate grammars for the three compiler file types (`.gmod`, `.gtpl`,
  `.gfrag`), plus a `.grule` grammar for standalone rule files (a syntax-only
  convenience — the compiler itself has no `.grule` support)
- LSP client integration — launches `graydr lsp` from `PATH` for diagnostics,
  completion, hover, and go-to-definition in the editor

### Reference Modules

- 10 production-ready reference modules with AWS, Azure, and GCP arms:
  `network`, `relational_db`, `object_storage`, `cache`, `load_balancer`,
  `dns`, `container_registry`, `kubernetes`, `secret_manager`, `queue` — all 10
  validated for all 3 providers (30 module×provider combinations)
- Every compiled output — each module standalone and the example stack, per
  provider — passes the real provider validator with zero errors: `cfn-lint`
  (aws), `bicep build` (azure), `terraform validate` (gcp). Deploy-grade
  details include two-AZ AWS networking (`!Cidr`/`!GetAZs`), Cloud SQL
  private-IP service networking, Application Gateway dedicated-subnet wiring,
  and KeyVault `tenant().tenantId`
- Module style guide covering naming conventions, multi-cloud interface
  design, governance metadata standards, fragment patterns, and a
  new-provider-arm walkthrough

### Quality Gates

- Byte-identical **golden-output guard** over the example stack and all 10
  reference modules × 3 providers, driving the real `run_compile` entry point
- Per-provider **output-validity gates** asserting compiled output is valid for
  its target dialect (no unresolved refs, no leftover placeholders, correct
  comment syntax)
- **Hard external-validator CI gates**: `cfn-lint`, `bicep build`, and
  `terraform validate` run over all 33 compiled outputs on every push
- Real client↔server **registry contract test** running the actual registry
  router against the actual client — no mocks on either side

### Documentation

- Architecture overview, language specification, authoring guides (modules,
  templates, fragments), module style guide, CLI reference, cross-resource
  reference guide, migration guide, and the regions/sizing ADR
- End-to-end example stack (`examples/web-app-stack.gtpl`) composing four
  reference modules across three clouds
