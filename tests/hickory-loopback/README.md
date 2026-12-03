# Hickory loopback proof

Run `cargo test --locked --manifest-path tests/hickory-loopback/Cargo.toml` to check the pinned Hickory resolver against the workspace Smolith runtime. A local peer answers UDP queries, returns a truncated UDP reply followed by a TCP answer, and leaves a query unanswered to exercise the deadline.

The runtime implementation belongs to the test. It rejects explicit TCP bind addresses and does not provide a production resolver adapter.
