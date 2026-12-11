# Known Issues

This document tracks the status of issues identified during the 2026-04-02 code
audit and the 2026-08-25 hardening pass, plus intentionally-deferred design
debt. It consolidates the historical `graydr-critical-bug-fixes.md` audit note
(now retired).

Each item records what the bug was and its **current, verified status**.
"FIXED" items were confirmed against the source and, where applicable, by
compiling real examples and re-running the external provider validators.

---

## Security (2026-08-25 hardening pass)

Until this pass, this document tracked correctness defects only and listed no
security findings at all. That was a gap in the document, not an absence of
findings. Every item below was reproduced against a real compile before being
fixed, and each now has a regression test in
`graydr/tests/integration_security.rs`.

**The trust model, stated plainly:** compiling a `.gmod` is not the same as
running it, and graydr now enforces that. But a module still contributes text
to infrastructure you will deploy. Review third-party modules the way you would
review a pull request against your infrastructure — the guarantees below stop a
module from reading your environment, escaping your include paths, or hanging
your build; they do not make an untrusted module's *infrastructure* safe.

### SEC-1 — Author code could read the environment via Tera `get_env` — FIXED

- **Was:** module/fragment code is rendered with Tera, and `Tera::one_off`
  registers the full builtin set. `{{ get_env(name="AWS_SECRET_ACCESS_KEY") }}`
  in any `.gmod` read the compiling user's environment straight into the emitted
  IaC, at exit 0. Because modules are registry-distributable, this made
  compiling a third-party module equivalent to running it.
- **Now:** `graydr/src/codegen/mod.rs::render_tera` builds a Tera instance with
  `get_env`, `now`, and `get_random` re-registered as stubs that record the
  attempt and fail the compile. `now`/`get_random` are refused for a second
  reason: a compiler whose regression guard is 33 byte-identical fixtures cannot
  let author code vary its output per run. Pure Tera — filters, testers,
  `range`, control flow — is unaffected.
- **Note on the old test:** `test_var_value_with_tera_syntax_not_evaluated` was
  correctly scoped and still passes; it proves a variable VALUE containing Tera
  syntax is never evaluated, which is a different (and real) property. Only its
  comment overstated the coverage.

### SEC-2 — Module and fragment paths could escape the include root — FIXED

- **Was:** `module = "..."` and fragment `include "..."` were joined onto an
  include root with no validation. `PathBuf::join` REPLACES the base when given
  an absolute path, so `module = "/etc/shadow"` discarded the include root
  outright; `../` walked out of the tree; and fragment includes had no extension
  restriction, so any file could be inlined verbatim into emitted IaC.
- **Not bounded by "it must parse":** a parse failure reports the offending
  source line verbatim, so a file that is NOT valid HCL disclosed its contents a
  line at a time through the error message. This was an arbitrary-file-read
  oracle, not merely an include-root escape.
- **Now:** `graydr/src/paths.rs::resolve_within` refuses absolute paths and `..`
  components lexically, requires the expected extension (`.gmod` / `.gfrag`),
  and confirms the canonicalized candidate is still inside the canonicalized
  root — so a symlink planted inside the root pointing outside it is caught too.

### SEC-3 — A value could inject new resources into the emitted document — FIXED

- **Was:** substituted values were pasted as raw text. A value containing a
  newline added STRUCTURE rather than a value: the audit repro appended a
  complete, valid `AWS::IAM::Role` (and GCP/Azure equivalents) to the compiled
  template at exit 0.
- **Now:** `check_substitution_safety` refuses a value containing a line break,
  or containing the quote character that encloses the substitution point (which
  would close the string early and leave the rest as syntax).
  A value with UNBALANCED `{}`/`[]` is refused too. Flow-style collections need
  no newline to escape a slot: `Tags: [{Key: env, Value: $name}]` with a value
  of `x}, {Key: Owner, Value: attacker` closes the mapping and opens a sibling.
  Balance rather than presence is the test, because a wired output legitimately
  arrives as `[!Ref NetSubnetA, !Ref NetSubnetB]`.
- **Deliberately NOT refused:** values that merely misparse in an unquoted YAML
  slot (`Prod: Primary #1`, `yes`, `0755`, a bare `key: value`). graydr
  substitution is textual by design — a wired `${producer.output}` arrives as
  provider IaC and must paste through untouched — so structural characters
  cannot be rejected wholesale. Distinguishing user data from
  compiler-generated IaC needs value provenance, which the flat resolve context
  does not carry (see the deferred typed-scope refactor below). **Quote the
  interpolation in the module** to make such values safe.
- **A literal `$` in a binding value is written `$$`.** Making unresolved
  references an error (BUG-12) would otherwise make every literal dollar — a
  password, a shell snippet, a regex — a hard failure.

### SEC-4 — Deeply nested input aborted the process — FIXED

- **Was:** `hcl::edit::parser::parse_body` is recursive descent with no depth
  limit. Around 418 nested blocks produced `fatal runtime error: stack
  overflow` and exit 134 — an abort, not a `ParseError`. It affected `compile`,
  `validate`, `lint`, and `fmt`, and a `.gmod` is parsed before any governance
  logic runs, so a registry module could halt any consumer's build.
- **Now:** `graydr/src/parser/depth.rs` pre-scans for bracket nesting and
  refuses beyond 128 levels before the parser sees the input. Brackets inside
  strings and comments do not count — but a quoted string is NOT opaque: HCL
  recurses into `${...}` and `%{...}` inside one, so interpolations are tracked
  as nested expression contexts and their brackets DO count. Skipping string
  contents wholesale was the first version of this check, and it left
  `a = "${` + 3000 brackets fully bypassable.

### SEC-5 — Fragment and template expansion were unbounded — FIXED

- **Was:** cycle detection does not bound a tree that has no cycle. Each level
  including the next ten times re-read and re-parsed the file every time and
  grew exponentially — measured, ~500 bytes of source at depth 6 had not
  finished after 60 seconds. Separately, Tera loops were uncapped: ~10 lines of
  author code rendered 15.5 MB across 1.2M lines in under two seconds.
- **Now:** fragment includes are capped at depth 32, 4 MB of expansion, and
  **2000 total expansions** — the count is the binding constraint, since a tree
  of depth 6 that fans out ten ways at each level keeps every chain short and
  every buffer small while performing a million file reads. `range()` is capped
  both per call and by a **cumulative budget across one render**, because a
  post-render byte cap cannot bound work that has already happened: two nested
  `range(end=9000)` burned 13s and 100MB before the size check could fire. A
  refusal fails the compile rather than being swallowed by `render_tera`'s
  deliberate pass-through of unparseable input.

### SEC-6 — Sensitive values in emitted output — PARTIALLY FIXED

`sensitive = true` on a module input is **not a general secrecy control**, and
it is worth being precise about what it now does and does not do.

**What it does now.** A template-level `outputs {}` entry whose value derives
from a sensitive input is a **hard compile error**. This is the case that
mattered: an outputs section is read far more widely than the template itself —
a CloudFormation `Outputs:` value is visible to anyone who can call
`DescribeStacks`, and it persists in stack metadata. Wiring a secret there was
a genuine escalation, and it used to compile at exit 0 with no warning.

The check needs no value provenance, which the flat resolve context cannot
supply. At wiring time the producer's output mapping has not yet had its
`$input` references substituted, so the mapping is read directly: if it names a
sensitive input of the producing module, the output derives from a secret
whatever the value turns out to be. Matching against resolved secret VALUES
instead would miss any value transformed on the way through — the failure mode
of a security check that reports success. See
`pipeline/wiring.rs::check_sensitive_template_outputs`, gated by
`integration_security.rs::a_sensitive_input_cannot_reach_a_template_output`.

**What it still does NOT do, by design.** A sensitive value is still emitted
into the artifact body in cleartext:

```yaml
Resources:
  MainDb:
    Properties:
      MasterUserPassword: hunter2-TOPSECRET    # still emitted
```

That is inherent to compiling IaC, not a graydr defect — Terraform,
CloudFormation, and Bicep all put the value in the template, and no compiler
fixes it by hiding it. **Use your provider's secret manager** (the
`secret_manager` reference module) and pass a reference rather than the secret.

**Still open, narrower:** `ResolveError::NoMatchingArm` prints its
`resolved_values` verbatim (`resolver/error.rs`), so a module dispatching a
`case` on a sensitive input leaks that value to stderr when no arm matches.
Redacting it needs sensitivity information at dispatch time, which that error
path does not currently carry.

**Also still open:** the flag has no effect on anything else — there is no
`NoEcho` emission for CloudFormation parameters, and no marking of Terraform
outputs as `sensitive`. Both are worth doing and neither is done.

### Parser stack unified — RESOLVED

`hcl-rs` was a dependency purely because `hcl::edit::…` re-exported hcl-edit,
and it re-exported 0.9 while the direct dependency pinned 0.8 — so two copies
were compiled in and `.gmod` plus `graydr fmt` used a different parser than
`.gtpl` and `.gfrag`. Dropped `hcl-rs`, depend on `hcl-edit 0.9` directly. The
33 byte-identical golden fixtures still match, which is the evidence that the
two versions agreed for every reference module and the example stack.

### Untrusted-input robustness — GUARDED ON STABLE

`graydr/tests/integration_robustness.rs` asserts that no byte sequence makes a
parse entry point panic or abort. It generates structure-aware input from the
grammar's tokens and byte-mutates valid sources, seeded so failures replay.

It is NOT coverage-guided — `cargo-fuzz` needs nightly and cannot run in this
stable CI matrix. `fuzz/README.md` documents pointing a real fuzzer at the same
entry points, and asks that findings come back as cases here.

It found a live defect on its first run: `graydr fmt` parses independently of
the compiler, so the nesting-depth guard on the three `parse_*_file` entry
points did not cover `format_source`, which still aborted the process on deeply
nested input. Fixed.

### `$var` followed by a `.` is resolved as a dotted path — OPEN (silent in output mappings)

- **Status:** the substitution regex accepts `$group.field` dotted references,
  so it cannot tell `$name.example.com` (a variable followed by a literal
  domain) from a dotted lookup of `name.example.com`. In a module `code` block
  this at least fails LOUDLY as an unresolved variable. In an output mapping it
  does not: that path is deliberately lenient, so the reference is emitted
  verbatim and `https://$name.example.com` reaches the artifact at exit 0.
- **Found by:** a fixture written for the SEC-6 test, which is how a
  non-obvious case surfaced.
- **Workaround:** place the variable where no `.` follows it
  (`https://example.com/$name`), or bind the full string as one input.
- **Follow-up (code):** the ambiguity is inherent to the sigil syntax — the fix
  is either an explicit delimiter for graydr references (which collides with
  IaC-native `${...}`) or making the output-mapping path as strict as the code
  path, so at least it fails loudly.

### Registry server exposure — RESOLVED FOR CE BY SCOPE

The module registry is an **enterprise component** and is not part of the
community edition. `graydr-registry/` is excluded from the root workspace and
stripped from the public mirror by `scripts/export-public.sh`, the `publish`
subcommand is gone from the CE CLI, and `CompileHooks::default_ce` supplies no
registry backend. A community build therefore contains no registry server, does
not construct a registry client, and reads no `GRAYDR_REGISTRY_*` variable.

This retires the CE-facing half of the concern rather than fixing the server:
the previously-documented posture (binds `0.0.0.0`, write routes open unless
`GRAYDR_REGISTRY_TOKEN` is set, plaintext-HTTP fetch, and an integrity checksum
set by the same server that returns the content — so it detects corruption, not
a hostile registry) is unchanged in the crate that remains in the internal
repo. Those must be addressed before the registry ships in any form, and the
release workflow no longer publishes it to crates.io.

**Fixed along the way — a CE silent-data-loss bug caused by the registry path.**
The coordinate detector (`^[^/]+/[^@]+@\d`) matched `sub/f@1.gfrag`, an
ordinary filename containing an `@`. A real file on disk was routed to the
registry, deferred, and its content dropped from the artifact at exit 0 with
only a stderr warning. Detection now excludes anything ending in `.gfrag` and
is anchored at both ends, and a genuine coordinate with no backend is a hard
error rather than an empty expansion — see
`fragment::tests::test_at_sign_in_a_filename_is_not_a_coordinate` and
`test_registry_coordinate_without_backend_is_an_error`.

---

## Resolved (verified fixed for 1.0)

### BUG-2 — `test_version_output` hardcoded the wrong version — FIXED

- **Was:** the CLI version test asserted a hardcoded version string that had
  drifted from `Cargo.toml`.
- **Now:** `graydr/tests/integration_cli.rs::test_version_output` compares
  against `env!("CARGO_PKG_VERSION")`, so it can never drift again.
  `graydr/Cargo.toml` is `version = "1.0.0"`.

### BUG-3 — Implicit dependency edges were dead code — FIXED

- **Was:** `DependencyGraph::add_implicit_edges` existed and was tested, but the
  compile path only added explicit `depends_on` edges, so a
  `${producer.output}` reference created no ordering.
- **Now:** the pipeline wires implicit edges. Each resolved
  `${producer.output}` reference in a consumer binding adds a producer→consumer
  edge before the topological sort, so declaration order no longer matters.
  See `graydr/src/pipeline/mod.rs` (Step 9.5/9.6 + Step 10) and
  `graydr/src/pipeline/wiring.rs` (`resolve_consumer_output_refs`,
  `add_implicit_edges`).
- **Verified by compiling:** compiling `examples/web-app-stack.gtpl` with the
  consumer (`db`) declared *before* the producer (`net`) still resolves
  `${net.vpc_id}` / `${net.subnet_ids}` and orders the output correctly.
  Covered by `graydr/tests/integration_wiring.rs`.

### BUG-4 — Duplicate resource names silently overwrote — FIXED

- **Was:** two resources with the same name silently overwrote each other in the
  resource/module maps, dropping one from the output.
- **Now:** `graydr/src/cli/compile.rs` returns
  `CompileError::DuplicateResource` before insertion when a resource name
  repeats.

### BUG-5 — GCP cross-resource output wiring produced malformed Terraform quoting — FIXED

- **Was:** the GCP arm's output value was written as a live HCL interpolation
  (`"${google_compute_network.main_network.id}"`), which the parser
  re-serialised with surrounding quotes/decor, and the label was hardcoded — so
  a consuming binding produced double-wrapped, dangling values like
  `private_network = " "${google_compute_network.main_network.id}""`.
- **Now:** the reference modules write Terraform output values as **escaped
  literals** using `$$` and the `${resource_name}` token, e.g.
  `vpc_id = "$${google_compute_network.$${resource_name}.id}"`. After HCL
  parsing this is the literal `${google_compute_network.${resource_name}.id}`,
  and `resolve_output_mapping` substitutes `${resource_name}` with the instance
  name. See `modules/network/network.gmod` (gcp arm) and
  `graydr/src/resolver/dispatch.rs::resolve_output_mapping`.
- **Verified by compiling:** GCP compile of `examples/web-app-stack.gtpl`
  emits `private_network = "${google_compute_network.net.id}"` — a single clean
  interpolation whose label matches the actually-emitted resource block. Pinned
  by `graydr/tests/integration_modules_a.rs` / `integration_output_validity.rs`.

### Bicep (`azure`) governance/comment syntax — FIXED

- **Was:** governance comments were hardcoded with `#` regardless of target,
  leaking invalid `#` lines into Bicep output.
- **Now:** `graydr/src/codegen/mod.rs::comment_prefix` emits `//` for
  `azure`/`bicep` and `#` for aws (CloudFormation) / gcp (Terraform).
- **Verified by compiling:** the azure compile prepends `// graydr governance
  metadata` and the output contains no `#`-prefixed lines
  (`integration_output_validity.rs`).

### Resource-name scoping (bare-input aliasing) — FIXED

- **Was:** a single flat resolve context meant a global bare-name alias (`$name`)
  held only one value, so multiple resources binding the same bare input
  rendered a wrong first-wins value.
- **Now:** the pipeline builds a **separate scoped context per resource**; bare
  input names resolve against that resource's own bindings/defaults. See
  `graydr/src/pipeline/scope.rs` (`build_scoped_context`,
  `collect_resource_defaults`, `collect_resource_bindings`) and the
  resource-scoping unit tests in `graydr/src/pipeline/mod.rs`.

### BUG-6 — Multi-module aws output repeated the top-level `Resources:` key — FIXED

- **Was:** every module's aws arm carries its own `Resources:` header (so a
  standalone module compile is a deployable template), and assembly concatenated
  the snippets verbatim — so a multi-module compile emitted one `Resources:`
  mapping per module. Duplicate top-level keys are invalid YAML; a parser keeps
  only the LAST mapping, silently dropping every earlier module's resources
  from a deploy.
- **Now:** `graydr/src/codegen/mod.rs::merge_cloudformation_resources` runs for
  the aws provider at assembly time: the first `Resources:` header is kept and
  subsequent ones dropped, merging all entries into a single section.
- **Verified by compiling:** the aws compile of `examples/web-app-stack.gtpl`
  parses as one YAML document whose single `Resources` mapping holds all six
  logical IDs from all four modules. Pinned by
  `integration_output_validity.rs::assert_cloudformation_single_document`.

### BUG-7 — Azure expression outputs rendered as Bicep string literals when wired — FIXED

- **Was:** azure output mappings exported bare Bicep expressions
  (e.g. `subnet_ids = "vnet::subnet.id"`). Consumers embed outputs inside
  single-quoted Bicep strings (`'$subnet_ids'`), so the wired value landed as
  the string LITERAL `'vnet::subnet.id'` — syntactically valid Bicep that
  deploys as garbage. The gcp arms never had this problem because their
  outputs are interpolation-wrapped (see BUG-5); azure was never given the
  same treatment.
- **Now:** all azure expression outputs across the 10 reference modules are
  exported interpolation-wrapped (`"$${vnet::subnet.id}"` → literal
  `${vnet::subnet.id}` after HCL parsing), so quoted embedding yields a live
  Bicep string interpolation: `'${vnet::subnet.id}'`. Literal outputs (port
  numbers, CLI command strings) stay plain. Convention documented in
  `docs/cross-resource-reference.md`.
- **Verified by compiling:** the azure compile of `examples/web-app-stack.gtpl`
  emits the wired subnet reference as `'${vnet::subnet.id}'` (as of the
  deployability pass this lands in the Application Gateway's dedicated-subnet
  id). Pinned by `integration_output_validity.rs::assert_wired_refs_native`.

### Reference modules — external-validator-complete — VERIFIED

All 33 compiled outputs (10 reference modules × 3 providers standalone, plus
the example stack per provider) pass the real provider validators with zero
errors: **cfn-lint** (aws), **bicep build** (azure), and **terraform
validate** (gcp). The deployability pass fixed: two-AZ AWS networking
(`!Cidr`-carved subnet CIDRs, `!GetAZs`-selected zones — ALBs, EKS clusters,
and RDS subnet groups all require ≥2 subnets in distinct AZs, and the old
`AvailabilityZone: $region` was never a valid AZ), the gcp subnetwork's
required `network` argument, Cloud SQL private-IP service networking (PSA
range + connection), the Azure PG server switched to public-access mode
(VNet injection needs a deployment-specific delegated subnet + private DNS
zone), the Application Gateway's dedicated subnet wired from the network
module, KeyVault `tenant().tenantId`, reserved `admin` usernames replaced,
and `Engine: redis` on ElastiCache. CI runs all three validators as **hard
gates** over every output (`output-validity-gate` job). Remaining
environmental caveats are deploy-context, not template validity: no
IGW/route table in the network module (internet-facing ALB traffic), and
globally-unique naming (S3 buckets, storage accounts, vaults) is the user's
input.

### BUG-8 — One module used twice emitted colliding identifiers — FIXED

- **Was:** 24 of the 30 reference module arms hardcoded the identifier of the
  object they emit (`NetworkVpc`, Bicep `vnet`, Terraform label `lb`). A second
  instance emitted the SAME identifier. In CloudFormation that is a duplicate
  YAML key, and a parser keeps only the last: instantiating all ten modules
  twice on aws emitted 28 resources of which a YAML parse kept 14. Exit 0.
- **Now:** every identifier position uses the `${resource_id}` token — the
  CamelCased alphanumeric form of the instance name, which is simultaneously a
  legal CloudFormation logical ID (those may not contain underscores),
  Terraform label, and Bicep symbolic name. `assemble_output` additionally
  refuses any identifier emitted by more than one block, so a third-party module
  with the same defect fails loudly instead of silently losing a resource.
- **Why no fixture caught it:** all 33 golden fixtures instantiate each module
  exactly ONCE. The gap was gate coverage, not gate strength.
  `graydr/tests/integration_multi_instance.rs` now compiles every module twice
  on every provider, and CI runs those outputs through the same external
  validators.

### BUG-9 — Multi-group compiles concatenated incompatible output — FIXED

- **Was:** group outputs were concatenated into one string. Two regions produced
  a document with two top-level `Resources:` keys (a parser keeps the last, so
  an entire region's stack vanished); two providers produced CloudFormation
  spliced onto Bicep. Both at exit 0.
- **Now:** a compile that resolves to more than one provider+region group is
  refused, listing the groups found. One compile emits one artifact in one
  dialect; compile once per target.

### BUG-10 — Grouping and dispatch disagreed about the provider — FIXED

- **Was:** assembly grouping resolved `provider` binding-first while dispatch
  resolved it CLI-first. `-D provider=aws` over a template binding
  `provider = "azure"` therefore grouped the output as Azure while dispatching
  the AWS arms — CloudFormation under a Bicep governance header, exit 0.
- **Now:** both resolve through the same render-time scoped context, so they
  agree by construction.

### BUG-11 — Typo'd cross-resource references were emitted verbatim — FIXED

- **Was:** `${net.vcp_id}` (a typo for `vpc_id`) passed straight through into
  the deployed IaC at exit 0, because any unmatched `${...}` was treated as
  IaC-native interpolation.
- **Now:** a `${a.b}` whose `a` names a DECLARED resource can only be a graydr
  reference, so failing to resolve one is an error. A `${...}` naming no
  declared resource is still passed through untouched, which is what keeps
  `${var.region}` and friends working.

### BUG-12 — An unresolvable binding silently fell back to the module default — FIXED

- **Was:** a binding value that looked like a variable but did not resolve
  yielded `None`, and the caller dropped the binding — so the module's own
  `default` stood in for the value the user explicitly asked for. This is the
  real mechanism behind what an external review reported as "inverted
  precedence"; the precedence chain itself was correct (see below).
- **Also:** a value mixing a literal and a reference (`"$net.name-first"`) was
  returned VERBATIM as a "complex expression". Render-time substitution is
  single-pass, so the un-substituted `$net.name` reached the output as text.
- **Now:** every `$variable` in a binding value is substituted, and one that
  does not resolve is an error naming the resource, input, and variable.

### BUG-13 — Numeric validation rules answered by type — FIXED

- **Was:** every resolved value binds to the evaluator as a string, so
  `$port != 22` compared `String("22")` against `Int(22)`, found them unequal
  BY TYPE, and passed. A deny-list guard silently protected nothing.
- **Now:** a comparison between a variable and a bare numeric or boolean literal
  is refused with an explanation. Binding numerically instead only moves the
  wrongness (`$mode != "0755"` would then compare `Int(755)` against
  `String("0755")` and pass), so neither binding is right for both and the
  unsound rule is refused rather than answered. Quote the literal to compare as
  text; two constants (`1 == 1`) still evaluate normally.

### BUG-14 — `${...}` in an output mapping was re-quoted — FIXED

- **Was:** a quoted string containing `${...}` parses as `Expression::String‑
  Template`, not `Expression::String`, and fell through to `Display` — which
  re-serialized it WITH its surrounding quotes. `vpc_id =
  "aws_vpc.${resource_name}.id"` yielded the value ` "aws_vpc.net.id"`, and a
  consumer emitted `vpc_ref = " "aws_vpc.net.id""`.
- **Now:** `expr_to_string_content` handles the variant directly. The `$$`
  escaping authors had been using as a workaround still produces the same clean
  value, so both spellings work.

### BUG-15 — Self-reference reported an empty cycle — FIXED

- **Was:** `add_explicit_edge` rejected self-edges but the implicit
  output-wiring path did not, so `${a.out}` inside resource `a` created a
  self-loop whose single-node SCC the cycle reporter filtered away — leaving
  `circular dependency detected; cycle members: []` at `0:0`, naming nothing.
- **Now:** reported by name. The cycle reporter also falls back to the node the
  sort stopped on rather than an empty list.

### BUG-16 — Malformed `-D` flags were silently discarded — FIXED

- **Was:** `filter_map` dropped any `-D` without `=`, so `-D provider aws`
  compiled with the override simply absent — exactly when the user is trying to
  change the output and believes they have.
- **Now:** an error. Repeating one key with different values warns.

### Resource names are now restricted — BEHAVIOR CHANGE

Resource names must match `[A-Za-z][A-Za-z0-9_]{0,63}`. Previously any HCL label
was accepted and pasted into the output as an identifier, so `my-net` emitted an
illegal Bicep symbolic name, `net.dot` an illegal Terraform label, and `réseau`
was invisible to the ASCII-only cross-resource reference regex — all at exit 0.
The grammar is the intersection of what the three dialects accept.

### Precedence chain — VERIFIED CORRECT

The four-layer precedence `CLI (-D) > properties > template binding > module
default` is enforced within each resource's scope. Confirmed by the precedence
unit tests in `graydr/src/pipeline/mod.rs` and by real compiles. Documented in
`docs/language-spec.md` §6.

**Re-verified 2026-08-25** against an external review that claimed a module
default could beat an explicit template binding. That claim did NOT reproduce:
all 48 combinations of the four layers were exercised and every adjacent pair
held. The reported symptom was real but had a different cause — an
*unresolvable* binding value was silently dropped, leaving the default standing
(BUG-12 above), which is now an error.

---

## Open / latent

### BUG-1 — Template-level `metadata` attributes are not parsed — OPEN (no functional impact today)

- **Status:** the module parser reads governance metadata attributes, but the
  **template** parser still returns `MetadataBlock { ..Default::default() }`
  without reading any attributes — see
  `graydr/src/parser/template.rs::parse_metadata` (~lines 97-116).
- **Why it is not observable today:** nothing in the compiler emits
  *template-level* governance metadata. The governance comment block is always
  built from the **first resource's module** metadata
  (`graydr/src/codegen/mod.rs::assemble_output`, which calls
  `format_governance_comment(&module.metadata.value, …)`). No code path reads
  `template.metadata` governance fields, so no data reaches the output to be
  lost.
- **Impact:** a `.gtpl` metadata block may declare `security_tier = "high"` etc.,
  and it is silently ignored — consistent with there being no feature that
  surfaces template-level governance. This is a latent gap, not an active
  data-loss bug.
- **Follow-up (code, not docs):** if template-level governance is ever surfaced
  in output, the template `parse_metadata` must first be taught to read
  attributes (mirror `graydr/src/parser/module.rs`). Filed here for follow-up;
  no code change was made as part of the documentation pass.

### `graydr validate` reports only the first error per file — OPEN (usability)

- **Status:** `run_validate` (`graydr/src/cli/validate.rs`) loops over every file
  given and keeps going after a failure, so *all files* are checked in one run.
  But each file is parsed by a `Result`-returning parser that returns on its
  first problem, so at most **one** error is reported per file.
- **Impact:** a file with three structural mistakes takes three
  fix-and-re-run cycles. Nothing is silently accepted — the exit code is still
  1 — it is purely a feedback-loop cost.
- **Follow-up (code):** collect-all parsing (accumulate a `Vec<ParseError>` per
  file, like the validation-rule pass already does) rather than early return.
  Documented as-is in `docs/cli-reference.md` and the authoring guides.

### `check_case_completeness` is dead code — OPEN (no user-visible effect)

- **Status:** `graydr/src/resolver/dispatch.rs` defines
  `check_case_completeness`, `CompletenessWarning`, and a
  `DispatchConfig { completeness_warnings }` toggle, all covered by unit tests —
  but no pipeline or CLI path ever calls it. Grep for the symbol: the only hits
  are its own definition, doc comment, and tests.
- **Impact:** there is no completeness *warning* anywhere in the product. An
  unmatched case value is a hard `NoMatchingArm` error, and an arm you never
  exercise is never flagged. Docs that promised warnings were corrected
  (`docs/module-authoring-guide.md`, `CHANGELOG.md`).
- **Follow-up (code):** either wire the check into the compile path (emitting
  real warnings, single-variable cases only — the multi-variable case is
  explicitly deferred in the function's own doc comment) or delete it. Shipping
  tested-but-unreachable code invites exactly the doc/behavior drift found here.

### LSP feature coverage is narrower than "completion, hover, definition" suggests — OPEN

- **Status:** `graydr/src/cli/lsp.rs` advertises four capabilities, each tightly
  scoped:
  - **Diagnostics:** `.gmod` → parse errors + the five lint checks; `.gtpl` →
    parse errors only; `.gfrag` and everything else → nothing at all.
  - **Completion:** `.gtpl` only, and only when the cursor sits inside a
    `resource` block — it offers that module's interface inputs.
  - **Hover:** a static table of the six governance metadata field
    descriptions. Any other identifier (input names, module names, case
    variables) returns nothing, in any file type.
  - **Go-to-definition:** `.gtpl` only, on a `module = "..."` value.
- **Impact:** an editor user gets much less than the feature names imply —
  notably no `.gfrag` diagnostics and no hover for anything an author actually
  writes. Scope is now stated explicitly in `docs/cli-reference.md` and
  `CHANGELOG.md`.
- **Follow-up (code):** at minimum publish parse diagnostics for `.gfrag`
  (`parse_fragment_file` already exists and `graydr validate` uses it), and
  extend hover beyond the governance table.

### Template `parameters {}` is parsed but inert — OPEN (latent)

- **Status:** the block is *required* by `graydr/src/parser/template.rs`
  (`missing required block 'parameters' in .gtpl`) and parsed into
  `ParametersBlock` / `ParameterGroup` / `ParameterDecl`, but no consumer reads
  those declarations. Resolution keys off dotted paths from properties files and
  `-D` flags.
- **Impact:** the declarations are documentation. `parameters {}` (empty)
  satisfies the parser; a binding to an **undeclared** group such as
  `"$nowhere.name"` compiles fine when the properties file supplies
  `nowhere.name`; and a declared key nobody supplies is not an error until
  something references it. So the block cannot be trusted as a schema — it can
  drift arbitrarily far from the properties files a template actually needs.
  Documented as required-and-documentary in `docs/language-spec.md` §3.2 and
  `docs/template-authoring-guide.md`.
- **Follow-up (code):** decide the intent — either validate bindings and
  properties against the declared parameter surface (making it a real schema),
  or drop the requirement. The current middle ground is the worst of both.

### `resolve_output_refs` regex can capture IaC-native interpolations — OPEN (latent, needs a hostile name)

- **Status:** `graydr/src/pipeline/wiring.rs` (`resolve_output_refs`, ~lines
  104-131) finds cross-resource references with the regex
  `\$\{([a-zA-Z_][a-zA-Z0-9_-]*)\.([a-zA-Z_][a-zA-Z0-9_.-]*)\}`, which matches
  **any** `${a.b}` — including Terraform's own `${var.region}`,
  `${aws_s3_bucket.foo.id}`, and friends. What saves it today is the lookup
  immediately after: a capture is only substituted when `producer.output` is a
  key in the producer output map, and a non-matching `${...}` is left verbatim.
- **Impact:** the guard is name-based, not syntactic. A template that names a
  resource `var` and whose module exports an output named `region` would make
  `${var.region}` a legitimate map key — and a consumer's genuine Terraform
  `${var.region}` interpolation would be silently rewritten to the producer's
  address. Same for a resource named after any Terraform resource type prefix.
  No reference module or example hits this, so there is no live bug.
- **Follow-up (code):** reserve or reject resource names that collide with
  IaC-native interpolation roots (`var`, `local`, `data`, `module`, `each`,
  `count`, provider resource-type prefixes), or distinguish graydr references
  syntactically instead of by lookup.

---

## Pre-existing tech debt

- **LintContext boundary guard dormant** — defined but not wired to the LSP. No
  current effect: CE lint checks operate on the typed AST, not raw heredoc
  content. Relevant when raw-source lint rules are added.

---

## Deferred / post-1.0 refactors

Tracked design debt intentionally left for after the 1.0 CE release. These are
not bugs — behavior is correct — but the internal model should be reworked.

- **Flat `HashMap<String, String>` context value model** — `ResolveContext`
  stores every resolved value in a single flat string→string map, and the
  compile pipeline compensates by building a SEPARATE per-resource
  `ResolveContext` so each resource's bare input names (`$name`,
  `$instance_class`, …) resolve against that resource's own bindings/defaults
  (see `graydr/src/pipeline/scope.rs` — `build_scoped_context`,
  `collect_resource_defaults`, `collect_resource_bindings`). This works and is
  covered by the golden guard, but the flat map is a leaky abstraction: values
  carry no type, no provenance (which layer bound them), and no scope, forcing
  precedence and resource-scoping to be re-implemented as map-layering in the
  pipeline rather than expressed by the value model itself. **Deferred fix:**
  replace the flat map with a typed per-resource scope (a value enum plus an
  explicit precedence-aware scope struct) so resource-scoped resolution is a
  first-class property of `ResolveContext` instead of pipeline bookkeeping.
  Deferred to post-1.0 because it is a cross-cutting rewrite of the resolver and
  its many call sites, out of scope for release hardening.
