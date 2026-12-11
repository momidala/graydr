# Migration Guide: v1 to v2

## Overview

graydr v2 replaces provider-specific dispatch blocks with generic case dispatch, removes the
reserved *sizing* primitives built around `provider` / `region` / `size`, removes the fallback
variable resolution system, and enforces stricter case arm syntax. The changes affect module file
structure (`.gmod`) but not template files (`.gtpl`) in most cases.

`provider` and `region` keep no special grammar in v2 — but they are still
mandatory in effect: the compiler groups resources by provider and physical
region before codegen, so **every resource must resolve both** from the ordinary
four-source chain or the build fails (`resource '<name>' has no resolvable
'provider'/'region' — bind it in the resource inputs, a properties file, or a -D
flag`). `size` really is just another variable.

The motivation: v1 treated provider dispatch as a first-class concept built into the language
grammar (`provider "aws" {}` blocks). v2 generalizes this — dispatch is just `case "variable" {}`
and any string variable can drive case selection. This removes implicit behaviour, makes the
dispatch mechanism composable, and eliminates a category of hard-to-debug "implicit fallback"
bugs.

---

## Quick Migration Checklist

Work through these steps in order. Each step corresponds to a section below with details and examples.

1. Rename `provider "aws" {}` block to `case "provider" { aws {} }` inside a `generate {}` block
2. Remove the `language = "terraform"` attribute (graydr is provider-agnostic)
3. Replace `size_configs {}` primitives with `case "size" { XL {} L {} }` dispatch
4. Audit all variable references — any variable that resolved via v1 fallback must now be explicitly wired
5. Change `case ($var) {}` (parenthesized form) to `case "variable_name" {}` if used
6. Change multi-variable arm `"aws" = { ... }` syntax to `arm "aws" "aurora" { ... }` if used

---

## v1 Constructs and Their v2 Replacements

| v1 construct                   | v2 replacement                              | Migration action                                                                 |
|--------------------------------|---------------------------------------------|----------------------------------------------------------------------------------|
| `provider "aws" { ... }`       | `case "provider" { aws { ... } }`           | Wrap in `generate {}`, rename outer block, wrap body in arm identifier block     |
| `language = "terraform"`       | Removed                                     | Delete the attribute entirely                                                    |
| `size_configs { ... }`         | `case "size" { XL { ... } L { ... } }`      | Replace size config lookup with case dispatch on the `size` variable             |
| Fallback resolution            | Hard fail — `UnresolvedVariable` error      | Wire all variables explicitly or add `default = "..."` in `interface.inputs`     |
| Reserved names (provider, region, size) | User-defined variables             | No rename needed; no special grammar remains, but every variable must be explicitly wired — and `provider` + `region` must resolve for **every** resource or the compile fails |
| `case ($var) {}` form          | `case "variable_name" {}`                   | Replace parentheses and sigil with a quoted string literal                       |
| `"aws" = { ... }` arm syntax   | `arm "aws" "aurora" { ... }` (multi-var)    | Use `arm` keyword with string labels for multi-variable arms                     |

---

## Complete Before-and-After Example

The following shows a hypothetical v1 module and its exact v2 equivalent.

### v1 Format (does not compile with graydr v2)

```hcl
# v1 format — does not compile with graydr v2
provider "aws" {
  language    = "terraform"
  bucket_name = "$bucket_name"

  size_configs {
    XL { throughput = "1000" }
    L  { throughput = "500" }
  }

  code = <<-EOT
    resource "aws_s3_bucket" "$bucket_name" {
      bucket = "$bucket_name"
    }
  EOT
}
```

### v2 Equivalent (passes `graydr validate`)

The v2 file is derived from `tests/fixtures/docs/v1-after-migration.gmod`:

```hcl
# v2 equivalent — passes graydr validate
module "storage-migrated" {
  metadata {
    description = "Migrated from v1: formerly used provider block and language attribute"
    version     = "2.0.0"
  }

  interface {
    inputs {
      bucket_name = {
        required  = true
        sensitive = false
      }
      region = {
        required  = true
        sensitive = false
      }
      size = {
        required  = false
        sensitive = false
        default   = "standard"   # (1) explicit default replaces v1 implicit fallback
      }
    }
    outputs {
      bucket_url = {}
    }
  }

  validation {
    rule "bucket_name_not_empty" {
      condition     = "$bucket_name != \"\""
      error_message = "bucket_name must not be empty"
      severity      = "error"
    }
  }

  generate {               # (2) new required wrapper block
    case "provider" {      # (3) was: provider "aws" { ... }
      aws {
        code = <<-EOT
          resource "aws_s3_bucket" "${resource_name}" {
            bucket = "$bucket_name"
            region = "${var.region}"

            tags = {
              Size = "$size"
            }
          }
        EOT
        outputs {
          bucket_url = "$${aws_s3_bucket.$${resource_name}.bucket_regional_domain_name}"
        }
      }
      azure {              # additional provider arm — was a separate provider block in v1
        code = <<-EOT
          resource "azurerm_storage_account" "${resource_name}" {
            name                     = "$bucket_name"
            location                 = "$region"
            account_tier             = "Standard"
            account_replication_type = "LRS"
          }
        EOT
        outputs {
          bucket_url = "$${azurerm_storage_account.$${resource_name}.primary_blob_endpoint}"
        }
      }
    }
    case "size" {          # (4) was: size_configs { XL { throughput = "1000" } ... }
      standard {
        code = <<-EOT
          # standard tier configuration
          locals {
            storage_class = "STANDARD"
          }
        EOT
      }
      XL {
        code = <<-EOT
          # XL tier configuration
          locals {
            storage_class = "REDUCED_REDUNDANCY"
          }
        EOT
      }
    }
  }
}
```

**Changes annotated:**
1. `size` variable now has an explicit `default = "standard"` — replaces v1 implicit fallback
2. `generate {}` block wraps all case dispatch (new required structure)
3. `provider "aws" {}` → `case "provider" { aws {} }` — no more dedicated provider block
4. `size_configs {}` → `case "size" { standard {} XL {} }` — size dispatch is now a regular case statement
5. `language = "terraform"` is gone — the attribute has no equivalent in v2

---

## The Resolution Chain Change (Important)

**This is the most common source of migration failures. Read this section carefully.**

v1 supported fallback resolution: if a variable was not provided, the compiler would attempt to
resolve it from context, from environment-level conventions, or from a closest-match strategy.
**v2 removes fallback entirely.**

Any variable reference that cannot be resolved from the four-source chain is a **hard compile
error** (`UnresolvedVariable`). The variable name and file position are included in the error.

**The four sources (lowest to highest priority):**

| Priority | Source              | How to set it                                                       |
|----------|---------------------|---------------------------------------------------------------------|
| 4 (lowest) | `gmod` default    | `default = "value"` in `interface.inputs` input declaration         |
| 3          | `.gtpl` override  | `inputs { key = "literal" }` in the resource block                 |
| 2          | Properties files  | `--properties base.yaml` — YAML/JSON, deep-merged                  |
| 1 (highest)| `-D` flags        | `-D key=value` on the command line, repeatable, last wins           |

**What this means for your v1 modules:**

- If a v1 module had optional variables that defaulted silently, add an explicit
  `default = "value"` in the `interface.inputs` declaration.

- If a v1 module referenced `$provider`, `$region`, or `$size` as special implicitly-injected
  variables (v1 injected these automatically), they are now ordinary variables. You must wire
  them in the template's resource `inputs` block:

  ```hcl
  resource "main_storage" {
    module = "storage"
    inputs {
      provider = "$env.provider"   # must be explicitly wired in v2
      region   = "$env.region"     # must be explicitly wired in v2
      size     = "$env.size"       # must be explicitly wired in v2
    }
  }
  ```

- Run `graydr compile` after migration to find these. `graydr validate` cannot:
  it parses and checks structure only, and never resolves a variable, so an
  `UnresolvedVariable` only surfaces at compile time.

---

## Step-by-Step Migration for Each v1 Construct

### 1. `provider "aws" {}` block

**v1:**
```hcl
provider "aws" {
  code = <<-EOT
    resource "aws_s3_bucket" "$name" { ... }
  EOT
}
```

**v2:**
```hcl
generate {
  case "provider" {
    aws {
      code = <<-EOT
        resource "aws_s3_bucket" "$name" { ... }
      EOT
      outputs {}
    }
  }
}
```

Action: Add `generate {}` wrapper. Change `provider "aws" {` to `case "provider" { aws {`. Close both. The arm's `outputs {}` block is **optional** — include it when the arm exposes outputs, omit it when it does not; an arm with only a `code` attribute parses and compiles.

### 2. `language = "terraform"` attribute

**v1:**
```hcl
provider "aws" {
  language = "terraform"
  ...
}
```

**v2:** Delete the line. graydr does not use this attribute.

### 3. `size_configs {}` primitive

**v1:**
```hcl
size_configs {
  XL { throughput = "1000" }
  L  { throughput = "500" }
}
```

**v2:**
```hcl
case "size" {
  XL {
    code = <<-EOT
      # XL: 1000 IOPS
    EOT
    outputs {}
  }
  L {
    code = <<-EOT
      # L: 500 IOPS
    EOT
    outputs {}
  }
}
```

Action: Replace the `size_configs {}` block with a `case "size" {}` block inside `generate {}`.
Each size becomes a case arm with a `code` heredoc; the `outputs {}` block shown above is optional
and can be dropped when a size arm exposes nothing.

### 4. `case ($var) {}` parenthesized form

**v1 / invalid:**
```hcl
case ($provider) {}
```

**v2:**
```hcl
case "provider" {}
```

Action: Remove the parentheses and the `$` sigil. Use a quoted string literal.

---

## Verifying the Migration

After converting your module file:

1. **Syntax check:** `graydr validate my_module.gmod`
   - Must exit 0 with no output. Any parse error indicates a structural problem.
   - Note the limits: `validate` is parse-and-structure only. It resolves no
     variables, so it never reports `UnresolvedVariable`; it does not check that
     a case has an arm for every provider you use; and it stops at the first
     error in each file.

2. **Lint check:** `graydr lint my_module.gmod`
   - Surfaces `unused-input`, `unwired-output`, `empty-case-arm`,
     `missing-governance`, and `missing-type` warnings — useful for spotting an
     interface member the migration left stranded.

3. **Compile check** (this is the real gate — it is where variables resolve):
   ```sh
   graydr compile --template my_template.gtpl \
     --include-path ./modules/my_module \
     --properties env.yaml
   ```
   Must exit 0 and produce IaC output on stdout. Any `unresolved variable
   '$x'`, `no matching arm`, or `has no resolvable 'provider'/'region'` error
   shows up here. Repeat once per provider you support. (`--include-path` is not
   recursive — pass one per module directory.)

4. **Equivalence check:** Compare the v2 compiled output against your v1 compiled output.
   The resource blocks should be structurally equivalent; only formatting may differ.

---

*Migration guide for graydr v1 to v2. For the v2 language as shipped, see [`language-spec.md`](language-spec.md); for why the sizing/region primitives were dropped, see the regions/sizing ADR in [`adr/`](adr/).*
