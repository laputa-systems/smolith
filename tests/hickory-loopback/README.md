# Hickory loopback proof

Run `cargo test --locked --manifest-path tests/hickory-loopback/Cargo.toml` to check the pinned Hickory resolver against the workspace Smolith runtime. A local peer answers UDP queries, returns a truncated UDP reply followed by a TCP answer, and leaves a query unanswered to exercise the deadline.

The runtime implementation belongs to the test and does not provide a production resolver adapter. The TCP peer verifies an explicit source bind and observes connection closure after lookup cancellation and runtime teardown.

Run `python3 tests/hickory-loopback/package-proof.py` to stage the Smolith dependency closure in a local registry, run the same tests using the packaged crates, and compare its resolved dependency and feature graph with the source proof. It writes its package archives and graph outputs under `.work/tmp/` and makes no public registry upload.

The initial locked graph check has a 180-second limit. If a cold Git or registry fetch needs longer, prefetch with `cargo fetch --locked --manifest-path tests/hickory-loopback/Cargo.toml` before running the package proof.

For cross-target qualification, build the staged consumer with `cargo test --no-run --target <target>` using the same staging registry configuration, then run the resulting test executable on the native target. A successful cross-build alone does not exercise the loopback peers.
