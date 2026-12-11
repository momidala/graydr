# Contributing to graydr

Thank you for considering a contribution to graydr. This document covers
what you need to know before submitting.

## Contributor License Agreement

Before your contribution can be accepted, you must agree to the
[Contributor License Agreement](CLA.md). By opening a pull request you
confirm that you have read the CLA and agree to its terms.

If you are contributing on behalf of an employer, or if your employer may
have rights to the work, please contact legal@momidala.com before submitting.

## Licensing

- `graydr` (compiler) is licensed under AGPL 3.0 with an output exception.
  See [LICENSE](LICENSE).
- `graydr-registry` is licensed under AGPL 3.0. See
  [graydr-registry/LICENSE](graydr-registry/LICENSE).

Your contributions to each crate will be licensed under the same terms.

## How to Contribute

1. Fork the repository and create a branch from `main`.
2. Make your changes. Add or update tests as appropriate.
3. Ensure `cargo test` passes in full (`cargo test --workspace`).
4. Ensure `cargo clippy --workspace` passes without warnings.
5. Open a pull request with a clear description of what changes and why.

## Testing and Definition of Done

graydr's "works end-to-end" bar is specific, and it exists because features were
once "proven" by unit tests that hand-built the compiler's intermediate state
while the real entry point never produced it:

> A feature's end-to-end claim must be backed by a test that drives the **real**
> entry point — `run_compile` (or the CLI, or the real `RegistryClient` against
> the real registry router) — and asserts on **real output**. A unit test that
> hand-constructs the intermediate representation the compiler is supposed to
> build does not count as end-to-end evidence.

The canonical patterns to follow (and extend) are:

- The **golden-output guard** (`graydr/tests/integration_golden.rs`) — compiles
  the examples and every reference module across aws/azure/gcp and asserts
  byte-identical output against committed fixtures. Regenerate fixtures only for
  a proven intentional change (`GRAYDR_UPDATE_GOLDEN=1`), never to make a failing
  assertion pass.
- The **output-validity gates** (`integration_output_validity.rs`,
  `integration_modules_a.rs`, `integration_modules_b.rs`) — assert the compiled
  output is valid for the target dialect.

Unit tests are still welcome for inner logic, but a new user-facing feature
needs a real-entry-point test. See `docs/architecture.md` §5 for the full
testing strategy.

## What We're Looking For

- Bug fixes with a test that demonstrates the fix
- Performance improvements with benchmarks where applicable
- Documentation improvements
- New reference modules following the conventions in
  `docs/module-style-guide.md`

For significant new features or changes to the language spec, please open
an issue for discussion before investing time in an implementation.

## Code Style

- Follow standard Rust idioms (`cargo fmt` before submitting)
- Error messages should be lowercase, no trailing punctuation
- Span information should be preserved through any new AST nodes
- New CLI flags should have help text consistent with existing flags

## Questions

Open an issue or start a discussion in the repository.
