# graydr Language Specification (1.0.0)

## 1. Overview

graydr is a compile-time text preprocessor for Infrastructure-as-Code files. It takes `.gmod` module definitions, `.gtpl` template orchestration files, and optional `.gfrag` code fragments, resolves variables from a four-source priority chain, dispatches to the correct provider arm via case statements, assembles the result, and writes the final IaC source file (Terraform HCL, Bicep, CloudFormation YAML, or any other text format). graydr has no runtime, no provider SDK, and no abstraction layer — it emits real provider code that is then fed directly to your IaC toolchain. The compiled output has no dependency on graydr; it is ordinary Terraform/Bicep/CloudFormation that you can read, audit, and version like any handwritten file.

---

## 2. File Types

### 2.1 `.gmod` — Module File

A module is the unit of provider-specific logic. It declares:
- What inputs it accepts (the interface)
- What outputs it exposes
- Validation rules
- One or more case dispatch blocks that emit IaC code for each provider arm

Use a module when you have a reusable infrastructure component (a storage bucket, a database, a network) that needs different IaC code per provider or per configuration axis.

### 2.2 `.gtpl` — Template File

A template orchestrates one or more modules into a deployable stack. It declares:
- Parameter groups that group related variables (a required block — see §3.2)
- Resource instances (each wired to a module)
- Cross-resource output references
- Template-level output declarations

Use a template when you need to compose multiple modules and wire their inputs and outputs together.

### 2.3 `.gfrag` — Fragment File

A fragment is a reusable snippet of raw IaC code that can be included into a case arm's `code` block via the `include` directive. It has no interface block, no validation, and no dispatch — it is raw text with optional graydr `$variable` references.

Use a fragment for boilerplate that repeats across multiple modules (tag blocks, common IAM policies, shared locals).

---

## 3. Grammar

The following grammar uses EBNF notation. Productions are derived directly from `graydr/src/ast/module.rs`, `graydr/src/ast/template.rs`, and `graydr/src/ast/fragment.rs`.

```ebnf
(* Top-level file types *)
graydr_file     ::= module_file | template_file | fragment_file

(* ─── Module file ─── *)
module_file     ::= "module" STRING_LABEL "{" module_body "}"
module_body     ::= metadata_block interface_block validation_block generate_block

metadata_block  ::= "metadata" "{" metadata_attr* "}"
metadata_attr   ::= ("description" | "version") "=" STRING
                  | ("security_tier" | "compliance_frameworks"
                    | "cost_tier" | "data_classification"
                    | "disaster_recovery_tier") "=" STRING
                  | "approval_required" "=" BOOL

interface_block ::= "interface" "{" inputs_block outputs_block "}"
inputs_block    ::= "inputs" "{" input_decl* "}"
input_decl      ::= IDENTIFIER "=" "{" input_attr* "}"
input_attr      ::= "required" "=" BOOL
                  | "sensitive" "=" BOOL
                  | "type"      "=" type_val
                  | "default"   "=" literal
(* `type` is presence-only: the parser records THAT an input declares a type,
   never which one, so any value parses and none is checked. *)
type_val        ::= STRING | IDENTIFIER

outputs_block   ::= "outputs" "{" output_decl* "}"
output_decl     ::= IDENTIFIER "=" "{" "}"

validation_block ::= "validation" "{" rule_decl* "}"
rule_decl        ::= "rule" STRING_LABEL "{" rule_attr* "}"
rule_attr        ::= "condition"     "=" STRING
                   | "error_message" "=" STRING
                   | "severity"      "=" severity_val
severity_val     ::= '"error"' | '"warning"' | '"info"'

generate_block  ::= "generate" "{" case_block+ "}"

(* case_block dispatches on one or more variable names *)
case_block      ::= "case" STRING_LABEL+ "{" case_arm+ "}"

(* Single-variable arm: bare IDENTIFIER is the key *)
(* Multi-variable arm: "arm" keyword followed by one STRING_LABEL per variable *)
case_arm        ::= IDENTIFIER "{" "code" "=" heredoc case_arm_outputs? "}"
                  | "arm" STRING_LABEL+ "{" "code" "=" heredoc case_arm_outputs? "}"
case_arm_outputs ::= "outputs" "{" output_mapping* "}"
output_mapping  ::= IDENTIFIER "=" STRING

(* ─── Template file ─── *)
template_file   ::= "template" STRING_LABEL "{" template_body "}"
template_body   ::= metadata_block parameters_block resource_instance* outputs_section

parameters_block  ::= "parameters" "{" parameter_group* "}"
parameter_group   ::= IDENTIFIER "{" param_decl* "}"
param_decl        ::= IDENTIFIER "=" "{" "}"

resource_instance ::= "resource" STRING_LABEL "{" resource_attr* "}"
resource_attr     ::= "module" "=" STRING
                    | "inputs" "{" input_binding* "}"
                    | "depends_on" "=" "[" STRING_LABEL* "]"
input_binding     ::= IDENTIFIER "=" STRING

outputs_section   ::= "outputs" "{" output_mapping* "}"

(* ─── Fragment file ─── *)
fragment_file   ::= "fragment" STRING_LABEL "{" "code" "=" heredoc "}"

(* ─── Lexical rules ─── *)
STRING_LABEL    ::= '"' [^"]* '"'        (* quoted string — used as block label *)
IDENTIFIER      ::= [a-zA-Z_][a-zA-Z0-9_-]*  (* unquoted identifier *)
STRING          ::= '"' [^"]* '"'        (* HCL quoted string, may contain $var references *)
BOOL            ::= "true" | "false"
heredoc         ::= "<<-EOT" NEWLINE raw_text NEWLINE "EOT"
literal         ::= STRING | BOOL | heredoc
```

### 3.1 Case Arm Syntax — Critical Note

> In the single-variable `case "variable_name" {}` form, each arm is a bare identifier: `aws { ... }`. In the multi-variable form (`case "provider" "engine" { ... }`), each arm uses the `arm` keyword followed by one string label per variable: `arm "aws" "aurora" { ... }`. The arm identifier form is a backward-compatible degenerate case of the label form. The parenthesized form `case ($var) {}` is **invalid HCL** — `hcl-edit` block labels accept only `StringLit | Identifier`. Do not use parentheses.

### 3.2 The `parameters {}` Block — Required but Documentary

Every `.gtpl` must contain a `parameters {}` block: the template parser requires
it and reports `missing required block 'parameters' in .gtpl` when it is absent.
The block may be empty (`parameters {}`).

Beyond that requirement, nothing consumes it. The declared groups and keys are
parsed into the AST and never read by the resolver: values come from properties
files and `-D` flags via the four-source chain (§6), keyed by their dotted path,
whether or not a matching `group { key = {} }` declaration exists. A binding
such as `"$undeclared_group.key"` compiles successfully as long as the value
resolves, and a declared key that is never supplied produces no error of its own.

Treat `parameters {}` as the template's **documented external contract** — the
place a reader learns which knobs a properties file is expected to set — not as
a validated schema.

---

## 4. Types and Literals

graydr uses HCL as its surface syntax. The following literal types appear in graydr files:

| Type      | Syntax                          | Example                          |
|-----------|---------------------------------|----------------------------------|
| String    | `"double-quoted"`               | `"us-east-1"`                   |
| Boolean   | `true` or `false`               | `required = true`               |
| Heredoc   | `<<-EOT` ... `EOT`              | Multi-line IaC code block        |

String values may embed:
- graydr variable references: `$variable_name` or `$group.field` — substituted at compile time
- IaC-native interpolation: `${expr}` — passed through untouched to the output file

The distinction is critical: `$bucket_name` is replaced by graydr during compilation; `${var.region}` is Terraform syntax that graydr leaves unchanged.

---

## 5. Variable References

graydr variables use the `$` sigil followed by an identifier:

```
$variable_name          # simple variable
$group.field            # dotted path — resolves group.field from a nested properties map
```

**Dotted paths** resolve nested keys from properties files. If a properties YAML file contains:
```yaml
primary_db:
  region: us-east-1
```
then `$primary_db.region` resolves to `us-east-1` at compile time.

**IaC-native interpolation** uses the `${...}` form and is **never** processed by graydr:
```
${var.region}               # Terraform-native — passed through
${aws_s3_bucket.name.id}    # Terraform resource reference — passed through
```

graydr's variable scanner identifies `$identifier` patterns and explicitly excludes any `$` immediately followed by `{`, so `${...}` expressions in heredoc code blocks are preserved verbatim in the output.

### 5.1 Author-Side Tera Expressions and Rendering Order

A case arm's `code` is also run through the [Tera](https://keats.github.io/tera/)
template engine, so a **module author** may use `{{ ... }}` expressions in the
code they write. Rendering happens in a fixed two-step order, and the order is a
correctness/security guarantee (`graydr/src/codegen/mod.rs::render_raw_code`):

1. **Tera runs first**, on the raw author code, against an **empty context**.
2. **`$variable` substitution runs second**, in a single left-to-right pass.

Because Tera runs *before* any `$variable` value is substituted, a resolved
value that happens to contain Tera syntax (e.g. a property whose value is
`{{ get_env(name="SECRET") }}`) is **never** evaluated by Tera — it is injected
only in step 2 and appears literally in the output. The single left-to-right
substitution pass likewise means an already-substituted value is never
re-scanned: if `$env` resolves to `logs-$region`, the trailing `$region` inside
the inserted value is not substituted again.

Brace handling:

- To emit **literal** `{{` / `}}`, escape them as `\{\{` / `\}\}` in the author
  code; the escape is shielded from Tera and restored afterwards.
- If the author code contains a `{{` that is **not** valid Tera (common in
  legitimate IaC), Tera parsing fails softly and the code passes through
  unchanged rather than aborting the compile.

---

## 6. Variable Resolution Chain

Variables are resolved from four sources in priority order (lowest to highest):

```
Priority (lowest → highest):
1. gmod default      — default = "value" in interface.inputs declaration
2. gtpl override     — inputs { key = "literal" } in resource block
3. properties files  — YAML or JSON files; deep-merged in declaration order
4. -D flags          — -D key=value on the CLI; repeatable; last value for a given key wins
```

```mermaid
graph LR
    A["gmod default<br/>(lowest priority)"] --> B["gtpl override"]
    B --> C["properties file(s)<br/>(deep-merged)"]
    C --> D["-D CLI flags<br/>(highest priority)"]
    D --> E["resolved value"]
```

**Missing = fail.** Any variable reference that cannot be resolved from these four sources is a **hard compile error** (`UnresolvedVariable`). There is no fallback, no null, no empty string. The variable name and source position are reported:

```
example.gmod:14:7: unresolved variable '$db_engine'
```

This is a deliberate v2 design choice: silent fallbacks were the primary source of production misconfigurations in v1.

### 6.1 Properties File Format

Properties files may be YAML or JSON. YAML:
```yaml
primary_db:
  size: XL
  region: us-east-1
provider: aws
```

JSON:
```json
{
  "primary_db": { "size": "XL", "region": "us-east-1" },
  "provider": "aws"
}
```

Nested keys are flattened to dotted paths before resolution: `primary_db.size = "XL"`.

Multiple `--properties` files are deep-merged in declaration order — later files win on key conflicts.

### 6.2 Region Mapping

The `region_mapping.*` namespace in properties files is a special translation table (not a regular variable). Keys with the `region_mapping.` prefix are extracted into a separate mapping table by `ResolveContext::extract_region_mapping()`:

```yaml
region_mapping:
  EAST: us-east-1
  EU: eu-west-1
```

The logical region `EAST` translates to `us-east-1` at compile time. This table is kept separate from the variable resolution context.

### 6.3 `provider` and `region` Are Required for Every Resource

`provider` and `region` are ordinary variables — they have no reserved grammar,
no implicit injection, and no special resolution rules. But assembly groups
resources by provider and physical region before codegen, so **every resource
must resolve both**, from any layer of the chain (resource `inputs`, a
properties file, or a `-D` flag). A resource that resolves neither fails the
compile:

```
Error: resource 'net' has no resolvable 'provider' — bind it in the resource inputs, a properties file, or a -D flag
Error: resource 'net' has no resolvable 'region' — bind it in the resource inputs, a properties file, or a -D flag
```

(`CompileError::UnresolvableProvider` / `UnresolvableRegion` in
`graydr/src/pipeline/error.rs`, raised from `pipeline/assembly.rs`.) When the
module dispatches on `case "provider"`, an unbound `provider` is caught one step
earlier, as `unresolved variable '$provider'` during case dispatch.

The practical consequence: a properties file for a stack normally sets
`provider` and `region` at the top level, as `examples/aws.yaml` does.

---

## 7. Case Statement

The `case` statement dispatches to one arm based on the resolved value of one or more variables. The selected arm's `code` block is rendered into the output.

```hcl
generate {
  case "provider" {
    aws {
      code = <<-EOT
        # AWS-specific Terraform here
      EOT
    }
    azure {
      code = <<-EOT
        # Azure-specific Bicep here
      EOT
    }
  }
}
```

**Dispatch semantics:**
1. The variable names in `case STRING_LABEL+ {}` are resolved via the variable resolution chain.
2. The resolved value(s) are matched against the arm keys.
3. The first arm whose key(s) exactly match the resolved value(s) is selected.
4. If no arm matches, a hard compile error (`NoMatchingArm`) is raised.

**No fallback / no default arm.** Every case must have a matching arm for the resolved variable value, or compilation fails.

### 7.1 Multi-Variable Dispatch

When dispatching on multiple variables simultaneously, use the multi-variable form:

```hcl
case "provider" "engine" {
  arm "aws" "aurora" {
    code = <<-EOT
      # AWS with Aurora engine
    EOT
  }
  arm "azure" "sqlserver" {
    code = <<-EOT
      # Azure with SQL Server engine
    EOT
  }
}
```

**HCL structure:** The arm identifier is the literal keyword `arm` and the variable values are HCL block labels. This is required because HCL block labels accept only `StringLit | Identifier` — the `arm "aws" "aurora"` form is an identifier (`arm`) followed by two string labels (`"aws"`, `"aurora"`), which is valid HCL. Expressions like `"aws" = { ... }` (attribute form) are invalid inside HCL block bodies; the identifier keyword `arm` is required.

**Single-variable backward compatibility:** In the single-variable form, the arm identifier is the matching value directly (`aws { }`, `azure { }`). This is the degenerate case where the arm keyword is the value itself, which is valid HCL identifier syntax. The parser treats empty labels as the single-element case: `keys = [ident]`.

---

## 8. Output References

Modules declare output names in their `outputs {}` block within each case arm.
The output value is a provider-native reference expression, emitted into the
consuming resource verbatim — with exactly one exception: the literal token
`${resource_name}` is substituted with the **instance name** of the resource
being emitted (`resolve_output_mapping` in `graydr/src/resolver/dispatch.rs`). Nothing
else in the value is interpreted by graydr.

Because a `.gmod` case arm is HCL, a value that must survive as a literal
`${...}` in the output (a Terraform interpolation) has to be **escaped** as
`$${...}` — HCL collapses `$${` to a literal `${`. Combined with the
`${resource_name}` token (written `$${resource_name}` so it too survives HCL
parsing), a Terraform output mapping looks like:

```hcl
gcp {
  code = <<-EOT
    resource "google_compute_network" "${resource_name}" {
      name = "$name"
    }
  EOT
  outputs {
    # Parses to the literal ${google_compute_network.${resource_name}.id},
    # then ${resource_name} is replaced with the resource's instance name.
    vpc_id = "$${google_compute_network.$${resource_name}.id}"
  }
}
```

For CloudFormation (aws), output values are plain strings that reference the
code block's own logical ID and need no escaping, e.g. `vpc_id = "!Ref NetworkVpc"`.
For Bicep (azure), expression outputs are wrapped in an escaped interpolation so a
consumer's single-quoted embedding yields a live string interpolation,
e.g. `vpc_id = "$${vnet.id}"`. See `docs/cross-resource-reference.md` for
per-provider patterns.

### 8.1 Cross-Resource Wiring in Templates

When a template wires two resource instances, the consuming resource references the producing resource's output using the `${producer_name.output_name}` syntax in the template's `inputs {}` block:

```hcl
resource "app_storage" {
  module = "storage"
  inputs {
    bucket_name = "$app.name"
    region      = "$primary.region"
  }
}

resource "app_database" {
  module = "database"
  inputs {
    db_name        = "$app.name"
    dependency_ref = "${app_storage.bucket_url}"   # output reference
  }
}
```

The `${app_storage.bucket_url}` reference is resolved by graydr from the
producer's selected arm: its `bucket_url` output value (after `${resource_name}`
substitution) is folded into `app_database`'s scoped bindings before rendering,
so the consumer's code renders the producer's translated address.

**Declaration order does not matter.** Each such reference also adds an implicit
`producer → consumer` edge to the dependency graph, and resources are emitted in
topological order. A consumer may be declared before its producer; the reference
still resolves and the emitted output is correctly ordered (verified by
compiling the example stack with the consumer declared first). Only a genuine
cycle (A → B → A) is an error — `CircularDependency`. There is no
"forward reference" error.

### 8.2 Template-Level Outputs Emission

The template's `outputs {}` block is resolved with the same machinery and
**emitted as a native outputs section** appended to the compiled file:

- **aws** — a CloudFormation `Outputs:` section. Output logical IDs must be
  alphanumeric, so snake_case names are CamelCased (`vpc_id` → `VpcId`); the
  original name is preserved in a trailing comment.
- **azure** — Bicep `output <name> string = '…'` statements; a resolved
  reference renders as a live string interpolation.
- **gcp** — Terraform `output "<name>" { value = "…" }` blocks.

`$input` references embedded in a producer's output-mapping value (e.g. a CLI
command string) are substituted against the producer's own resolved inputs at
emission time. Group scoping: an output referencing resources is emitted in the
assembly group containing all of them; a literal output is emitted once, in the
first group; an unrecognized provider gets no outputs section. A reference to
an output the dispatched arm does not map is emitted unresolved and produces a
compile warning.

---

## 9. Governance Metadata

The `metadata {}` block in both `.gmod` and `.gtpl` files supports the following governance fields in addition to `description` and `version`:

| Field                   | Type    | Description                                          |
|-------------------------|---------|------------------------------------------------------|
| `security_tier`         | string  | Security classification (e.g., `"high"`, `"low"`)  |
| `compliance_frameworks` | string  | Comma-separated list (e.g., `"SOC2,PCI-DSS"`)       |
| `cost_tier`             | string  | Cost classification (e.g., `"premium"`, `"standard"`) |
| `data_classification`   | string  | Data sensitivity (e.g., `"confidential"`, `"public"`) |
| `disaster_recovery_tier` | string | DR classification (e.g., `"tier1"`, `"tier3"`)      |
| `approval_required`     | boolean | Whether deployment requires manual approval          |

Governance fields are carried to the compiled output as a comment block prepended to the generated IaC:

```
# graydr governance metadata
# security_tier: high
# compliance_frameworks: SOC2,PCI-DSS
# cost_tier: premium
# data_classification: confidential
# disaster_recovery_tier: tier1
# approval_required: true
```

In community tier, these fields are informational only — graydr does not enforce approval gates or compliance checks at compile time.

---

## 10. Module Fragments

Fragments allow reusable IaC snippets to be included into a case arm's `code` block.

### 10.1 Include Directive

```
include "path/to/snippet.gfrag"
include "subfolder/tags.gfrag"
```

The path of an `include` written **in a case arm** is resolved against the include search directories specified by `--include-path` on the CLI (first match wins). An `include` written **inside a fragment** is resolved only against that fragment's own directory — nested includes do not re-consult `--include-path`.

Expansion happens during codegen, on the selected arm's code string, and the inlined text is substituted before variable substitution runs — so `$variable` references inside the fragment resolve using the same context as the enclosing arm. The expanded text is never re-parsed as HCL; it is output text.

### 10.2 Deferred Registry Form

```
include "org/name@1.2.0"
```

Registry coordinate includes (a path containing `/` and `@`) are resolved when a registry is
configured (`GRAYDR_REGISTRY_URL`): the compiler fetches the module over HTTP, verifies its SHA-256
integrity, checks lifecycle (`retired` is a hard error), and inlines it — this works in the community
edition. When no registry is configured, the include line is dropped from the output and the compiler
emits a `deferred — registry not available in community tier` warning; compilation continues.

### 10.3 Cycle Detection

Fragment includes support transitive includes. Circular include chains (A includes B includes A) are a hard compile error (`FragmentError::CircularInclude`). Cycle detection uses an active call stack (not a visited set), so diamond dependencies (two paths to the same fragment) are permitted — the fragment is included once per include site.

### 10.4 Source Maps

When a compilation error occurs inside an included fragment, graydr reports the error at the fragment file and line, not at the `include` site. A source map tracks byte ranges in the expanded content back to their origin file and line offset.

---

## 11. Error Reference

Compile, parse, and validation failures exit with code 1. Exit code 2 is
reserved for usage failures (no input files given to `validate`/`fmt`/`lint`, an
unreadable/unparseable file under `fmt`, or a clap argument error) — see
[`cli-reference.md`](cli-reference.md#exit-codes). Most error messages include
the file and position in `file:line:col` format; `HclParse` is the exception.

### 11.1 Parse Errors (`graydr/src/parser/error.rs`)

| Error Name             | Trigger Condition                                                      | Message Format                                              |
|------------------------|------------------------------------------------------------------------|---------------------------------------------------------------------|
| `HclParse`             | The file is not valid HCL                                              | `HCL parse error in <file>: <hcl-edit diagnostic>` — a multi-line caret diagram, see below |
| `MissingRequiredBlock` | A required block is absent (`.gmod`: `metadata`, `interface`, `validation`, `generate`; `.gtpl`: `metadata`, `parameters`, `outputs`) | `storage.gmod:1:1: missing required block 'interface' in .gmod` |
| `UnknownBlock`         | An unrecognized block name appears where a known block is expected (this also covers a wrong top-level block, e.g. a v1 `provider "aws" {}`) | `storage.gmod:12:3: unknown block 'config'`                         |
| `InvalidCaseLabel`     | A `case` block label is not a quoted string variable name              | `storage.gmod:20:5: case block label must be a quoted string variable name` |
| `UnexpectedBlockType`  | The top-level block type is not `module`, `template`, or `fragment`    | `storage.gmod:1:1: expected block type 'module', 'template', or 'fragment', found 'provider'` |
| `MissingLabel`         | A block requiring a quoted string label has none                       | `storage.gmod:8:3: block 'rule' requires a quoted string label`     |

An `HclParse` failure carries `hcl-edit`'s own rendered diagnostic rather than a
graydr `Span`, so it prints as several lines:

```
HCL parse error in storage.gmod:  --> HCL parse error in line 2, column 34
  |
2 |   metadata { description = "VPC" version = "1.0.0" }
  |                                  ^---
  |
  = invalid block body; expected `}`, newline or identifier
```

(That example is the single most common authoring mistake: HCL block bodies take
**one attribute per line**.)

### 11.2 Resolve Errors (`graydr/src/resolver/error.rs`)

| Error Name              | Trigger Condition                                                        | Message Format                                                    |
|-------------------------|--------------------------------------------------------------------------|---------------------------------------------------------------------------|
| `UnresolvedVariable`    | A `$variable` reference cannot be resolved from any source               | `storage.gmod:14:7: unresolved variable '$db_engine'`                    |
| `MissingRequiredInput`  | A required module input is not wired in the template                     | `web.gtpl:22:5: required input 'bucket_name' of module 'storage' is not wired in template` |
| `UnknownInput`          | A template wires an input name that the module does not declare          | `web.gtpl:23:5: module 'storage' has no input named 'tier'`              |
| `ValidationFailed`      | A validation rule's condition evaluates to false                         | `storage.gmod:18:5: validation rule 'password_not_empty' failed: db_password must not be empty` |
| `InvalidCondition`      | A validation rule condition is not a valid expression                    | `storage.gmod:18:5: invalid condition expression in rule 'check': unexpected token` |
| `PropertiesLoadError`   | A properties file cannot be read or parsed                               | `failed to load properties file 'prod.yaml': invalid YAML at line 3`     |
| `NoMatchingArm`         | No case arm matches the resolved variable value(s)                       | `network.gmod:26:5: no matching arm for case on ["provider"] = ["ibm"]; tried arms: [["aws"], ["azure"], ["gcp"]]` |
| `CircularDependency`    | A cycle is detected in the resource dependency graph                     | `web.gtpl:10:3: circular dependency detected; cycle members: ["storage", "database", "storage"]` |
| `UnknownDependency`     | A `depends_on` entry references a resource name that does not exist      | `web.gtpl:15:5: resource 'database' has unknown dependency 'cache' in depends_on` |
| `SelfDependency`        | A resource lists itself in `depends_on`                                  | `web.gtpl:15:5: resource 'database' cannot depend on itself`             |

### 11.3 Compile / Pipeline Errors (`graydr/src/pipeline/error.rs`)

These wrap a resolve error with the stage that raised it, or report a
pipeline-level failure of their own. The CLI prints the outer message followed by
its `Caused by:` chain.

| Error Name             | Trigger Condition                                                      | Message Format                                                     |
|------------------------|------------------------------------------------------------------------|---------------------------------------------------------------------|
| `UnresolvableProvider` | A resource resolves no `provider` value (§6.3)                          | `resource 'net' has no resolvable 'provider' — bind it in the resource inputs, a properties file, or a -D flag` |
| `UnresolvableRegion`   | A resource resolves no `region` value (§6.3)                            | `resource 'net' has no resolvable 'region' — bind it in the resource inputs, a properties file, or a -D flag` |
| `DuplicateResource`    | Two `resource` blocks in one template share a name                      | `duplicate resource name "net" in template — resource names must be unique` |
| `Dispatch`             | Case dispatch failed for a resource; wraps a resolve error              | `dispatching case for resource net` + `Caused by:` chain            |
| `DependencyEdge`       | An explicit `depends_on` edge could not be added                        | `adding dependency edge for resource db` + `Caused by:` chain       |
| `TopoOrder`            | The dependency graph could not be sorted (cycle)                        | `resolving topological order` + `Caused by:` chain                  |
| `Grouping`             | Resources could not be grouped by provider and region                   | `grouping resources by provider and region` + `Caused by:` chain    |
| `Assembly`             | Codegen/assembly failed for a provider+region group                     | `assembling output for provider=aws region=us-east-1` + `Caused by:` chain |

### 11.4 Fragment Errors (`graydr/src/fragment/mod.rs`)

| Error Name                     | Trigger Condition                                                  | Message Format                                                      |
|--------------------------------|--------------------------------------------------------------------|---------------------------------------------------------------------|
| `FileNotFound`                 | An `include "path"` target is not found in any include path        | `fragment file not found: 'sub/inner.gfrag' (included from simple.gmod)` |
| `CircularInclude`              | A fragment include chain forms a cycle                             | `circular fragment include detected; cycle: a.gfrag -> b.gfrag -> a.gfrag` |
| `ParseError`                   | An included `.gfrag` file does not parse                           | `fragment parse error in '<file>': <parse error>`                   |
| `RegistryResolutionDeferred`   | A registry coordinate could not be resolved (parse/lifecycle/fetch) | `registry resolution deferred for '<coord>' — registry not available in community tier` |
| `RetiredModule`                | A registry coordinate resolves to a `retired` module               | `module '<coord>' is retired and cannot be used; check for a newer active version` |

---

*Language specification for graydr 1.0.0. Derived from source: `graydr/src/ast/`, `graydr/src/parser/`, `graydr/src/resolver/`, `graydr/src/pipeline/`. Last updated: 2026-08-10.*
