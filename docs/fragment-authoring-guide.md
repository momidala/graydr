# Fragment Authoring Guide

This guide explains how to write a `.gfrag` file and how to include fragments in module case arms.
Read it top-to-bottom to write a working fragment include without consulting source code.

---

## Overview

A **fragment** is a reusable snippet of IaC code that can be included in any case arm's `code` block.
Fragments solve the repetition problem: if the same IAM role definition, tagging policy, or provider
configuration appears in multiple modules, extract it into a `.gfrag` file and include it once.

The include mechanism is **pure text substitution during codegen**. The `.gmod`
is parsed first; then, when the selected case arm is rendered, graydr scans that
arm's already-parsed `code` string for `include` lines and splices the referenced
fragment's `code` in. The expanded text is **never parsed as HCL** — it is IaC
output text on its way to the compiled file. Variables in the fragment's code are
resolved the same way as variables in the enclosing case arm code. There is no
macro system, no runtime indirection — just string inclusion.

When to use fragments:
- Repeated boilerplate that appears in multiple module arms (tagging policies, IAM role stubs,
  provider-required configuration blocks).
- Provider-specific configuration that is shared across several modules but does not vary per module.

When NOT to use fragments:
- Module-specific logic that is unique to a single module. Put it directly in the module's case arm.
- Logic that varies per resource instance. Module inputs handle that; fragments do not receive per-call
  parameters.

---

## Fragment File Structure

A fragment file contains a single `fragment` block with a `code` heredoc:

```hcl
fragment "name" {
  code = <<-EOT
    # IaC code here
  EOT
}
```

The following is `tests/fixtures/sample.gfrag` — the canonical reference fragment:

```hcl
fragment "sample" {
  code = <<-EOT
    resource "aws_s3_bucket" "sample_bucket" {
      bucket = "my-bucket"
    }
  EOT
}
```

The `fragment` keyword is followed by a string label (the fragment name). The `code` attribute is a
heredoc string using the `<<-EOT` form — the `<<-` prefix strips leading whitespace, which allows
indented heredocs.

---

## Including a Fragment

The `include` directive goes inside a case arm's `code` heredoc. It is not HCL
syntax — to the HCL parser it is just another line of heredoc text. graydr
recognises it later, at codegen, and it must appear on a line of its own
(leading and trailing whitespace is allowed, anything else on the line is not).

```hcl
generate {
  case "provider" {
    aws {
      code = <<-EOT
        include "shared/tags.gfrag"
        resource "aws_s3_bucket" "$bucket_name" {
          bucket = "$bucket_name"
        }
      EOT
      outputs {
        bucket_url = "${aws_s3_bucket.storage.bucket_regional_domain_name}"
      }
    }
  }
}
```

The `include "shared/tags.gfrag"` line is replaced with the full content of `tags.gfrag`'s `code`
block. The result goes straight into the compiled output.

---

## How Includes Work

1. **Parse:** The `.gmod` is parsed as HCL first. At this point the `include`
   line is nothing but text inside the arm's `code` heredoc.
2. **Arm selection:** Case dispatch picks exactly one arm per case block.
3. **Expansion (codegen):** graydr scans the selected arm's code string for
   `include "path"` lines (one per line, any leading whitespace is allowed) and
   splices in the referenced fragment's `code` content verbatim.
4. **File resolution:** A path in an arm's `include` is resolved against the
   `--include-path` directories supplied at compile time, in order — first match
   wins. The `.gfrag` extension must be part of the path. A path that matches no
   directory is a hard error: `fragment file not found: '<path>' (included from
   <file>)`.
5. **Nested includes:** An `include` inside a *fragment* is resolved **only**
   against that fragment's own directory — the recursion does not re-consult
   `--include-path`. Put co-included fragments next to each other, or use paths
   relative to the including fragment.
6. **Rendering:** The expanded string is rendered — Tera first, then `$variable`
   substitution — so variables in the substituted fragment code (e.g.,
   `$bucket_name`) resolve from the same four-source chain as the case arm's own
   variables (module defaults, template overrides, properties files, `-D` flags).
7. **Output:** The rendered text is concatenated into the compiled file. It is
   **never re-parsed as HCL**, so a fragment may contain any IaC text —
   CloudFormation YAML, Bicep, Terraform — without regard to HCL syntax rules.

> Expansion runs only when at least one `--include-path` is given. With none, the
> `include` lines are left untouched and pass through into the output verbatim.
> In practice a CLI compile always supplies include paths, because module
> resolution needs them.

The include path must be provided with the `.gfrag` extension:

```
include "shared/tags.gfrag"       # correct
include "shared/tags"              # not resolved — .gfrag extension required
```

---

## Cycle Detection

Fragment A includes Fragment B, Fragment B includes Fragment A = hard compile error. The error names
all fragments in the cycle, by absolute path:

```
Error: assembling output for provider=aws region=us-east-1

Caused by:
    0: fragment expansion error: circular fragment include detected; cycle: /…/a.gfrag -> /…/b.gfrag -> /…/a.gfrag
    1: circular fragment include detected; cycle: /…/a.gfrag -> /…/b.gfrag -> /…/a.gfrag
```

**Diamond includes are safe.** If Fragment A includes both Fragment B and Fragment C, and both B and
C include Fragment D, then D is inlined twice — once in B's expansion and once in C's expansion. This
is expected behavior. Diamond includes produce duplicate code; restructure to avoid the diamond if
duplicate output is undesirable.

The cycle detection algorithm tracks the **active recursion path** (call stack), not all visited nodes.
This means it correctly distinguishes cycles from diamonds.

---

## Source Map and Error Reporting

A malformed `.gfrag` is reported against the **fragment file**, not the include
site, and the message carries the fragment's own path and line. If
`shared/tags.gfrag` is not valid HCL on line 5:

```
Error: assembling output for provider=aws region=us-east-1

Caused by:
    0: fragment expansion error: fragment parse error in '/…/shared/tags.gfrag': HCL parse error in /…/shared/tags.gfrag:  --> HCL parse error in line 5, column 14
       …
```

not against `my_module.gmod`. The same holds for a missing include target, which
names both the requested path and the file that asked for it:
`fragment file not found: 'shared/tags.gfrag' (included from my_module.gmod)`.

Expansion also builds a byte-range **source map** from the expanded string back
to each contributing file, so a position inside inlined content can be traced to
its origin fragment rather than to an offset in the post-expansion blob. Note the
scope of this: the expanded text is output text, never re-parsed, so the errors
being attributed are graydr's own — fragment parse/resolution failures — not
syntax errors in the IaC you emit. Nothing in graydr validates the IaC itself.

---

## Registry Coordinates

graydr supports registry coordinate syntax in `include` directives (a path containing `/` and `@`):

```
include "org/name@1.2.0"
```

At compile time the registry is configured by exactly one thing: the
`GRAYDR_REGISTRY_URL` environment variable. There is no `compile --registry`
flag — `--registry` exists only on `graydr publish`, and it affects only that
command.

- **`GRAYDR_REGISTRY_URL` set** — the coordinate is resolved at compile time: graydr fetches the
  module content over HTTP, verifies its SHA-256 integrity against the `x-module-sha256` response
  header, checks its lifecycle state (a `retired` module is a hard `RetiredModule` error), and
  inlines it. Note what gets inlined: the registry stores whole `.gmod` files, and the fetched bytes
  are spliced in **as-is** — graydr does not parse them or extract a `fragment { code = … }` block.
  A registry coordinate is therefore only useful for content that is valid at the include site as
  raw text. This works in the community edition.
- **`GRAYDR_REGISTRY_URL` unset or empty** — the coordinate cannot be fetched, so the include line is
  **dropped from the output** (it is not turned into a comment) and graydr emits a warning of the
  form:

  ```
  warning: registry coordinate 'org/name@1.2.0' deferred — registry not available in community tier
  ```

  Compilation continues. This lets authors reference a registry fragment without blocking a build
  that has no registry access.

**Path-based includes** (`include "path/to/file.gfrag"`) resolve from `--include-path` when they
appear in a module's `code` block. Inside a fragment, a nested include resolves from **that
fragment's own directory only** — not from `--include-path` — so a fragment tree is
self-contained and relocatable.

Two constraints apply to every include path:

- It must name a `.gfrag` file. Other extensions are refused, so an include cannot inline an
  arbitrary file into your IaC.
- It must stay inside the directory it resolves against: absolute paths and `..` components are
  refused, and a symlink pointing outside is caught after canonicalization.

---

## When to Use Fragments

**Good use cases:**

- **Tagging policy blocks:** A tagging requirement that applies to every S3 bucket across all modules.
  Extract the `tags {}` block to a fragment; include it in each aws arm.
- **IAM role stubs:** A standard IAM execution role that is identical across Lambda function modules.
- **Provider configuration:** A provider block that must appear in every Terraform output but is the
  same in all modules.

**Cases where fragments are not the right tool:**

- Logic that differs per module (use the module's case arm directly).
- Logic that differs per resource instance (use module inputs and variable substitution).
- Large sections of IaC that belong in their own module (create a module, not a fragment).

---

*See also: [Module Authoring Guide](module-authoring-guide.md), [Template Authoring Guide](template-authoring-guide.md)*
