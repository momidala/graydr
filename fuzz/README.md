# Fuzzing graydr

`graydr/tests/integration_robustness.rs` is the always-on guard: it runs on
stable, in CI, on every push, and asserts the contract that matters —

> for all byte sequences, every parse entry point returns `Ok` or `Err`;
> it never panics and never aborts the process.

It generates structure-aware input from the grammar's own tokens and byte-
mutates valid sources, with a fixed seed so any failure is reproducible from
the case index it prints. It found a real defect on its first run: `graydr fmt`
parses independently of the compiler, so the nesting-depth guard added to the
three `parser::parse_*_file` entry points did not cover it, and `format_source`
still aborted (exit 134) on deeply nested input.

What it is **not** is coverage-guided. It has no feedback loop, no corpus
minimization, and no ability to discover a path it was not pointed at. For a
deeper campaign, use `cargo-fuzz`, which needs a nightly toolchain and so
cannot run in this project's stable CI matrix:

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
cargo +nightly fuzz run parse_module    # or parse_template / parse_fragment / format
```

Targets are not committed, because an unbuilt target rots into a liability. A
target is four lines and should drive the same entry points the robustness
harness does:

```rust
#![no_main]
use libfuzzer_sys::fuzz_target;
fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = graydr::parser::module::parse_module_file(s, "fuzz.gmod");
    }
});
```

Seed the corpus from `modules/*/*.gmod`, `examples/*.gtpl`, and
`graydr/tests/fixtures/` — real inputs get far deeper into a recursive-descent
parser than random bytes.

Anything a campaign finds should come back as a case in
`known_hazard_shapes_never_panic`, so the regression is guarded on stable
afterwards.
