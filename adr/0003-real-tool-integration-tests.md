# 3. Integration tests drive the real package managers against live registries

**Status:** accepted · **Date:** 2026-11-29

## Context

cooldown's correctness rests on what each package manager actually does: how it resolves a range,
what it writes into its lock, which verdict its own currency check gives, and whether it accepts a
lock cooldown changed. The network-free conformance tests check cooldown's own logic against
captured or hand-written inputs, so they cannot notice when cooldown's reading of a tool drifts
from the tool. A tool's next release can change any of these behaviors.

## Decision

**The integration suite runs the real tools.** The `convergence_*` test binaries generate their
fixtures on the fly and run against the live public registries. Where an adapter drives a package
manager (`cargo`, `go`, `uv`, Poetry, npm, pnpm, Yarn, Bun, Deno, Bundler, Mix, Maven, Gradle,
SwiftPM, pixi), the suite runs that tool and holds cooldown to what it reports and accepts. The pip
suite runs cooldown's own `requirements.txt` reader and rewriter against PyPI, since pip keeps no
lock to verify.

**The tool versions the repository controls are pinned.** CI installs the mise-managed tools at the
exact versions `mise.toml` pins, so a run does not depend on what a machine has installed. Cargo comes from the exact Rust pin ([0006](0006-exact-rust-toolchain.md)). Swift comes
from the Linux and macOS runner images, and the Swift suite does not run on Windows, whose image
has none. The `conda` executable has no mise backend, so CI does not install it, and the conda
lock reader is covered by network-free unit tests; pixi, which shares the `cooldown-conda` crate,
has a live suite. Pinning narrows the tools as a source of drift, though Swift can still vary with the runner image,
and the registries keep changing.

**The suite is split from the unit tests by nextest, not by `#[ignore]`.** The default profile in
`.config/nextest.toml` excludes every `convergence_*`, `e2e*`, and `integration_test(s)` binary and
`integration_test(s)::` module, so `cargo t` and `task test` stay offline and fast. The
`integration` profile runs exactly those, and `ci` runs everything. A test that uses
`skip_if_missing!` skips when its executable is absent locally, and fails instead whenever `CI` is
set, since CI must provision every tool it runs; the Yarn Berry suite checks the presence and
version of its Yarn itself.

## Consequences

- A change to a tool's behavior shows up as a failing convergence test as soon as the pin moves,
  rather than in a user's project.
- The suite depends on the network and the registries' availability. A registry's rate limit or
  outage fails a run without any change in cooldown, so a red integration job is checked against
  the same job on `main` before it is blamed on a change. Test groups in `.config/nextest.toml`
  cap the concurrency of the Cargo, Go, npm, and PyPI suites they name, to stay below rate limits.
- Bumping a pinned tool is a change of its own, tested like any other.

## Alternatives rejected

- **Mocked registries and recorded tool output.** Hermetic and fast, but they freeze the behavior
  cooldown must keep up with, so they cannot catch the drift this suite exists for.
- **Tools from the developer's or runner's environment.** No two runs would test the same tools.

## References

- `mise.toml` (header) and `mise.lock`.
- `.config/nextest.toml`.
- The `integration` job in `.github/workflows/test.yaml`.
