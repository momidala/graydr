# graydr Architecture

This document describes how graydr is put together: the compile pipeline and its
stages, the workspace split, the extension seam that separates the community
edition (CE) from a future enterprise edition (EE), the registry client↔server
contract, and the testing strategy that keeps the whole thing honest.

It is written against the source as of the 1.0 CE release. File paths are
relative to the repository root.

---

## 1. Two-crate workspace

The workspace (`Cargo.toml`, `resolver = "2"`) has two members:

| Crate | Path | Role |
|-------|------|------|
| `graydr` | `graydr/` | The compiler, CLI, formatter, linter, and LSP. Produces the `graydr` binary. This is the community edition. |
| `graydr-registry` | `graydr-registry/` | The module registry **server** (`axum`) with a filesystem-backed store. **Enterprise component** — excluded from the root workspace, absent from community distributions. |

The registry is not part of the community edition. `graydr-registry/` is
excluded from the root workspace (see the root `Cargo.toml`) and stripped from
the public mirror by `scripts/export-public.sh`, so a community checkout builds
and tests with the directory absent. `graydr` has no dependency on it in either
direction, which is what makes that possible.

In a community build, module and fragment resolution is filesystem-only via
`--include-path`; an `org/name@version` include is a compile error rather than
a silently skipped line. The seam for an edition that HAS a registry is the
public `RegistryBackend` trait on `CompileHooks`, whose community default is
`None`.

The split is deliberate: the compiler has no dependency on the server, and the
server has no dependency on the compiler's internals. The only thing they share
is a **wire contract** (URL shapes, headers, digest format, status-code
mapping), which is pinned by a dedicated integration test (see §5).

The reference modules (`modules/`) and examples (`examples/`) are data, not
crates; they are consumed by the compiler at runtime and by the test gates.

---

## 2. The compile pipeline

The compiler is split into a thin CLI adapter and a pure pipeline:

- `graydr/src/cli/compile.rs` — the adapter. It does file I/O (read template,
  read/merge properties, parse `-D` flags), resolves each resource's module via
  a hook, calls the pipeline, writes the output, prints warnings, and fires the
  post-compile hook. It contains **no** language semantics.
- `graydr/src/pipeline/` — the pure pipeline. Entry point `pipeline::compile`.
  No file I/O, no module resolution; it operates on already-parsed maps plus a
  `ResolutionSources` bundle and a `CompileHooks` reference.

### Stage map

The stages below map to `pipeline` submodules. Step numbers match the
`// ── Step N ──` comments in `graydr/src/pipeline/mod.rs`.

| Stage | What it does | Where |
|-------|--------------|-------|
| **Parse** | `.gtpl` / `.gmod` → typed, span-carrying AST. Done in the adapter before the pipeline runs. | `src/parser/`, `src/ast/` |
| **Resolve / scope** | Build a cross-cutting base context (provider, region-mapping, flattened properties, `-D`), then per-resource ingredients: module defaults, template bindings, and a **scoped** `ResolveContext` per resource enforcing precedence `CLI > properties > template binding > module default`. | `pipeline/scope.rs` (Steps 6-8) |
| **Dispatch** | For each resource, select one `CaseArm` per `case` block against that resource's scoped context, composing multiple case blocks (code concatenated, outputs/variables merged). | `resolver/dispatch.rs` via `pipeline/mod.rs` (Step 9) |
| **Output wiring** | Build each producer's output map (`producer.output → translated address`, substituting the `${resource_name}` token), rewrite `${producer.output}` references in consumer bindings, and record the references for implicit edges. | `pipeline/wiring.rs` (Steps 9.5-9.6) |
| **Dependency graph** | Build a `DependencyGraph` with nodes in template declaration order, add explicit `depends_on` edges and the **implicit** producer→consumer edges from output wiring, then topologically sort (cycle → `CircularDependency`). | `pipeline/assembly.rs` + `src/graph/` (Steps 10-11) |
| **Provider / region assembly** | Resolve each resource's provider and physical region (a resource that can't resolve either fails loudly), extract the `region_mapping` table, and group resources by provider + physical region in topo order. | `pipeline/assembly.rs` (Steps 12-14) |
| **Codegen** | For each group: run validation (collect-all; any error aborts), expand `.gfrag` includes, run Tera then `$variable` substitution, prepend a target-correct governance comment, and concatenate. | `src/codegen/mod.rs` via `pipeline/mod.rs` (Steps 15-16) |
| **Summary** | Build the `CompileSummary` (modules used, arms selected, redacted variable values) handed to the post-compile hook. | `pipeline/summary.rs` |

The pipeline returns a `CompiledArtifact { output, warnings, summary }`; the
adapter writes `output`, prints `warnings` to stderr, and fires the hook with
`summary`.

### Rendering order (a correctness/security invariant)

Inside codegen, each arm's code is rendered by `render_raw_code`
(`src/codegen/mod.rs`) in a fixed order: **Tera runs first** against an empty
context, then `$variable` substitution runs in a single left-to-right pass.
Because Tera runs before any value is injected, a resolved value that contains
Tera syntax can never be evaluated (no `get_env`-style exfiltration), and a
single pass means an already-substituted value is never re-scanned. IaC-native
`${...}` sequences are left untouched; literal braces can be escaped `\{\{` /
`\}\}`. See `docs/language-spec.md` §5.1.

### Provider → output target

The resolved `provider` value selects both the case arm and the governance
comment dialect (`comment_prefix` in `src/codegen/mod.rs`): `azure`/`bicep` →
`//`, everything else → `#`. By reference-module convention, `aws` emits
CloudFormation YAML, `azure` emits Bicep, and `gcp` emits Terraform (google).
graydr itself is format-agnostic — a module author supplies the target text.

---

## 3. The CE / EE extension seam

All behavior that an enterprise edition would want to override is funnelled
through three traits in `graydr/src/hooks/mod.rs`, bundled in a `CompileHooks`
struct the pipeline receives by reference:

| Trait | Purpose | CE default |
|-------|---------|------------|
| `ModuleResolver` | Turn a module name + include paths into `.gmod` source. | `FilesystemModuleResolver` (searches `--include-path` dirs). |
| `RegistryBackend` | Fetch module content / lifecycle by coordinate. | `Some(RegistryClient)` when `GRAYDR_REGISTRY_URL` is set, else `None`. |
| `PostCompileHook` | Receive the `CompileSummary` after a successful write. | `NoOpPostCompileHook`. |

`CompileHooks::default_ce()` wires the CE defaults. The pipeline and CLI never
name a concrete implementation beyond the default constructor, so an EE build
can supply its own resolver (e.g. a policy-enforcing registry), registry
backend, or post-compile hook (e.g. audit/telemetry) without touching pipeline
code. The integration tests exploit this seam too — e.g. `integration_wiring.rs`
supplies an in-memory `MapModuleResolver`.

---

## 4. Registry client ↔ server contract

This section describes the ENTERPRISE registry path. None of it is reachable in
a community build, where `CompileHooks::default_ce` supplies no backend.

The client lives in `graydr/src/registry/` (`client.rs`, `coord.rs`,
`checksum.rs`, `cache.rs`, `lifecycle.rs`) — it ships as library API for an
edition that wires it up, but the community CLI never constructs it. The server
lives in `graydr-registry/src/` (`routes.rs`, `handlers/`, `store/`,
`checksum.rs`, `model.rs`). The contract:

- **Coordinates** are `org/name@version` (`ModuleCoord`).
- **Integrity** — the server returns module content with an `x-module-sha256`
  header; the client recomputes SHA-256 over the bytes and rejects a mismatch.
  The local cache stores a checksum sidecar and re-verifies on read.
- **Auth (optional)** — when a token is configured (`GRAYDR_REGISTRY_TOKEN`),
  the client sends `Authorization: Bearer <token>`; it warns if the base URL is
  plaintext `http://`. No-auth servers are valid — a missing token is not an
  error.
- **Lifecycle** — modules move `active → deprecated → retired` (retired is
  terminal). Retired content returns `410 Gone`, which the client maps to a hard
  error that blocks compilation.

Because `RegistryClient` uses `reqwest::blocking`, it must not run inside a Tokio
runtime. The contract is enforced end-to-end by
`graydr-registry/tests/integration_contract.rs`, which starts the **real**
`graydr-registry` axum router on an ephemeral port (on its own runtime thread)
and drives it with the **real**, unmodified `RegistryClient` — no mocks on
either side. It lives on the registry side because the dependency may only
point that way: `graydr` must not depend on the registry, so the registry
dev-depends on `graydr` instead.

---

## 5. Testing strategy

graydr's correctness rests on two product-level gates that drive the **real**
entry point, not hand-built intermediate state:

1. **Golden-output guard** (`graydr/tests/integration_golden.rs`). Runs
   `run_compile` (via `CompileArgs` + `CompileHooks::default_ce()`) for
   `examples/web-app-stack.gtpl` and every module's `test_compile.gtpl`, across
   aws/azure/gcp, and asserts the output is **byte-identical** to a committed
   fixture under `graydr/tests/golden/`. Any unintended change to compiled output
   fails the test. Fixtures are regenerated only on a proven intentional change
   via `GRAYDR_UPDATE_GOLDEN=1`.

2. **Output-validity gates** (`integration_output_validity.rs`,
   `integration_modules_a.rs`, `integration_modules_b.rs`). Compile the example
   stack and every reference module for each provider and assert the output is
   valid for the target dialect: non-empty, no unresolved graydr cross-resource
   refs (`${net.vpc_id}` etc.), no leftover bare `$identifier` placeholders,
   target-correct comment syntax (Bicep has no `#` lines), and no malformed
   wired values.

Alongside these: `integration_wiring.rs` (cross-resource wiring end-to-end),
`integration_contract.rs` (registry wire contract), and focused suites for
parse/resolve/dispatch/graph/fmt/lint/lsp/fragment/cli/codegen/registry.

### Definition of done: test the real entry point

The root cause of the historically over-promising docs was features that were
"proven" by unit tests hand-building the compiler's intermediate state, while
the real entry point never produced that state. The standing rule for graydr:

> A feature's "works end-to-end" claim must be backed by a test that drives the
> real entry point — `run_compile` (or the CLI, or the real `RegistryClient`
> against the real router) — and asserts on real output. A unit test that
> hand-constructs the intermediate representation the compiler is *supposed to
> build* does not count as end-to-end evidence.

Concretely: cross-resource wiring is proven by compiling a template whose
consumer references a producer output and asserting the producer's translated
address appears in the emitted IaC — not by injecting a resolved value into a
context by hand. The golden guard and validity gates are the canonical pattern;
new features should extend them (or add a sibling gate) rather than rely on
inner-layer unit tests alone.
