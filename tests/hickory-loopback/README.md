# Hickory loopback proof

Run `cargo test --locked --manifest-path tests/hickory-loopback/Cargo.toml` to check the pinned Hickory resolver against the workspace Smolith runtime. A local peer answers UDP queries, returns a truncated UDP reply followed by a TCP answer, and leaves a query unanswered to exercise the deadline.

The runtime implementation belongs to the test and does not provide a production resolver adapter. The TCP peer verifies an explicit source bind and observes connection closure after lookup cancellation and runtime teardown.

Run `python3 tests/hickory-loopback/package-proof.py` to stage the Smolith dependency closure in a local registry, run the same tests using the packaged crates, and compare its resolved dependency and feature graph with the source proof. It writes its package archives and graph outputs under `.work/tmp/` and makes no public registry upload.

The initial locked graph check has a 180-second limit. If a cold Git or registry fetch needs longer, prefetch with `cargo fetch --locked --manifest-path tests/hickory-loopback/Cargo.toml` before running the package proof.

For cross-target qualification, build the staged consumer with `cargo test --no-run --target <target>` using the same staging registry configuration, then run the resulting test executable on the native target. A successful cross-build alone does not exercise the loopback peers.

Cargo removes a Git URL and revision from a packaged dependency that also has a version. A local staging check confirmed that the resulting dependency resolves from the registry. On 2026-12-03, the original Hickory package names at version `0.26.3` were occupied on crates.io and Stuff by archives with different checksums.

The owned-name candidate is Hickory revision `08a36d601829e70096ed7eb1d18ce5eb23b43325`. Its `laputa-hickory-proto`, `laputa-hickory-net` and `laputa-hickory-resolver` packages preserve the corresponding `hickory_*` Rust library names. Their version `0.26.3` archives from a clean Git checkout had SHA-256 values `4cf150fff13af3a954cad1d0b85f66a49be22a03fb4360ddb7eda2055b75fbfa`, `45e88992d511543064cc69399e833f91c9026746ee95f03d74087a10fc38b6ab`, and `befe2513a57615287e98d6146286d5c78e4410eafd6872081f5ca3083fb8935d`, respectively. Each archive recorded that revision in `.cargo_vcs_info.json`.

A local registry served those three archives to a packaged dependency probe. Its resolver source and package feature graphs matched on x86-64 Linux musl, ARM64 Linux musl and macOS ARM64. This probe is not the HTTP adapter. The owned-name branch leaves two inherited CI package selectors unchanged; those selectors must be addressed before the branch can land. No registry publication is authorized by this evidence.

The staging probe is `owned-package-graph.py`. Set `PROOF_ROOT` to an isolated scratch directory containing a Smolith source export at `source`, and set `HICKORY_SOURCE` to a clean checkout of the recorded Hickory revision. The probe writes archives, a package probe, a consumer and graph outputs under `PROOF_ROOT`. Set `CARGO_TARGET_DIR` to scratch space before running it. The registry runs on loopback and proxies non-owned dependencies from crates.io.
