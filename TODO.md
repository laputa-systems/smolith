Prefix: SMOL
Next: 34

HTTP findings use the H12T prefix and stay in [docs/h12tiny/TODO.md](docs/h12tiny/TODO.md). Their numbers are unchanged.

This file remains the authoritative queue. The records in `work/tickets/` are a staged projection for cutover review, not a second writable queue; retain these descriptions and acceptance details until a reviewed cutover replaces them.

### SMOL-15 · P3 · Hyper FFI and capi are compiled but neither executed nor consumed

- **Decision:** [SMOL-15/ffi](work/decisions/SMOL-15-ffi.json)
- **Area:** Needs owner · Hyper FFI
- **Where:** crates/laputa-hyper-futures-lite/src/ffi/, crates/laputa-hyper-futures-lite/capi/, .github/workflows/ci.yml:50
- **Problem:** CI compiles the ffi feature under RUSTFLAGS=--cfg hyper_unstable_ffi (cargo check, ci.yml:50-51) but no repository check runs its tests or builds capi, and no workspace crate or documented consumer uses the C API. It is inherited upstream surface with no evidence that it works in this fork.
- **Recommendation:** Owner decision: either remove the ffi feature, src/ffi and capi from the fork, or keep them and add an executed FFI test lane (cargo test --features ffi under the unstable cfg) to CI.
- **Fix with:** dead-code-archaeology
- **Effort:** S

### SMOL-16 · P3 · CI verify job has no timeout

- **Area:** CI
- **Where:** .github/workflows/ci.yml:23; .github/workflows/macos.yml:18
- **Problem:** The verify job runs make lint and make test with no timeout-minutes, and the separately dispatched macOS test job in .github/workflows/macos.yml has none either (the job moved out of ci.yml in 6903952). A hung accept_descriptor_exhaustion test before #24 held a Linux runner for over an hour before it was cancelled by hand.
- **Recommendation:** Add timeout-minutes to the verify job in ci.yml and the macos job in macos.yml, sized from recent run durations with headroom. Routine timeout sizing is delegated; the former six-minute observation is historical.
- **Fix with:** none
- **Effort:** S

### SMOL-17 · P4 · Lint baseline: the Hyper fork inherits the upstream clippy restriction group and make lint reports about 2,400 diagnostics

- **Area:** lint baseline
- **Where:** crates/laputa-hyper-futures-lite/Cargo.toml ([lints.clippy] restriction = warn), crates/laputa-h2-futures-lite/Cargo.toml, crates/h12tiny-client/Cargo.toml and crates/h12tiny-server/Cargo.toml (manifest warnings)
- **Problem:** `make lint` exits 0 but prints about 2,400 warning diagnostics (65 distinct messages) at base 5c794c6: 673 `unwrap()` on a Result, 408 `#[test]` outside a `#[cfg(test)]` module, 301 `allow` without a reason, 284 `#[allow]`, mostly in the Hyper fork and its tests because the fork keeps hyper's `restriction` group at warn. The manifests also warn about `package.readme` (`cargo::manual_readme`) in both protocol forks and about unused dependencies (h12tiny-client: `futures-util`, `h12tiny-client-normalize`, `h12tiny-core`; h12tiny-server: `async-net`, `futures-util`, `h12tiny-core`). No lint is denied, so a real warning cannot stand out and CI cannot gate on a clean run.
- **Recommendation:** Check each feature set before removing the six reported unused dependencies; the compiler reports them for the default make lint feature set only. Drop or silence readme only if the owner wants it, and decide whether the fork keeps the restriction group; if it stays, allow upstream test style groups with reasoned entries. Do not edit pristine upstream files for style. Record the make lint warning count before and after in the PR.
- **Fix with:** none
- **Effort:** M

### SMOL-24 · P4 · Decide whether manually invoked benchmark fixtures remain supported

- **Decision:** [SMOL-24/fixtures](work/decisions/SMOL-24-fixtures.json)
- **Area:** benchmark tooling
- **Where:** benchmarks/twelve-dollar/tests/cancel-macos.sh; benchmarks/twelve-dollar/tests/cancel-smoke.sh; benchmarks/twelve-dollar/tests/summarize-latency.sh
- **Problem:** These executable test fixtures have no documented or automated invocation found by name. The Twelve Dollar benchmark was retired on 2026-12-09 (docs/roadmap.md, 7b18173), which preserves the benchmark directory, its useful tests and recorded results as historical material and does not authorize deleting them, so whether manual invocation of these fixtures remains a maintained entry point is still undecided.
- **Recommendation:** Owner decision: if manual invocation is still wanted, document and maintain the entry points; otherwise mark them as unmaintained historical material. Do not remove them without a superseding owner decision, since the retirement note preserves the tests.
- **Fix with:** dead-code-archaeology
- **Effort:** S

