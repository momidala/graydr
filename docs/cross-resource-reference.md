# Cross-Resource Reference Guide

## Overview

When one infrastructure resource depends on an attribute of another (for example, a database that
needs the ID of the VPC it lives in), the IaC provider requires a provider-specific reference
expression: Terraform uses `resource_type.resource_label.attribute`, Bicep uses
`symbolicName.properties.propertyPath` (or `symbolicName.id`), and CloudFormation uses
`!Ref LogicalId` / `!GetAtt LogicalId.Attribute`.

graydr's output-reference mechanism lets a module author write that expression once, and lets a
template author wire it with a uniform `${producer.output}` reference that works the same way
regardless of provider.

There is exactly **one** compile-time substitution graydr performs inside an output value: the
literal token `${resource_name}` is replaced with the **instance name** of the resource being
emitted (`resolve_output_mapping`, `src/resolver/dispatch.rs`). Everything else in the output value
is passed through verbatim. There is no magic renaming of hardcoded labels — if you hardcode an
instance name, it stays hardcoded.

---

## The one rule: `${resource_name}` is the only token graydr substitutes

Whether and how you use `${resource_name}` depends on the target dialect:

| Target (provider)        | How the emitted resource is labelled              | Output value you write                                              |
|--------------------------|----------------------------------------------------|----------------------------------------------------------------------|
| Terraform (`gcp`)        | With the instance name: `"${resource_name}"`      | An **escaped** interpolation: `"$${type.$${resource_name}.attr}"`    |
| CloudFormation (`aws`)   | A fixed logical ID internal to the module          | A plain string: `"!Ref LogicalId"` / `"!GetAtt LogicalId.Attr"`      |
| Bicep (`azure`)          | A fixed symbolic name internal to the module       | An **escaped** interpolation: `"$${symbolicName.id}"` / `"$${symbolicName.properties.x}"` |

### Why Terraform values are escaped with `$$`

A `.gmod` case arm is HCL. If you write `outputs { x = "${type.name.attr}" }`, HCL treats
`${...}` as its own interpolation and the value is re-serialised with stray quoting — the historical
GCP double-quote bug. To emit a **literal** `${...}` into the output, escape it as `$${...}` (HCL
collapses `$${` to a literal `${`). The same applies to the token: write `$${resource_name}` so it
survives HCL parsing as the literal `${resource_name}`, which graydr then replaces with the instance
name.

So this Terraform output mapping:

```hcl
gcp {
  code = <<-EOT
    resource "google_compute_network" "${resource_name}" {
      name = "$name"
    }
  EOT
  outputs {
    vpc_id = "$${google_compute_network.$${resource_name}.id}"
  }
}
```

parses to the literal `${google_compute_network.${resource_name}.id}`, and for a resource instance
named `net` yields `${google_compute_network.net.id}` — a single clean interpolation whose label
matches the actually-emitted `resource "google_compute_network" "net"` block.

> Canonical example: `modules/network/network.gmod`. Its GCP arm labels the resource
> `"${resource_name}"` and its outputs use the `$${…}` escaped form; its AWS arm uses a fixed
> CloudFormation logical ID (`NetworkVpc`) with `"!Ref NetworkVpc"`; its Azure arm uses a fixed
> Bicep symbol wrapped as an interpolation: `"$${vnet.id}"`.

---

## How template wiring works

Three pieces interact at compile time:

**Step 1 — Module declares the output name in its interface:**

```hcl
interface {
  outputs {
    vpc_id = {}
  }
}
```

**Step 2 — Each case arm maps the output to a provider-native value** (per the table above).

**Step 3 — Template wires the producer's output into the consumer's input:**

```hcl
resource "net" {
  module = "network"
  inputs {
    name       = "$network_params.name"
    cidr_block = "$network_params.cidr_block"
  }
}

resource "db" {
  module = "relational_db"
  inputs {
    name   = "$db_params.name"
    vpc_id = "${net.vpc_id}"      # cross-resource output reference
  }
}
```

**Step 4 — graydr resolves the reference and emits it verbatim:**

`${net.vpc_id}` is replaced with `net`'s resolved `vpc_id` output value (after `${resource_name}`
substitution) and folded into `db`'s scope, so `db`'s code renders the producer's translated
address. The reference also adds an implicit `net → db` dependency edge (see "Ordering" below).

### Data flow

```mermaid
graph LR
  A["network arm output:<br/>vpc_id = $${google_compute_network.$${resource_name}.id}"]
    -->|"resolve_output_mapping:<br/>${resource_name} → net"| B["resolved value:<br/>${google_compute_network.net.id}"]
  B -->|"folded into db's scope<br/>as the value of vpc_id"| C["relational_db arm:<br/>private_network = $vpc_id"]
```

---

## Ordering: declaration order does not matter

Each `${producer.output}` reference adds an implicit `producer → consumer` edge to the dependency
graph, and resources are emitted in **topological order**. You may declare a consumer before its
producer — the reference still resolves and the output is ordered correctly (this is exercised by
`graydr/tests/integration_wiring.rs` and by compiling `examples/web-app-stack.gtpl` with the
consumer declared first). The only ordering error is a genuine cycle (A → B → A), reported as
`CircularDependency`. There is no "forward reference" error.

For an ordering dependency with **no** value flow, use explicit `depends_on = ["producer"]` in the
consumer resource block.

---

## Provider patterns

### Terraform (gcp)

Terraform cross-resource references are `resource_type.resource_label.attribute`. Because graydr
labels the emitted Terraform resource with `"${resource_name}"`, the output value uses the escaped
token form so the reference points at the actually-emitted block:

```hcl
gcp {
  code = <<-EOT
    resource "google_storage_bucket" "${resource_name}" {
      name     = "$bucket_name"
      location = "$region"
    }
  EOT
  outputs {
    bucket_url = "$${google_storage_bucket.$${resource_name}.url}"
  }
}
```

### CloudFormation (aws)

CloudFormation logical IDs are PascalCase strings that are fixed inside the module's `code` block.
The output value references that same logical ID as a plain string — no `${}`, no escaping:

```hcl
aws {
  code = <<-EOT
    Resources:
      StorageBucket:
        Type: AWS::S3::Bucket
        Properties:
          BucketName: "$bucket_name"
  EOT
  outputs {
    bucket_url = "!GetAtt StorageBucket.WebsiteURL"
  }
}
```

The logical ID (`StorageBucket`) is internal to the module and does not derive from the instance
name.

Each aws arm carries its own top-level `Resources:` header so a standalone module compile is a
deployable template. When a template assembles multiple modules, the compiler merges the
concatenated snippets into a **single** `Resources:` mapping (duplicate top-level keys are
invalid YAML — a parser would keep only the last module's resources). Because logical IDs are
fixed per module, they must be unique across the modules a template composes.

### Bicep (azure)

Bicep references use a symbolic name (also fixed inside the module's `code` block) followed by a
property path. The output value is the expression **wrapped in an escaped interpolation**
(`$${…}` collapses to a literal `${…}` after HCL parsing):

```hcl
azure {
  code = <<-EOT
    resource storageAccount 'Microsoft.Storage/storageAccounts@2021-09-01' = {
      name: '$bucket_name'
      location: '$region'
    }
  EOT
  outputs {
    bucket_url = "$${storageAccount.properties.primaryEndpoints.blob}"
  }
}
```

The symbolic name in the output (`storageAccount`) must match the symbol declared in the code
block. The wrapping matters because consuming modules embed outputs inside single-quoted Bicep
strings (`'$bucket_url'`): a bare expression would land as the string **literal**
`'storageAccount.properties.primaryEndpoints.blob'`, while the wrapped form lands as the live
Bicep string interpolation `'${storageAccount.properties.primaryEndpoints.blob}'`. Nested-resource
access works the same way: `"$${vnet::subnet.id}"`. Literal outputs (a port number, a CLI command
string) stay plain — only expressions are wrapped.

---

## Common patterns reference

| Provider        | Output value form                                   | Example                                             |
|-----------------|-----------------------------------------------------|-----------------------------------------------------|
| Terraform (gcp) | `"$${type.$${resource_name}.attr}"` (escaped)       | `"$${google_storage_bucket.$${resource_name}.url}"` |
| CloudFormation  | `"!Ref LogicalId"` / `"!GetAtt LogicalId.Attr"`     | `"!GetAtt StorageBucket.WebsiteURL"`                |
| Bicep           | `"$${symbolicName.propertyPath}"` (escaped)         | `"$${storageAccount.properties.primaryEndpoints.blob}"` |

---

## Troubleshooting

**1. Using `$variable` where you mean an IaC expression.** `$bucket.endpoint` is a graydr variable
reference (graydr will try to resolve `bucket.endpoint`). To emit a Terraform or Bicep
interpolation, escape it: `$${...}`. For CFN, just write the plain string (`!Ref` / `!GetAtt`).

**2. Hardcoding an instance name in a Terraform output.** `"$${google_storage_bucket.my_bucket.url}"`
locks the module to a resource instance literally named `my_bucket`. Use the `$${resource_name}`
token instead so the reference tracks the actual instance name — and make sure the resource block is
labelled `"${resource_name}"`.

**3. CloudFormation logical IDs are PascalCase and module-internal.** They do not derive from the
graydr instance name (which is usually `snake_case`). Reference the same logical ID your code block
declares.

**4. `UnresolvedVariable` on a consuming module's input.** This is *not* caused by declaration order
(consumer-before-producer is fine). Check that: the producer module actually declares that output in
its `interface.outputs` and maps it in the selected arm's `outputs {}`; the reference key matches
`producer_instance_name.output_name` exactly; and the producer resource is included in the compile
(its module is on an `--include-path`).
