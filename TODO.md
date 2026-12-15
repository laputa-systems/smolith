Prefix: SMOL
Next: 34

HTTP findings use the H12T prefix and stay in [docs/h12tiny/TODO.md](docs/h12tiny/TODO.md). Their numbers are unchanged.

### SMOL-33 · P3 · Release the response shutdown handle to h12tiny-client-sync 0.9 consumers

- **Area:** HTTP client
- **Where:** `crates/h12tiny-client-sync/src/lib.rs`; parked branch `backport/h12tiny-0.9-response-shutdown` (`448a24c`, based on the 0.9.0 release commit `a46e540`)
- **Problem:** #12 added the shutdown-only handle for a blocking response body on main. ctrs uses the published h12tiny-client-sync 0.9.0, so a cancelled pull still waits out a stalled body read until the read deadline. The backport branch carries the same handle onto 0.9.0, but it has not been verified or published.
- **Recommendation:** Either publish the backport as a 0.9 patch release or move ctrs to the next release that contains #12, then delete the branch.
- **Fix with:** none
- **Effort:** S

### SMOL-14 · P3 · h12tiny-server: an established HTTP/2 connection with no streams has no idle bound

- **Area:** HTTP server lifecycle
- **Where:** crates/h12tiny-server/src/lifecycle.rs (production), crates/h12tiny-server/src/conn/auto.rs (Builder::http2 configuration), docs/h12tiny/limits.md
- **Problem:** A cleartext peer that sends the full HTTP/2 preface and then nothing was observed to retain the only connection slot beyond a 50 ms setup deadline, because the deadline ends after the preface. HTTP/1 has header_read_timeout, which production() sets to 10 s and which also bounds an idle keep-alive wait; HTTP/2 has no equivalent, and production() configures no HTTP/2 keep-alive interval or idle timeout. Hyper's server HTTP/2 builder exposes keep_alive_interval and keep_alive_timeout (crates/laputa-hyper-futures-lite/src/server/conn/http2.rs:231-243), but h12tiny-server's Http2Builder does not expose them (crates/h12tiny-server/src/conn/auto.rs:888-927) and production() sets neither. This is a missing idle bound rather than a setup deadline regression.
- **Recommendation:** Decide the production bound for an HTTP/2 connection with no open streams (an idle timeout, or Hyper's HTTP/2 keep-alive interval and timeout, which use the timer `production()` already installs), expose it through h12tiny-server's Builder::http2, and record it in docs/h12tiny/limits.md. Acceptance: a regression test shows an idle HTTP/2 peer is closed under `production()` while a connection with an active stream is not; make test and make lint.
- **Fix with:** lifecycle-concurrency
- **Effort:** M

### SMOL-15 · P3 · Hyper FFI and capi are compiled but neither executed nor consumed

- **Area:** Needs owner · Hyper FFI
- **Where:** crates/laputa-hyper-futures-lite/src/ffi/, crates/laputa-hyper-futures-lite/capi/, .github/workflows/ci.yml:50
- **Problem:** CI compiles the ffi feature under RUSTFLAGS=--cfg hyper_unstable_ffi (cargo check, ci.yml:50-51) but no repository check runs its tests or builds capi, and no workspace crate or documented consumer uses the C API. It is inherited upstream surface with no evidence that it works in this fork.
- **Recommendation:** Owner decision: either remove the ffi feature, src/ffi and capi from the fork, or keep them and add an executed FFI test lane (cargo test --features ffi under the unstable cfg) to CI.
- **Fix with:** dead-code-archaeology
- **Effort:** S

### SMOL-16 · P3 · CI verify job has no timeout

- **Area:** Needs owner · CI
- **Where:** .github/workflows/ci.yml:23; .github/workflows/macos.yml:18
- **Problem:** The verify job runs make lint and make test with no timeout-minutes, and the separately dispatched macOS test job in .github/workflows/macos.yml has none either (the job moved out of ci.yml in 6903952). A hung accept_descriptor_exhaustion test before #24 held a Linux runner for over an hour before it was cancelled by hand.
- **Recommendation:** Owner decision on CI work: add timeout-minutes to the verify job in ci.yml and the macos job in macos.yml, sized from recent run durations (about 6 minutes for verify) with headroom.
- **Fix with:** none
- **Effort:** S

### SMOL-18 · P3 · HTTP/2 DATA frames lack malformed padding regression coverage

- **Area:** HTTP/2 framing
- **Where:** crates/laputa-h2-futures-lite/src/frame/util.rs; crates/laputa-h2-futures-lite/tests/h2-tests/tests/codec_read.rs
- **Problem:** The DATA frame tests cover valid padding but do not exercise an absent padding length or a padding length exceeding the payload; the frame parser rejects these in strip_padding, leaving those protocol boundaries unguarded.
- **Recommendation:** Add wire-level tests for both invalid boundaries and verify the resulting protocol error.
- **Fix with:** none
- **Effort:** M

### SMOL-19 · P3 · HTTP/2 receive window expansion lacks update coverage

- **Area:** HTTP/2 flow control
- **Where:** crates/laputa-h2-futures-lite/tests/h2-tests/tests/flow_control.rs
- **Problem:** The inherited expand_window_sends_window_update and expand_window_calls_are_coalesced tests are ignored empty functions, so they do not guard window update emission or coalescing.
- **Recommendation:** Add observable flow-control tests for window expansion and update coalescing.
- **Fix with:** none
- **Effort:** M

### SMOL-20 · P3 · HTTP/2 connection window update overflow lacks coverage

- **Area:** HTTP/2 flow control
- **Where:** crates/laputa-h2-futures-lite/tests/h2-tests/tests/flow_control.rs; crates/laputa-h2-futures-lite/src/proto/streams/flow_control.rs
- **Problem:** The inherited recv_window_update_causes_overflow test is ignored and empty. poll_capacity_woken_on_library_reset covers stream-window overflow, but no connection-window overflow assertion was found.
- **Recommendation:** Add a peer connection WINDOW_UPDATE that overflows the permitted window and assert the connection-level protocol error.
- **Fix with:** none
- **Effort:** M

### SMOL-21 · P3 · HTTP/2 received reset capacity release lacks coverage

- **Area:** HTTP/2 flow control
- **Where:** crates/laputa-h2-futures-lite/tests/h2-tests/tests/flow_control.rs
- **Problem:** The inherited stream_close_by_recv_reset_frame_releases_capacity test is ignored and empty; the neighboring test covers a sent reset, leaving received-reset capacity release unguarded.
- **Recommendation:** Add a test showing that a received reset releases connection capacity for other streams.
- **Fix with:** none
- **Effort:** M

### SMOL-22 · P3 · HTTP/2 client request version boundary lacks coverage

- **Area:** HTTP/2 client
- **Where:** crates/laputa-h2-futures-lite/tests/h2-tests/tests/client_request.rs; crates/laputa-h2-futures-lite/src/client.rs
- **Problem:** The inherited request_with_h1_version test is ignored and empty, so it does not establish the behavior of an HTTP/1-version request passed to the HTTP/2 client. The client docs (crates/laputa-h2-futures-lite/src/client.rs:430-442, "A note on HTTP versions") say a request with a version below 2.0 preserves HTTP/1.1 characteristics: host headers are permitted and `:authority` is not included.
- **Recommendation:** Add a test that asserts the documented behavior for a request whose version is below 2.0, or revise the docs if a different behavior is intended.
- **Fix with:** none
- **Effort:** M

### SMOL-23 · P3 · HTTP/2 server pending accepts after socket close lack coverage

- **Area:** HTTP/2 server
- **Where:** crates/laputa-h2-futures-lite/tests/h2-tests/tests/server.rs
- **Problem:** The inherited accept_with_pending_connections_after_socket_close test is ignored and empty, leaving server behavior for pending connections after socket closure unguarded.
- **Recommendation:** Determine the intended behavior and add a test covering pending accepts after socket closure.
- **Fix with:** none
- **Effort:** M

### SMOL-25 · P3 · Shared async I/O forwarding lacks a runtime boundary test

- **Area:** runtime I/O
- **Where:** crates/async-dup/src/lib.rs
- **Problem:** The crate checks Send and Sync but has no runtime test of forwarding reads and writes through its shared wrappers.
- **Recommendation:** Exercise shared reads and writes, including contention or wakeup behavior that callers depend on.
- **Fix with:** none
- **Effort:** M

### SMOL-28 · P3 · unbuffered_stream body_test fails under host load

- **Area:** Hyper tests
- **Where:** crates/laputa-hyper-futures-lite/tests/unbuffered_stream.rs (body_test), crates/laputa-hyper-futures-lite/tests/h1_server/fixture.rs:106
- **Problem:** `sh scripts/verify-protocols.sh --suite hyper-tests` failed once with "Chunk timeout: chunk took longer than 200ms" while the host ran a Chromium build and a browser; the same suite passed on the immediate rerun and inside `make test`. The fixture bounds each chunk by wall time, so a busy scheduler fails a correct client.
- **Recommendation:** Replace the 200 ms wall-clock bound with a deadline the test controls, or a bound large enough that only a lost wakeup trips it, and check it by running the suite under CPU contention. Acceptance: the suite passes 20 times in a row on a loaded host.
- **Fix with:** test-audit
- **Effort:** S

### SMOL-29 · P3 · h12tiny-client-sync: expose a certificate verifier hook and the first TLS record

- **Area:** HTTP client TLS
- **Where:** h12tiny-client-sync tls, h12tiny-tls-system
- **Problem:** ctrs client must report TLS failures in Go crypto/tls and x509 wording to match the Docker CLI (ctrs CTRS-150). On macOS the platform verifier hides the certificate at verification time, so the name-mismatch and untrusted-chain wording cannot be built; and on a direct HTTPS connection ctrs cannot see the first bytes of a non-TLS answer, so it cannot tell Go first record does not look like a TLS handshake from an HTTP answer.
- **Recommendation:** Add a verifier hook that receives the presented chain and the platform verdict, and surface the first record bytes on a handshake failure; ctrs then maps them to Go wording without depending on h12tiny-tls-system directly.
- **Fix with:** api-surface-and-module-boundaries
- **Effort:** M

### SMOL-31 · P3 · h12tiny-client-sync: the request head reaches the socket one token at a time

- **Area:** HTTP client request writer
- **Where:** crates/h12tiny-client-sync/src/lib.rs (write_request, DispatchConnection::write, DispatchSocket::write)
- **Problem:** write_request writes the request line and then four write_all calls per header straight to the connection, and every write first resets the socket timeout from the dispatch deadline. A POST with six headers and a 266-byte body, sent by the stats agent 0.9.0 (joshuarli/stats agent/src/transport.rs) over plain TCP, was traced in an alpine aarch64 container: 20 sendto and 23 setsockopt(SO_SNDTIMEO/SO_RCVTIMEO) calls per request, 300 and 350 over 15 requests, where one write would do. Over TLS each of those writes is its own record (rustls::StreamOwned flushes per write), so a request of a few hundred bytes becomes about 20 records with 22 bytes of framing each and as many segments when Nagle is off. The agent uploads every 10 to 30 seconds from every host, so this is most of its steady-state syscall count once sampling is excluded.
- **Recommendation:** Serialize the request line and headers into one buffer and write it once, with a body that fits beside it in the same write; set the socket timeout once per blocking operation, not once per token. Acceptance: a test with a recording Write (or a loopback server counting reads with TCP_NODELAY) shows the head of a fixed-length request arriving in one write, the existing deadline tests still pass, and strace of a six-header POST shows at most 3 sendto calls.
- **Fix with:** make-it-fast
- **Effort:** S

### SMOL-32 · P3 · h12tiny-client-sync: no way to reuse a connection for periodic requests to one origin

- **Area:** Needs owner · HTTP client connection reuse
- **Where:** crates/h12tiny-client-sync/src/lib.rs (Client::send, write_request inserts Connection: close, ResponseBody owns the connection)
- **Problem:** The client is deliberately pool-free and adds Connection: close to every request, so a caller that posts to one origin on a timer pays a TCP connect and, over HTTPS, a full TLS handshake with certificate verification for every request. The stats agent 0.9.0 (joshuarli/stats) uploads a few hundred bytes every 10 to 30 seconds from every host for as long as the host is up; traced over 150 s it opened 15 sockets for 15 uploads, and the handshake is more CPU and more bytes than the upload it carries on both the agent and the ingest server. The agent cannot work around this: it has no access to the connection after the response.
- **Recommendation:** Owner decision: whether the blocking client gains an opt-in single idle connection per Client (kept only after a fully read, length-delimited response; dropped on any error, on Connection: close from the peer, and after an idle bound; a request that fails on a reused connection before any response byte is retried once on a fresh one only when the caller marks it replayable), or stays pool-free with TLS session resumption verified and documented as the supported way to make repeat requests cheap. Acceptance for the first: a loopback test serves three sequential requests on one accepted connection, a server that closes between requests is retried transparently for a replayable request and surfaced for others, and the default behaviour and its Connection: close are unchanged. Acceptance for the second: a test shows the second HTTPS request to one origin resuming the first session, and the crate docs say so.
- **Fix with:** architect
- **Effort:** L

### SMOL-17 · P4 · Lint baseline: the Hyper fork inherits the upstream clippy restriction group and make lint reports about 2,400 diagnostics

- **Area:** lint baseline
- **Where:** crates/laputa-hyper-futures-lite/Cargo.toml ([lints.clippy] restriction = warn), crates/laputa-h2-futures-lite/Cargo.toml, crates/h12tiny-client/Cargo.toml and crates/h12tiny-server/Cargo.toml (manifest warnings)
- **Problem:** `make lint` exits 0 but prints about 2,400 warning diagnostics (65 distinct messages) at base 5c794c6: 673 `unwrap()` on a Result, 408 `#[test]` outside a `#[cfg(test)]` module, 301 `allow` without a reason, 284 `#[allow]`, mostly in the Hyper fork and its tests because the fork keeps hyper's `restriction` group at warn. The manifests also warn about `package.readme` (`cargo::manual_readme`) in both protocol forks and about unused dependencies (h12tiny-client: `futures-util`, `h12tiny-client-normalize`, `h12tiny-core`; h12tiny-server: `async-net`, `futures-util`, `h12tiny-core`). No lint is denied, so a real warning cannot stand out and CI cannot gate on a clean run.
- **Recommendation:** Check each feature set before removing the six reported unused dependencies; the compiler reports them for the default make lint feature set only. Drop or silence readme only if the owner wants it, and decide whether the fork keeps the restriction group; if it stays, allow upstream test style groups with reasoned entries. Do not edit pristine upstream files for style. Record the make lint warning count before and after in the PR.
- **Fix with:** none
- **Effort:** M

### SMOL-24 · P4 · Decide whether manually invoked benchmark fixtures remain supported

- **Area:** benchmark tooling
- **Where:** benchmarks/twelve-dollar/tests/cancel-macos.sh; benchmarks/twelve-dollar/tests/cancel-smoke.sh; benchmarks/twelve-dollar/tests/summarize-latency.sh
- **Problem:** These executable test fixtures have no documented or automated invocation found by name. The Twelve Dollar benchmark was retired on 2026-12-09 (docs/roadmap.md, 7b18173), which preserves the benchmark directory, its useful tests and recorded results as historical material and does not authorize deleting them, so whether manual invocation of these fixtures remains a maintained entry point is still undecided.
- **Recommendation:** Owner decision: if manual invocation is still wanted, document and maintain the entry points; otherwise mark them as unmaintained historical material. Do not remove them without a superseding owner decision, since the retirement note preserves the tests.
- **Fix with:** dead-code-archaeology
- **Effort:** S

### SMOL-26 · P4 · Check external use of the authenticated system TLS helper

- **Area:** TLS client
- **Where:** crates/h12tiny-tls-system/src/lib.rs
- **Problem:** system_client_config_with_auth is public and has no identified workspace caller; published consumers may rely on it.
- **Recommendation:** Check published consumer use and retain the API unless its removal is justified.
- **Fix with:** dead-code-archaeology
- **Effort:** S

### SMOL-27 · P4 · Check external use of HTTP utility conveniences

- **Area:** HTTP utilities
- **Where:** crates/h12tiny-util/src/lib.rs
- **Problem:** The public static_bytes, RequestFactory and replayable_value helpers have no identified workspace callers; published consumers may rely on them.
- **Recommendation:** Check published consumer use and retain the APIs unless removal is justified.
- **Fix with:** dead-code-archaeology
- **Effort:** S

### SMOL-30 · P4 · h12tiny-client-sync: CONNECT tunnel API for proxied requests

- **Area:** HTTP client proxies
- **Where:** h12tiny-client-sync
- **Problem:** ctrs added HTTP(S)_PROXY support (ctrs CTRS-149) and had to frame HTTP/1.1 itself for CONNECT through a proxy because the client has no tunnel API.
- **Recommendation:** Offer a CONNECT tunnel (http and https proxies) that yields a stream the client then speaks TLS and HTTP over.
- **Fix with:** api-surface-and-module-boundaries
- **Effort:** M

