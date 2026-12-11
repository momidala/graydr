# ADR 0001 — Replace size/region primitives with variable-based case dispatch

- **Status:** Accepted (implemented in v2)
- **Date:** 2026-01 (decision); ratified for the 1.0 CE release
- **Supersedes:** the v1 `size_config {}` and `regions {}` language primitives

> All syntax in this ADR has been verified against the shipping v2 grammar
> (`graydr/src/ast/`, `graydr/src/parser/`) and the reference modules under
> `modules/`. Where an earlier draft of this document used illustrative
> pseudo-syntax, it has been corrected to real graydr syntax.

---

## Context

An early (Jan 2026) design for graydr baked two categorisation axes directly
into the language grammar:

- **Size configs** — a dedicated `size_config "<name>" {}` block enumerating a
  per-provider value table for a fixed vocabulary (`small`/`medium`/`large`/…).
- **Region strategies** — a dedicated `regions {}` block with reserved
  `primary` / `replicas` / `strategy` keys.

Both encoded organisation-specific assumptions into the compiler: that every
team categorises capacity as `small/medium/large`, and that every team models
geography as a `primary`/`replica` pair. Each primitive also required its own
parser production, validator, resolver path, and fallback rules — a large
surface area for a narrow use case.

## Decision

Remove the `size_config` and `regions` primitives. Express both concerns with
the **general-purpose `case` dispatch** mechanism that already exists for
provider selection, driven by ordinary resolved variables.

`case` dispatches on the resolved value of one or more variable **names**
(quoted string labels), and each arm is a bare identifier (single-variable
form) or an `arm "..."` label tuple (multi-variable form). This is the same
mechanism used for `case "provider" { aws { … } }`.

**Size, expressed as a case dispatch on a `size` variable:**

```hcl
interface {
  inputs {
    size = { required = true, sensitive = false }
  }
  outputs {}
}

generate {
  case "size" {
    small {
      code = <<-EOT
        resource "aws_instance" "$name" { instance_type = "t3.micro" }
      EOT
    }
    large {
      code = <<-EOT
        resource "aws_instance" "$name" { instance_type = "t3.large" }
      EOT
    }
  }
}
```

The arm identifiers (`small`, `large`) are author-chosen — the language imposes
no vocabulary. A team can use `kettle`/`bowl`/`teacup` or
`regulatory-tier-1`/`-2`/`-3` with no compiler change.

**Region / environment, expressed the same way:**

```hcl
case "environment" {
  acceptance  { code = <<-EOT … EOT }
  integration { code = <<-EOT … EOT }
  production  { code = <<-EOT … EOT }
}
```

**Multiple axes, expressed with the multi-variable form:**

```hcl
case "provider" "engine" {
  arm "aws"   "postgres" { code = <<-EOT … EOT }
  arm "aws"   "mysql"    { code = <<-EOT … EOT }
  arm "azure" "postgres" { code = <<-EOT … EOT }
}
```

(Physical region grouping in the emitted output is still handled by the
compiler: resources are grouped by resolved `provider` + physical `region`
during assembly, and the `region_mapping.*` properties namespace provides a
logical→physical translation table. That is orthogonal to how a module chooses
IaC by size/environment — see `docs/language-spec.md` §6.2.)

## Consequences

### Positive

- **Organisation-defined taxonomies.** The language no longer imposes a size or
  region vocabulary; the module author picks arm names that fit their domain.
- **One mechanism.** Size, region, environment, provider, engine, compliance
  level, and workload type are all just `case` dispatch on a variable. There is
  a single dispatch semantics to learn, test, and maintain.
- **Extensible without grammar changes.** Adding a new size tier is "add a case
  arm", not "update the grammar, parser, validator, resolver, and docs".
- **Fewer implicit fallbacks.** The v1 primitives carried fallback rules;
  removing them aligns with v2's "missing = fail" resolution model
  (`docs/language-spec.md` §6), which eliminated a class of silent-misconfig
  bugs.

### Negative / trade-offs

- **Less explicit for the common case.** A dedicated `size_config` block was
  self-documenting; a `case "size"` dispatch requires the author to declare the
  `size` input and enumerate arms.
- **No built-in validation of size/region names.** The compiler will not warn
  that `smal` was meant to be `small`; a mistyped value simply fails arm
  matching at compile time (`NoMatchingArm`). Module authors can add explicit
  `validation { rule … }` checks where they want guardrails.

## Migration

See `docs/migration-v1-to-v2.md`. In short:

```
size_config "small" { aws { instance_type = "t3.micro" } }
```

becomes

```hcl
inputs { size = { required = true, sensitive = false } }

generate {
  case "size" {
    small {
      code = <<-EOT
        resource "aws_instance" "$name" { instance_type = "t3.micro" }
      EOT
    }
  }
}
```

## Notes for future auditors

Size configs and region strategies are **not missing features** — they were
intentionally generalised into `case` dispatch. An audit that compares the
current codebase against the Jan 2026 design docs will not find `size_config`
or `regions` productions in the grammar; that absence is by design and is
recorded here.
