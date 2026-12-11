//! Product-level gate: compiling the example stack for each supported provider
//! must produce output that is syntactically valid for that provider's target
//! IaC language.
//!
//! This drives the REAL compile pipeline end to end — `run_compile` with the
//! default CE `FilesystemModuleResolver`, the actual reference modules under
//! `modules/`, and the actual `examples/web-app-stack.gtpl` + per-provider
//! properties files. It is the same invocation as:
//!
//! ```text
//! graydr compile --template examples/web-app-stack.gtpl \
//!   --include-path modules/network --include-path modules/relational_db \
//!   --include-path modules/object_storage --include-path modules/load_balancer \
//!   --properties examples/<provider>.yaml --output <file>
//! ```
//!
//! Bicep (azure) comments are `//`; Terraform (gcp) and CloudFormation-YAML
//! (aws) both use `#`. A prior bug hardcoded `#` governance comments in the
//! codegen layer regardless of target, and reference `.gmod` modules embedded
//! stray `#` comments inside `azure { code = <<-EOT ... EOT }` arms — both
//! leak invalid `#` lines into Bicep output.

use std::path::{Path, PathBuf};

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::CompileHooks;

/// Resource names declared in `examples/web-app-stack.gtpl`. Used to detect
/// unresolved graydr cross-resource refs (`${net.vpc_id}` etc.) that should
/// have been rewritten to provider-native addresses by the compiler. This is
/// deliberately narrower than "any `${...}` in the output" because gcp
/// (Terraform) output legitimately contains provider-native `${...}`
/// interpolations (e.g. `${google_compute_network.web_app.id}`) that must NOT
/// be flagged.
const TEMPLATE_RESOURCE_NAMES: &[&str] = &["net", "db", "storage", "lb"];

fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is graydr/graydr; workspace root (repo root, holding
    // examples/ and modules/) is one level up.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("could not find workspace root")
        .to_path_buf()
}

/// Compile `examples/web-app-stack.gtpl` for `provider` using the REAL
/// filesystem module resolver and REAL reference modules, exactly as the
/// `graydr compile` CLI would. Returns the compiled output string.
fn compile_example_stack_for_provider(provider: &str) -> String {
    let root = workspace_root();

    let template = root.join("examples/web-app-stack.gtpl");
    let properties = root.join(format!("examples/{provider}.yaml"));
    let include_path = vec![
        root.join("modules/network"),
        root.join("modules/relational_db"),
        root.join("modules/object_storage"),
        root.join("modules/load_balancer"),
    ];

    let dir = tempfile::tempdir().expect("create temp dir");
    let output_path = dir.path().join(format!("out-{provider}.txt"));

    let args = CompileArgs {
        template,
        include_path,
        properties: vec![properties],
        defines: vec![],
        output: Some(output_path.clone()),
    };

    let hooks = CompileHooks::default_ce();

    run_compile(args, &hooks)
        .unwrap_or_else(|e| panic!("compile failed for provider '{provider}': {e:#}"));

    std::fs::read_to_string(&output_path).expect("read compiled output")
}

/// Assert no unresolved graydr refs (`${net.vpc_id}` style, using the actual
/// resource names from the template) and no leftover bare `$identifier`
/// substitution placeholders remain in `output`.
fn assert_no_unresolved_refs(output: &str, provider: &str) {
    for name in TEMPLATE_RESOURCE_NAMES {
        let needle = format!("${{{name}.");
        assert!(
            !output.contains(&needle),
            "[{provider}] found unresolved graydr ref starting with '{needle}' in output:\n{output}"
        );
    }

    // Bare `$identifier` tokens (not part of a `${...}` interpolation) indicate
    // a module input placeholder (e.g. `$cidr_block`) that never got
    // substituted by `render_raw_code`.
    let bare_dollar = regex_lite_find_bare_dollar(output);
    assert!(
        bare_dollar.is_none(),
        "[{provider}] found leftover bare $identifier token '{}' in output:\n{output}",
        bare_dollar.unwrap_or_default()
    );
}

/// Minimal manual scan for `$identifier` NOT immediately followed by `{`
/// (i.e. not the start of a `${...}` interpolation). Avoids pulling in a
/// regex just for this narrow check.
fn regex_lite_find_bare_dollar(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let next = bytes.get(i + 1).copied();
            if let Some(c) = next {
                if c != b'{' && (c.is_ascii_alphabetic() || c == b'_') {
                    let start = i;
                    let mut j = i + 1;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    return Some(s[start..j].to_string());
                }
            }
        }
        i += 1;
    }
    None
}

/// For Bicep (azure), no output line's first non-whitespace characters may be
/// `#` — Bicep comments are `//`. For aws (CloudFormation-YAML) and gcp
/// (Terraform), `#` is a valid comment marker and must be allowed.
fn assert_comment_syntax_valid(output: &str, provider: &str) {
    if provider == "azure" {
        for (idx, line) in output.lines().enumerate() {
            let trimmed = line.trim_start();
            assert!(
                !trimmed.starts_with('#'),
                "[{provider}] line {} uses '#' comment syntax, invalid in Bicep (must be '//'): {:?}\nfull output:\n{output}",
                idx + 1,
                line
            );
        }
    }
}

/// Assert no malformed emitted VALUES. Unresolved refs / comment syntax were
/// already covered; this catches values that are syntactically present but
/// garbage — which is how the `tier = ""` (module default shadowed a template
/// binding) and `private_network = " "${...}""` (output-mapping written as a
/// live HCL interpolation, re-serialized with stray quotes + decor) defects
/// slipped through.
///
/// Applied to all providers. The `key = ""` and quote-wrapping patterns are
/// Terraform-shaped, but checking them everywhere is harmless: aws
/// (CloudFormation-YAML) and azure (Bicep) don't use `= "..."` assignment or
/// `${...}` the same way, so they can't false-positive on legitimate content.
fn assert_no_malformed_values(output: &str, provider: &str) {
    // (1) No empty-string assignment to a bound input (e.g. `tier = ""`). A bound
    // input rendering as `""` means its binding was dropped and a module default
    // (or nothing) leaked through.
    for (idx, line) in output.lines().enumerate() {
        let trimmed = line.trim();
        assert!(
            !trimmed.ends_with("= \"\""),
            "[{provider}] line {} assigns an empty string to a bound input \
             (dropped binding / shadowed by module default): {:?}\nfull output:\n{output}",
            idx + 1,
            line
        );
    }

    // (2) No malformed quote-wrapping around an interpolation, e.g.
    //     `private_network = " "${...}""` — stray space+quote prefix or doubled
    //     closing quotes. A clean interpolation is `key = "${...}"`.
    for pat in ["\" \"${", "}\"\"", "\"\"${", "= \" \""] {
        assert!(
            !output.contains(pat),
            "[{provider}] found malformed value wrapper {pat:?} in emitted output \
             (double-quoted / space-wrapped interpolation):\nfull output:\n{output}"
        );
    }
}

/// Per-resource NAME assertions. Each resource must render its OWN `name`
/// value, not the network's name leaking into every module. The root defect:
/// `ResolveContext` held a single flat GLOBAL bare-name alias, so `$name`
/// resolved to whichever resource bound `name` first (the network → "web-app")
/// for EVERY resource. Correct output binds each resource to its own name:
///   net → web-app, db → web-db, lb → web-app-lb, storage → web-app-assets.
///
/// Needles are provider-specific and anchored to each emitting resource so the
/// check is non-vacuous (e.g. the quoted `"web-app"` cannot be satisfied by
/// `"web-app-lb"`; `web-db subnet group` only appears in the db module's arm).
fn assert_resource_names(output: &str, provider: &str) {
    let needles: &[(&str, &str)] = match provider {
        // CloudFormation-YAML scalars (no quotes).
        "aws" => &[
            ("network name = web-app", "Value: web-app\n"),
            ("relational_db name = web-db", "web-db subnet group"),
            ("load_balancer name = web-app-lb", "Name: web-app-lb"),
            (
                "object_storage bucket = web-app-assets",
                "BucketName: web-app-assets",
            ),
        ],
        // Bicep single-quoted strings.
        "azure" => &[
            ("network name = web-app", "'web-app'"),
            ("relational_db name = web-db", "'web-db'"),
            ("load_balancer name = web-app-lb", "'web-app-lb'"),
            ("object_storage bucket = web-app-assets", "'web-app-assets'"),
        ],
        // Terraform double-quoted strings.
        "gcp" => &[
            ("network name = web-app", "\"web-app\""),
            ("relational_db name = web-db", "\"web-db\""),
            ("load_balancer name = web-app-lb", "\"web-app-lb\""),
            (
                "object_storage bucket = web-app-assets",
                "\"web-app-assets\"",
            ),
        ],
        other => panic!("unknown provider {other}"),
    };
    for (label, needle) in needles {
        assert!(
            output.contains(needle),
            "[{provider}] expected {label}: needle {needle:?} not found in output. \
             Each resource must render its OWN name, not the network's 'web-app'. \
             full output:\n{output}"
        );
    }
}

/// CloudFormation (aws) output must be ONE valid YAML document with a single
/// top-level `Resources:` mapping holding every module's resources. Each
/// module snippet carries its own `Resources:` header (so standalone module
/// compiles stay deployable); the assembler must merge them — a YAML parser
/// keeps only the LAST duplicate key, silently dropping every earlier module's
/// resources from a deploy.
fn assert_cloudformation_single_document(output: &str, provider: &str) {
    if provider != "aws" {
        return;
    }
    let headers = output
        .lines()
        .filter(|l| l.trim_end() == "Resources:")
        .count();
    assert_eq!(
        headers, 1,
        "[{provider}] expected exactly one top-level 'Resources:' header after \
         assembly merge, found {headers}:\nfull output:\n{output}"
    );

    let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(output).unwrap_or_else(|e| {
        panic!("[{provider}] compiled output is not parseable YAML: {e}\nfull output:\n{output}")
    });
    let resources = doc
        .get("Resources")
        .and_then(|r| r.as_mapping())
        .unwrap_or_else(|| {
            panic!("[{provider}] no top-level 'Resources' mapping in parsed output:\n{output}")
        });
    // Logical IDs carry the INSTANCE name (`${resource_id}` — the CamelCased
    // form of the template's resource name), not the module name, so that two
    // instances of one module cannot collide. web-app-stack.gtpl names these
    // resources net / db / storage / lb.
    for logical_id in [
        "NetVpc",
        "NetSubnetA",
        "NetSubnetB",
        "DbSubnetGroup",
        "DbCluster",
        "StorageBucket",
        "LbLoadBalancer",
    ] {
        assert!(
            resources.contains_key(logical_id),
            "[{provider}] merged 'Resources' mapping is missing logical id '{logical_id}' \
             (a module's resources were dropped by the merge):\nfull output:\n{output}"
        );
    }
}

/// The wired cross-resource reference (`subnet_ids = "${net.subnet_ids}"` in
/// the template) must land in the output as a NATIVE reference for each
/// target dialect — not as a quoted bare expression the provider would treat
/// as a string literal. The azure defect this pins: the network module
/// exported `vnet::subnet.id` bare, and the consumer's `'$subnet_ids'`
/// context turned it into the Bicep string literal `'vnet::subnet.id'`,
/// which deploys as garbage. Output mappings that are expressions must be
/// exported interpolation-wrapped (`${...}`) so quoted embedding yields a
/// live Bicep string interpolation.
fn assert_wired_refs_native(output: &str, provider: &str) {
    let (needles, forbidden): (&[&str], Option<&str>) = match provider {
        // db's subnet group and lb's Subnets both wire the network module's
        // two-subnet flow sequence.
        "aws" => (
            &[
                "SubnetIds: [!Ref NetSubnetA, !Ref NetSubnetB]",
                "Subnets: [!Ref NetSubnetA, !Ref NetSubnetB]",
            ],
            None,
        ),
        // The Application Gateway's dedicated subnet wires the network
        // module's nested-subnet reference as a live interpolation.
        "azure" => (
            &["id: '${NetVnet::subnet.id}'"],
            Some("'NetVnet::subnet.id'"),
        ),
        "gcp" => (
            &["private_network = \"${google_compute_network.Net.id}\""],
            None,
        ),
        other => panic!("unknown provider {other}"),
    };
    for needle in needles {
        assert!(
            output.contains(needle),
            "[{provider}] wired cross-resource reference did not render as a native \
             reference: expected {needle:?} in output:\n{output}"
        );
    }
    if let Some(bad) = forbidden {
        assert!(
            !output.contains(bad),
            "[{provider}] wired reference rendered as a quoted string literal {bad:?} \
             instead of a native interpolation:\nfull output:\n{output}"
        );
    }
}

/// The template's `outputs {}` block must be emitted as a NATIVE outputs
/// section for each dialect, with every `${resource.output}` reference
/// resolved to the producer's translated address. Template outputs used to be
/// parsed and silently discarded (docs advertised them regardless) — this
/// pins the emission feature.
fn assert_template_outputs_emitted(output: &str, provider: &str) {
    let needles: &[&str] = match provider {
        "aws" => &[
            "Outputs:",
            "  VpcId: # template output: vpc_id",
            "    Value: !Ref NetVpc",
            "  LbDnsName: # template output: lb_dns_name",
            "    Value: !GetAtt LbLoadBalancer.DNSName",
        ],
        "azure" => &[
            "output vpc_id string = '${NetVnet.id}'",
            "output db_endpoint string = '${DbServer.properties.fullyQualifiedDomainName}'",
        ],
        "gcp" => &[
            "output \"vpc_id\" {\n  value = \"${google_compute_network.Net.id}\"\n}",
            "output \"lb_dns_name\" {\n  value = \"${google_compute_global_forwarding_rule.Lb.ip_address}\"\n}",
        ],
        other => panic!("unknown provider {other}"),
    };
    for needle in needles {
        assert!(
            output.contains(needle),
            "[{provider}] template outputs section missing {needle:?}:\nfull output:\n{output}"
        );
    }
}

fn run_gate_for_provider(provider: &str) {
    let output = compile_example_stack_for_provider(provider);
    assert!(
        !output.trim().is_empty(),
        "[{provider}] compiled output is empty"
    );
    assert_no_unresolved_refs(&output, provider);
    assert_comment_syntax_valid(&output, provider);
    assert_no_malformed_values(&output, provider);
    assert_resource_names(&output, provider);
    assert_cloudformation_single_document(&output, provider);
    assert_wired_refs_native(&output, provider);
    assert_template_outputs_emitted(&output, provider);
}

#[test]
fn test_compile_example_stack_aws_produces_valid_output() {
    run_gate_for_provider("aws");
}

#[test]
fn test_compile_example_stack_gcp_produces_valid_output() {
    run_gate_for_provider("gcp");
}

#[test]
fn test_compile_example_stack_azure_produces_valid_bicep_comments() {
    run_gate_for_provider("azure");
}
