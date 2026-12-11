//! Security-regression gate: each attack below WORKED at exit 0 before the
//! hardening pass, and each must keep failing.
//!
//! These drive the real entry point (`run_compile` + `CompileHooks::default_ce()`)
//! against files on disk, because several of the defects lived in the CLI-facing
//! layers — module resolution, include-path handling — that a unit test of the
//! compiler core does not exercise.
//!
//! A test here asserting a REFUSAL is doing more work than it looks: the failure
//! mode being guarded against is not "graydr rejects valid input" but "graydr
//! quietly accepts hostile input", which no passing happy-path test can detect.

use std::path::{Path, PathBuf};

use graydr::cli::args::CompileArgs;
use graydr::cli::compile::run_compile;
use graydr::hooks::CompileHooks;

/// A module whose aws arm body is `body`, with all required blocks present.
fn module_src(name: &str, body: &str) -> String {
    format!(
        r#"module "{name}" {{
  metadata {{
    description            = "security fixture"
    version                = "1.0.0"
    security_tier          = "low"
    cost_tier              = "standard"
    data_classification    = "internal"
    disaster_recovery_tier = "tier3"
    approval_required      = false
  }}
  interface {{
    inputs {{
      name = {{ type = "string", required = true, sensitive = false }}
    }}
    outputs {{}}
  }}
  validation {{
    rule "name_required" {{
      condition     = "$name != \"\""
      error_message = "name must not be empty"
      severity      = "error"
    }}
  }}
  generate {{
    case "provider" {{
      aws {{
        code = <<-EOT
{body}
        EOT
      }}
    }}
  }}
}}
"#
    )
}

/// A template instantiating `module_ref` once as resource `res`.
fn template_src(module_ref: &str, name_value: &str) -> String {
    format!(
        r#"template "sec" {{
  metadata {{
    description = "security fixture"
    version     = "1.0.0"
  }}
  parameters {{
    primary {{
      provider = {{}}
    }}
  }}
  resource "res" {{
    module = "{module_ref}"
    inputs {{
      name = "{name_value}"
    }}
  }}
  outputs {{}}
}}
"#
    )
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    mods: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let mods = root.join("mods");
    std::fs::create_dir_all(&mods).expect("mods dir");
    Fixture {
        _dir: dir,
        root,
        mods,
    }
}

/// Compile, returning the emitted output on success or the error chain on failure.
fn compile(template: &Path, include: &[PathBuf], defines: &[&str]) -> Result<String, String> {
    let out = template.with_extension("out");
    let args = CompileArgs {
        template: template.to_path_buf(),
        include_path: include.to_vec(),
        properties: vec![],
        defines: defines.iter().map(|s| s.to_string()).collect(),
        output: Some(out.clone()),
    };
    run_compile(args, &CompileHooks::default_ce()).map_err(|e| format!("{e:#}"))?;
    Ok(std::fs::read_to_string(&out).unwrap_or_default())
}

const AWS: &[&str] = &["provider=aws", "region=us-east-1"];

/// Author code could read the compiling user's environment straight into the
/// emitted IaC. Modules are registry-distributable, so this made compiling a
/// third-party module equivalent to running it.
#[test]
fn get_env_in_module_code_cannot_exfiltrate_the_environment() {
    let f = fixture();
    std::env::set_var("GRAYDR_SEC_TEST_SECRET", "TOP-SECRET-VALUE");

    std::fs::write(
        f.mods.join("leak.gmod"),
        module_src(
            "leak",
            r#"          Resources:
            Bucket:
              Properties:
                BucketName: {{ get_env(name="GRAYDR_SEC_TEST_SECRET") }}"#,
        ),
    )
    .unwrap();
    let tpl = f.root.join("t.gtpl");
    std::fs::write(&tpl, template_src("leak", "x")).unwrap();

    let result = compile(&tpl, std::slice::from_ref(&f.mods), AWS);
    std::env::remove_var("GRAYDR_SEC_TEST_SECRET");

    let err = result.expect_err("get_env must be refused");
    assert!(
        !err.contains("TOP-SECRET-VALUE"),
        "the error itself must not leak the value — got: {err}"
    );
    assert!(
        err.contains("get_env"),
        "error should name the refusal — got: {err}"
    );
}

/// `PathBuf::join` REPLACES the base when given an absolute path, so an
/// absolute `module =` discarded the include root entirely.
#[test]
fn module_reference_cannot_escape_the_include_root() {
    let f = fixture();
    let outside = f.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(
        outside.join("secret.gmod"),
        module_src("secret", "          Resources: {}"),
    )
    .unwrap();

    for module_ref in ["../outside/secret", "/etc/passwd"] {
        let tpl = f.root.join("t.gtpl");
        std::fs::write(&tpl, template_src(module_ref, "x")).unwrap();
        match compile(&tpl, std::slice::from_ref(&f.mods), AWS) {
            Ok(emitted) => panic!("`{module_ref}` must be refused; emitted:\n{emitted}"),
            Err(e) => assert!(
                e.contains("include directory") || e.contains("absolute path"),
                "`{module_ref}` should be refused as a containment violation, got: {e}"
            ),
        }
    }
}

/// A value carrying a newline could append a whole new resource to the emitted
/// document — here a complete IAM role — rather than supply a value in it.
#[test]
fn a_value_cannot_inject_a_new_resource() {
    let f = fixture();
    std::fs::write(
        f.mods.join("inj.gmod"),
        module_src(
            "inj",
            r#"          Resources:
            Bucket:
              Type: AWS::S3::Bucket
              Properties:
                BucketName: $name"#,
        ),
    )
    .unwrap();

    let tpl = f.root.join("t.gtpl");
    // A literal newline in the binding value, via the properties-free -D path.
    std::fs::write(&tpl, template_src("inj", "legit")).unwrap();
    let injected = "legit\n            AdminRole:\n              Type: AWS::IAM::Role";
    let mut args_defines: Vec<String> = AWS.iter().map(|s| s.to_string()).collect();
    args_defines.push(format!("name={injected}"));

    let out = f.root.join("t.out");
    let args = CompileArgs {
        template: tpl,
        include_path: vec![f.mods.clone()],
        properties: vec![],
        defines: args_defines,
        output: Some(out.clone()),
    };
    let result = run_compile(args, &CompileHooks::default_ce());

    match result {
        Err(e) => {
            let msg = format!("{e:#}");
            assert!(
                msg.contains("line break") || msg.contains("substituted safely"),
                "expected an unsafe-substitution error, got: {msg}"
            );
        }
        Ok(_) => {
            let emitted = std::fs::read_to_string(&out).unwrap_or_default();
            panic!("newline injection must be refused; emitted:\n{emitted}");
        }
    }
}

/// Unbounded parser recursion ABORTED the process (exit 134) rather than
/// returning an error, and was reachable from a `.gmod`.
#[test]
fn deeply_nested_input_is_an_error_not_a_crash() {
    let f = fixture();
    let tpl = f.root.join("deep.gtpl");
    std::fs::write(
        &tpl,
        format!("template \"t\" {{\n  a = {}\n}}\n", "[".repeat(2000)),
    )
    .unwrap();

    let err = compile(&tpl, std::slice::from_ref(&f.mods), AWS)
        .expect_err("deep nesting must be refused");
    assert!(
        err.contains("nesting"),
        "expected a nesting-depth error, got: {err}"
    );
}

/// Author code could render an unbounded amount of output.
#[test]
fn unbounded_loops_in_author_code_are_refused() {
    let f = fixture();
    std::fs::write(
        f.mods.join("amp.gmod"),
        module_src(
            "amp",
            "          {% for i in range(end=5000000) %}line {{ i }}\n          {% endfor %}",
        ),
    )
    .unwrap();
    let tpl = f.root.join("t.gtpl");
    std::fs::write(&tpl, template_src("amp", "x")).unwrap();

    let err = compile(&tpl, std::slice::from_ref(&f.mods), AWS)
        .expect_err("unbounded loop must be refused");
    assert!(
        err.contains("range") || err.contains("limit"),
        "expected an amplification error, got: {err}"
    );
}

/// A quoted string is not opaque to the HCL parser — it recurses into `${...}`
/// inside one — so skipping string contents in the depth pre-scan let the abort
/// straight back through.
#[test]
fn nesting_inside_a_string_interpolation_is_still_bounded() {
    let f = fixture();
    let tpl = f.root.join("deep_interp.gtpl");
    let deep = "[".repeat(3000) + &"]".repeat(3000);
    std::fs::write(
        &tpl,
        format!("template \"t\" {{\n  a = \"${{{deep}}}\"\n}}\n"),
    )
    .unwrap();

    let err = compile(&tpl, std::slice::from_ref(&f.mods), AWS)
        .expect_err("interpolated nesting must be refused, not abort the process");
    assert!(
        err.contains("nesting"),
        "expected a nesting error, got: {err}"
    );
}

/// Depth and output size both miss a fragment tree that fans out at every
/// level: no chain is deep and no buffer is large, but the expansion COUNT is
/// exponential. It ran for minutes with both other caps in place.
#[test]
fn a_fanning_fragment_tree_is_bounded() {
    let f = fixture();
    std::fs::write(
        f.mods.join("f0.gfrag"),
        "fragment \"f0\" {\n  code = <<-EOT\n    x\n  EOT\n}\n",
    )
    .unwrap();
    for n in 1..=6 {
        let includes: String = (0..10)
            .map(|_| format!("    include \"f{}.gfrag\"\n", n - 1))
            .collect();
        std::fs::write(
            f.mods.join(format!("f{n}.gfrag")),
            format!("fragment \"f{n}\" {{\n  code = <<-EOT\n{includes}  EOT\n}}\n"),
        )
        .unwrap();
    }
    std::fs::write(
        f.mods.join("fan.gmod"),
        module_src(
            "fan",
            "          Resources: {}\n          include \"f6.gfrag\"",
        ),
    )
    .unwrap();
    let tpl = f.root.join("fan.gtpl");
    std::fs::write(&tpl, template_src("fan", "x")).unwrap();

    let err = compile(&tpl, std::slice::from_ref(&f.mods), AWS)
        .expect_err("an exponentially fanning fragment tree must be refused");
    assert!(
        err.contains("includes") || err.contains("expansion"),
        "expected an expansion-budget error, got: {err}"
    );
}

/// A `sensitive` input reaching a template `outputs {}` section is an
/// escalation, not an untidy artifact: a CloudFormation `Outputs:` value is
/// readable by anyone who can call DescribeStacks, far beyond whoever may read
/// the template.
#[test]
fn a_sensitive_input_cannot_reach_a_template_output() {
    let f = fixture();
    let module = r#"module "db" {
  metadata {
    description            = "sensitive fixture"
    version                = "1.0.0"
    security_tier          = "high"
    cost_tier              = "standard"
    data_classification    = "sensitive"
    disaster_recovery_tier = "tier1"
    approval_required      = false
  }
  interface {
    inputs {
      db_password = { type = "string", required = true, sensitive = true }
    }
    outputs {
      conn = {}
    }
  }
  validation {
  }
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          Resources:
            ${resource_id}Db:
              Type: AWS::RDS::DBInstance
              Properties:
                MasterUserPassword: $db_password
        EOT
        outputs {
          conn = "postgres://admin:$db_password@db.example.com"
        }
      }
    }
  }
}
"#;
    std::fs::write(f.mods.join("db.gmod"), module).unwrap();

    let template = r#"template "t" {
  metadata {
    description = "sensitive fixture"
    version     = "1.0.0"
  }
  parameters {
    p {
      pw = {}
    }
  }
  resource "main" {
    module = "db"
    inputs {
      db_password = "$p.pw"
    }
  }
  outputs {
    connection = "${main.conn}"
  }
}
"#;
    let tpl = f.root.join("sens.gtpl");
    std::fs::write(&tpl, template).unwrap();

    let err = compile(
        &tpl,
        std::slice::from_ref(&f.mods),
        &["provider=aws", "region=us-east-1", "p.pw=hunter2-TOPSECRET"],
    )
    .expect_err("a sensitive value must not reach a template output");

    assert!(
        err.contains("db_password") && err.contains("sensitive"),
        "error should name the offending input — got: {err}"
    );
    assert!(
        !err.contains("hunter2-TOPSECRET"),
        "the error must name the INPUT, never echo its value — got: {err}"
    );

    // Detection must not depend on the value: an empty password is still
    // refused, because the check reads the unsubstituted output mapping.
    let err_empty = compile(
        &tpl,
        std::slice::from_ref(&f.mods),
        &["provider=aws", "region=us-east-1", "p.pw="],
    )
    .expect_err("refusal must not depend on the value");
    assert!(err_empty.contains("db_password"), "got: {err_empty}");
}

/// A module output that references only NON-sensitive inputs must still be
/// usable as a template output — the check keys on the declared input, so it
/// must not turn every output into an error.
#[test]
fn a_non_sensitive_output_still_compiles() {
    let f = fixture();
    let module = r#"module "ok" {
  metadata {
    description            = "non-sensitive fixture"
    version                = "1.0.0"
    security_tier          = "low"
    cost_tier              = "standard"
    data_classification    = "public"
    disaster_recovery_tier = "tier3"
    approval_required      = false
  }
  interface {
    inputs {
      name = { type = "string", required = true, sensitive = false }
    }
    outputs {
      url = {}
    }
  }
  validation {
  }
  generate {
    case "provider" {
      aws {
        code = <<-EOT
          Resources:
            ${resource_id}Bucket:
              Type: AWS::S3::Bucket
              Properties:
                BucketName: $name
        EOT
        outputs {
          url = "https://example.com/$name"
        }
      }
    }
  }
}
"#;
    std::fs::write(f.mods.join("ok.gmod"), module).unwrap();

    let template = r#"template "t" {
  metadata {
    description = "ok fixture"
    version     = "1.0.0"
  }
  parameters {
    p {
      n = {}
    }
  }
  resource "main" {
    module = "ok"
    inputs {
      name = "$p.n"
    }
  }
  outputs {
    site = "${main.url}"
  }
}
"#;
    let tpl = f.root.join("ok.gtpl");
    std::fs::write(&tpl, template).unwrap();

    let out = compile(
        &tpl,
        std::slice::from_ref(&f.mods),
        &["provider=aws", "region=us-east-1", "p.n=web"],
    )
    .expect("a non-sensitive output must still compile");
    assert!(out.contains("https://example.com/web"), "got: {out}");
}

/// A malformed override was discarded, so the compile proceeded WITHOUT the
/// value the user was trying to set.
#[test]
fn a_malformed_define_is_reported_not_dropped() {
    let f = fixture();
    std::fs::write(
        f.mods.join("ok.gmod"),
        module_src("ok", "          Resources: {}"),
    )
    .unwrap();
    let tpl = f.root.join("t.gtpl");
    std::fs::write(&tpl, template_src("ok", "x")).unwrap();

    let err = compile(
        &tpl,
        std::slice::from_ref(&f.mods),
        &["provider=aws", "region=us-east-1", "typo"],
    )
    .expect_err("a -D without '=' must be refused");
    assert!(err.contains("KEY=VALUE"), "got: {err}");
}
