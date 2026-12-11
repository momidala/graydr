# graydr

**Declare infrastructure once. Compile native IaC for every cloud.**

graydr is a compile-time preprocessor for Infrastructure-as-Code. A module
declares one provider-neutral *interface* — inputs, outputs, validation rules,
governance metadata — and supplies the native IaC for each provider behind it.
Templates then compose modules without naming a provider, and compile to real
CloudFormation, Bicep, or Terraform with no runtime, no abstraction layer, and
no dependency on graydr in the output.

Being explicit about the division of labor, because it is the thing worth
understanding before adopting: **graydr does not translate one cloud's
infrastructure into another's.** A module author writes the CloudFormation, the
Bicep, and the Terraform — once each, in one file, behind one interface. What
is written once is the interface, the wiring, the validation, and the
governance; what every consumer of that module gets is the ability to target a
different cloud without rewriting their templates. The arms may also diverge
where the clouds genuinely differ (AWS load balancers need two subnets in
distinct availability zones; the GCP equivalent does not), so treat a module as
three implementations that agree on an interface, not as one portable
definition.

```
modules/network/network.gmod  ─┐
modules/relational_db/...     ─┤  graydr compile  ─►  infra-aws.yaml   (CloudFormation)
examples/web-app-stack.gtpl   ─┤                  ─►  infra-azure.bicep (Bicep)
examples/aws.yaml             ─┘                  ─►  infra-gcp.tf      (Terraform)
```

The compiled output is ordinary IaC — readable, auditable, and deployable
with standard tooling. graydr is only involved at build time.

---

## Install

**Prebuilt binaries** — download from the
[latest release](https://github.com/momidala/graydr/releases/latest):

| Platform | File |
|----------|------|
| Windows x86_64 | `graydr-windows-x86_64.exe` |
| Linux x86_64 (glibc) | `graydr-linux-x86_64` |
| Linux x86_64 (static, musl) | `graydr-linux-x86_64-musl` |
| macOS Apple Silicon | `graydr-macos-aarch64` |
| macOS Intel | `graydr-macos-x86_64` |

Rename the file to `graydr` (`graydr.exe` on Windows), put it on your `PATH`,
and on Linux/macOS mark it executable with `chmod +x graydr`.

**From source** (requires [Rust](https://rustup.rs)):

```bash
git clone https://github.com/momidala/graydr.git
cd graydr
cargo build --release
# binary at ./target/release/graydr
```

**From crates.io** (coming soon):

```bash
cargo install graydr
```

---

## Quick Start

1. **Build a module** — a reusable infrastructure component with per-provider IaC arms:

```hcl
module "network" {
  metadata {
    description = "VPC / VNet / VPC Network"
    version     = "1.0.0"
  }

  interface {
    inputs {
      name       = { type = "string", required = true }
      cidr_block = { type = "string", required = true }
    }
    outputs {
      vpc_id = {}
    }
  }

  validation {
    rule "name_required" {
      condition     = "$name != \"\""
      error_message = "name must not be empty"
      severity      = "error"
    }
  }

  generate {
    case "provider" {
      aws {
        code = <<-EOT
          Resources:
            NetworkVpc:
              Type: AWS::EC2::VPC
              Properties:
                CidrBlock: $cidr_block
        EOT
        outputs {
          vpc_id = "!Ref NetworkVpc"
        }
      }
      azure {
        code = <<-EOT
          resource vnet 'Microsoft.Network/virtualNetworks@2023-05-01' = {
            name: '$name'
          }
        EOT
        outputs {
          vpc_id = "$${vnet.id}"
        }
      }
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
    }
  }
}
```

All four blocks — `metadata`, `interface`, `validation`, `generate` — are
required, and HCL allows only one attribute per line. `type` is optional but
recommended: `graydr lint` warns for inputs that declare none.

2. **Compose a template** — wire modules together into a stack:

```hcl
template "web-app-stack" {
  metadata {
    description = "Web app stack"
    version     = "1.0.0"
  }

  # Parameter groups declare the shape of external config. Each `key = {}` is a
  # placeholder; concrete values come from a --properties file or a -D flag.
  parameters {
    network_params {
      name       = {}
      cidr_block = {}
    }
  }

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
      vpc_id     = "${net.vpc_id}"      # cross-resource wiring
      subnet_ids = "${net.subnet_ids}"
    }
  }

  outputs {
    vpc_id = "${net.vpc_id}"
  }
}
```

Every resource must resolve a `provider` and a `region` — from its own `inputs`,
a properties file, or a `-D` flag — or the compile fails. See
[`examples/aws.yaml`](examples/aws.yaml) for the properties-file form.

3. **Compile**:

```bash
graydr compile \
  --template web-app-stack.gtpl \
  --include-path modules/network \
  --include-path modules/relational_db \
  --properties aws.yaml \
  --output infra-aws.yaml
```

---

## Reference Modules

graydr ships with 10 production-ready reference modules, each with AWS,
Azure, and GCP arms:

| Module | What it provisions |
|--------|--------------------|
| `network` | VPC / VNet / VPC Network |
| `relational_db` | Aurora PostgreSQL / Azure DB for PostgreSQL / Cloud SQL |
| `object_storage` | S3 / Blob Storage / GCS |
| `cache` | ElastiCache Redis / Azure Cache for Redis / Memorystore |
| `load_balancer` | ALB / Application Gateway / Cloud Load Balancing |
| `dns` | Route 53 / Azure DNS / Cloud DNS |
| `container_registry` | ECR / ACR / Artifact Registry |
| `kubernetes` | EKS / AKS / GKE |
| `secret_manager` | Secrets Manager / Key Vault / Secret Manager |
| `queue` | SQS / Service Bus / Pub/Sub |

See [`modules/`](modules/) for source and [`examples/`](examples/) for a
working multi-module stack.

### Provider support matrix

Every reference module ships AWS, Azure, and GCP arms. Each cell below is
validated in CI: the module's `test_compile.gtpl` harness is compiled for that
provider through the real `graydr compile` entry point, and the output is
checked for validity (non-empty, no unresolved graydr refs, no leftover
`$identifier` placeholders, target-correct comment syntax). Gates:
`graydr/tests/integration_modules_a.rs`, `integration_modules_b.rs`,
`integration_output_validity.rs`, `integration_golden.rs`.

| Module | AWS | Azure | GCP |
|--------|:---:|:-----:|:---:|
| `network` | ✅ | ✅ | ✅ |
| `relational_db` | ✅ | ✅ | ✅ |
| `object_storage` | ✅ | ✅ | ✅ |
| `cache` | ✅ | ✅ | ✅ |
| `load_balancer` | ✅ | ✅ | ✅ |
| `dns` | ✅ | ✅ | ✅ |
| `container_registry` | ✅ | ✅ | ✅ |
| `kubernetes` | ✅ | ✅ | ✅ |
| `secret_manager` | ✅ | ✅ | ✅ |
| `queue` | ✅ | ✅ | ✅ |
| **Output target** | **CloudFormation (YAML)** | **Bicep** | **Terraform (google)** |

The output target is a property of the resolved `provider` value, not of the
module: `provider = aws` emits CloudFormation, `azure` emits Bicep, and `gcp`
emits Terraform for the `google` provider.

---

## CLI Reference

```
graydr compile    --template <FILE> --include-path <DIR> [--include-path <DIR>...]
                  --properties <FILE> [--properties <FILE>...]
                  [--output <FILE>] [-D KEY=VALUE...]

graydr validate   <FILE> [<FILE>...]
graydr fmt        <FILE> [<FILE>...] [--check]
graydr lint       <FILE> [<FILE>...] [--strict]
graydr init       module [--output <FILE>]
graydr init       template [--output <FILE>]
graydr lsp
graydr version
```

Full reference: [`docs/cli-reference.md`](docs/cli-reference.md)

---

## Documentation

| Document | Description |
|----------|-------------|
| [`docs/architecture.md`](docs/architecture.md) | System architecture: pipeline, workspace, extension seam, testing |
| [`docs/language-spec.md`](docs/language-spec.md) | Full language grammar and semantics |
| [`docs/module-authoring-guide.md`](docs/module-authoring-guide.md) | How to write `.gmod` modules |
| [`docs/template-authoring-guide.md`](docs/template-authoring-guide.md) | How to write `.gtpl` templates |
| [`docs/module-style-guide.md`](docs/module-style-guide.md) | Conventions for reference-quality modules |
| [`docs/cli-reference.md`](docs/cli-reference.md) | CLI flags and exit codes |
| [`docs/fragment-authoring-guide.md`](docs/fragment-authoring-guide.md) | Reusable `.gfrag` fragments |
| [`docs/cross-resource-reference.md`](docs/cross-resource-reference.md) | Cross-resource output wiring |
| [`docs/migration-v1-to-v2.md`](docs/migration-v1-to-v2.md) | Migrating v1 modules to the v2 language |
| [`docs/known-issues.md`](docs/known-issues.md) | Verified bug status, open gaps, deferred debt |
| [`docs/cicd-setup.md`](docs/cicd-setup.md) | CI/CD workflows and quality gates |
| [`docs/adr/`](docs/adr/) | Architecture decision records |

---

## Editor Support

The VSCode extension lives in [`editors/vscode`](editors/vscode) (version
1.0.0). It provides syntax highlighting for `.gmod`, `.gtpl`, `.gfrag`, and
`.grule`, and starts `graydr lsp` for diagnostics, completion, hover, and
go-to-definition. It requires `graydr` on your `PATH`. See
[`editors/vscode/README.md`](editors/vscode/README.md) for build instructions
and the exact feature scope.

---

## Module distribution

The community edition resolves modules and fragments from the filesystem:
`--include-path` names the directories searched, and that is the whole
mechanism. To share modules across projects, vendor them or check them out and
point `--include-path` at them — the ten reference modules under `modules/` are
consumed exactly that way.

A hosted module registry, with `org/name@version` coordinates and a `publish`
command, is an enterprise feature. In a community build an
`include "org/name@1.2.0"` coordinate is a compile error rather than a silently
skipped line, so a template written against a registry fails loudly here
instead of producing an artifact with content missing.

The extension seam for it is public: `CompileHooks::registry_backend` takes any
implementation of the `RegistryBackend` trait, and the community default
supplies `None`.

---

## Contributing

Contributions are welcome. Please read [`CONTRIBUTING.md`](CONTRIBUTING.md)
before opening a pull request — in particular the CLA requirement.

---

## License

- **Compiler** (`graydr/`): [AGPL 3.0](LICENSE) with output exception
- **Reference modules** (`modules/`): [MIT](modules/LICENSE)
- **Examples** (`examples/`): [MIT](examples/LICENSE)

Commercial licenses available for proprietary use — contact
legal@momidala.com.

---

*Built by [Momidala Consulting, LLC](https://momidala.com)*
