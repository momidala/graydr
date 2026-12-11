//! Robustness harness: no input may panic or abort a parser.
//!
//! Every parse entry point is reachable from an UNTRUSTED file. A `.gmod` may
//! come from a registry or a colleague, and it is parsed before any governance,
//! validation, or lint logic runs. So the contract is narrow and absolute:
//!
//!   for all byte sequences, parse returns Ok or Err — it never panics,
//!   and it never aborts the process.
//!
//! `Err` is always an acceptable outcome here. This harness deliberately does
//! NOT assert that any particular input parses; it asserts only that failure is
//! reported rather than taken.
//!
//! Why this exists rather than a `cargo fuzz` target: coverage-guided fuzzing
//! needs a nightly toolchain, so it cannot run in this CI matrix or on a
//! contributor's stable checkout. This runs everywhere, every time, forever. It
//! is weaker than libFuzzer — no coverage feedback, no corpus minimization — so
//! `fuzz/README.md` documents how to point a real fuzzer at the same entry
//! points when a deeper campaign is wanted.
//!
//! The generator is seeded and fixed, so a failure here is reproducible from
//! the printed seed and case index rather than being a heisenbug.

use graydr::parser::fragment::parse_fragment_file;
use graydr::parser::module::parse_module_file;
use graydr::parser::template::parse_template_file;

/// xorshift64*: a deterministic PRNG, inlined to avoid a dependency whose
/// version could silently change the corpus between runs.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }

    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

/// Fragments of real graydr syntax, so generated input lands near the grammar
/// rather than being noise the lexer rejects on byte one. Structure-aware input
/// reaches far deeper into a recursive-descent parser than random bytes do.
const TOKENS: &[&str] = &[
    "module",
    "template",
    "fragment",
    "metadata",
    "interface",
    "inputs",
    "outputs",
    "validation",
    "generate",
    "case",
    "resource",
    "parameters",
    "include",
    "rule",
    "code",
    "depends_on",
    "{",
    "}",
    "[",
    "]",
    "(",
    ")",
    "=",
    ",",
    ":",
    "\"",
    "'",
    "\\",
    "$",
    "@",
    "#",
    "//",
    "/*",
    "*/",
    "<<-EOT",
    "EOT",
    "${",
    "%{",
    "$${",
    "\n",
    "  ",
    "\t",
    "\r\n",
    "aws",
    "azure",
    "gcp",
    "true",
    "false",
    "0",
    "1.2.3",
    "-1",
    "1e999",
    "0x10",
    "name",
    "provider",
    "region",
    "\u{0}",
    "\u{7f}",
    "é",
    "\u{1F600}",
    "\u{202E}",
    "\u{FEFF}",
];

/// Build one pseudo-random input from `TOKENS`.
fn generate(rng: &mut Rng, max_tokens: usize) -> String {
    let n = 1 + rng.below(max_tokens);
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(TOKENS[rng.below(TOKENS.len())]);
    }
    s
}

/// Byte-level mutations of a valid source. Historically the highest-yield
/// technique against a hand-written parser: the input stays structurally close
/// to something the parser accepts, so it gets deep before it goes wrong.
fn mutate(rng: &mut Rng, seed_src: &str) -> String {
    let mut bytes = seed_src.as_bytes().to_vec();
    if bytes.is_empty() {
        return String::new();
    }
    let edits = 1 + rng.below(8);
    for _ in 0..edits {
        let idx = rng.below(bytes.len());
        match rng.below(4) {
            0 => bytes[idx] = (rng.next() & 0xFF) as u8,
            1 => {
                bytes.remove(idx);
                if bytes.is_empty() {
                    return String::new();
                }
            }
            2 => bytes.insert(idx, *rng.pick(PUNCT)),
            _ => {
                // Duplicate a slice — grows nesting and repeats structure.
                let end = (idx + 1 + rng.below(16)).min(bytes.len());
                let chunk: Vec<u8> = bytes[idx..end].to_vec();
                let at = rng.below(bytes.len());
                for (i, b) in chunk.into_iter().enumerate() {
                    bytes.insert(at + i, b);
                }
            }
        }
        if bytes.len() > 64 * 1024 {
            bytes.truncate(64 * 1024);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Bytes worth splicing into a mutated source: the delimiters and sigils this
/// grammar gives meaning to.
const PUNCT: &[u8] = b"{}[]()\"'$@#\\\n\t";

const VALID_MODULE: &str = r#"module "m" {
  metadata {
    description            = "d"
    version                = "1.0.0"
    security_tier          = "low"
    cost_tier              = "standard"
    data_classification    = "internal"
    disaster_recovery_tier = "tier3"
    approval_required      = false
  }
  interface {
    inputs {
      name = { type = "string", required = true, sensitive = false }
    }
    outputs {
    }
  }
  validation {
    rule "r" {
      condition     = "$name != \"\""
      error_message = "e"
      severity      = "error"
    }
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

const VALID_TEMPLATE: &str = r#"template "t" {
  metadata {
    description = "d"
    version     = "1.0.0"
  }
  parameters {
    p {
      n = {}
    }
  }
  resource "r" {
    module = "m"
    inputs {
      name = "$p.n"
    }
  }
  outputs {
    o = "${r.url}"
  }
}
"#;

const VALID_FRAGMENT: &str = r#"fragment "f" {
  code = <<-EOT
    key: value
  EOT
}
"#;

/// Drive every parse entry point with `src`. Returning normally means the
/// contract held; a panic fails the test, and a stack overflow aborts the test
/// binary — both are detected.
fn parse_all(src: &str) {
    let _ = parse_module_file(src, "fuzz.gmod");
    let _ = parse_template_file(src, "fuzz.gtpl");
    let _ = parse_fragment_file(src, "fuzz.gfrag");
    // The formatter parses independently of the compiler, so it needs its own
    // pass — a panic here would crash `graydr fmt` on a file the compiler
    // merely rejects.
    let _ = graydr::fmt::format_source(src);
}

#[test]
fn generated_input_never_panics() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..4000 {
        let src = generate(&mut rng, 60);
        // Printed only on failure — the harness captures stdout for passing
        // tests — so a crash names the exact case to replay.
        println!("case {case}: {src:?}");
        parse_all(&src);
    }
}

#[test]
fn mutated_valid_sources_never_panic() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for (seed_name, seed_src) in [
        ("module", VALID_MODULE),
        ("template", VALID_TEMPLATE),
        ("fragment", VALID_FRAGMENT),
    ] {
        for case in 0..2000 {
            let src = mutate(&mut rng, seed_src);
            println!("{seed_name} case {case}: {src:?}");
            parse_all(&src);
        }
    }
}

/// Inputs shaped to hit the specific hazards this codebase has already been
/// bitten by, rather than relying on the generator to rediscover them.
#[test]
fn known_hazard_shapes_never_panic() {
    let mut cases: Vec<String> = vec![
        String::new(),
        "\u{0}".repeat(1000),
        "\"".repeat(5000),
        "\\".repeat(5000),
        "$".repeat(5000),
        "${".repeat(3000),
        "<<-EOT".repeat(500),
        "\u{FEFF}module \"m\" {}".to_string(),
        // Lone surrogates cannot appear in a Rust &str; the closest reachable
        // hazard is unpaired combining marks and a right-to-left override.
        "\u{202E}module \"m\" { }".to_string(),
        "module \"\u{1F600}\" { }".to_string(),
    ];

    // Deep nesting in every position the depth guard has to understand, well
    // past its limit. These must produce an error, never a stack overflow.
    for depth in [200usize, 2000, 20_000] {
        cases.push(format!("a = {}{}", "[".repeat(depth), "]".repeat(depth)));
        cases.push(format!("a = {}", "[".repeat(depth)));
        cases.push(format!("a = \"${{{}}}\"", "[".repeat(depth)));
        cases.push(format!("a = \"%{{{}}}\"", "{".repeat(depth)));
        cases.push("{".repeat(depth));
        cases.push(format!("a = {}1{}", "(".repeat(depth), ")".repeat(depth)));
    }

    for (i, src) in cases.iter().enumerate() {
        println!("hazard case {i} (len {})", src.len());
        parse_all(src);
    }
}
