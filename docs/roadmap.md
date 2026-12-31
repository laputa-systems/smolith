# Roadmap

This is the single plan for this repository: all current and future work, and the handoff for resuming it. "Resume the roadmap" means continue from **Status**.

## Status

- **HTTP release verified 2026-12-31.** This period released h12tiny 0.11.1 (PR #111: LF-only and mixed response-head endings, obs-fold continuation lines) and 0.11.2 (PR #114: `h12tiny-client-sync` attaches a `ResponseHead` extension with `status_line()`, `reason_phrase()` and `as_bytes()`; PR #115: release commit `b22c31f`, tags `h12tiny*-v0.11.2`). All nine 0.11.2 crates are available on crates.io and mycrates. Publication is complete. The owner waived the `macos.yml` precondition for 0.11.2 on 2026-12-30 because the GitHub-hosted `xcode-27` runner was out of capacity; the dispatch queued on `ab9ff30` (run 52844691816) later passed. XGIT consumes `h12tiny-client-sync = "=0.11.2"` for `GIT_CURL_VERBOSE` status lines (t5581).
  - To verify, read the non-yanked 0.11.2 entry for each crate from both sparse indexes. Download each archive using its registry’s `config.json` and verify SHA-256 against that index before comparing the extracted trees.
  - All 18 checksums matched their index entries. The two archives matched byte for byte for `h12tiny-client-normalize`, `h12tiny-tls-system` and `h12tiny-client-sync`. In the other six pairs only `.cargo_vcs_info.json` differed. It records `b22c31f` on crates.io and `b2f7c40` on mycrates. The commits have identical Git trees.
- **Open findings are owner decisions.** [work/tickets](../work/tickets) holds SMOL-15 (Hyper FFI), SMOL-16 (CI timeouts), SMOL-17 (lint baseline) and SMOL-24 (benchmark fixtures). `origin/feat/work-smolith` is a superseded staging branch (replaced by 94d9746, fe9e4b7 and 4b4b4f1) and can be deleted after review.
- **Maintenance and consumer work; no standalone benchmark campaign queued.** Runtime and HTTP correctness, compatibility, release work and consumer fixes remain in scope.
- **Twelve Dollar retired by owner direction (2026-12-09).** Drop the old HTTP benchmark campaign. M2, M3, M4, E1, O1 and C1 are no longer queued, and host availability does not reopen them. This is cancellation, not completed qualification or acceptance.
- **Backlog:** [work/tickets](../work/tickets) retains the current findings. Consumer work includes SMOL-30 for ctrs and SMOL-31 for Stats. SMOL-32 still needs its recorded owner decision; retiring the benchmark does not choose a connection-reuse design.
- **Protocol direction (owner, 2026-12-18):** HTTP/1.1 is the fleet transport and improves from consumer findings; HTTP/2 is maintenance only; HTTP/3 is unscheduled until a consumer needs it. See [Protocol direction](#protocol-direction).
- **Next:** the Stats agent adopts `Builder::keep_alive` and marks its uploads `Replayable` (SMOL-31 and SMOL-32 landed). Otherwise select a concrete library or consumer requirement from that backlog when requested. Do not replace Twelve Dollar with another benchmark campaign or revive its measurement, attribution, comparison or optimization sequence through a generic resume request.
- **Evidence:** preserve the benchmark implementation, tests and recorded results as historical material. The retirement changes neither library behavior nor its verification requirements.

## Protocol direction

Owner direction, 2026-12-18: optimize the protocols the fleet controls at both ends, and keep compatibility for the ones it does not. This adds no benchmark campaign; each change carries the measurement of the consumer it serves.

- **HTTP/1.1 is the fleet transport.** Every fleet server built on h12tiny enables only `http1` (ctrs, bctl, the laputa mirror, the aincrad2 gateway). The clients use `h12tiny-client-sync` or `http1`: the Stuff registries, the Stats agent and producer, ctrs-image, yt, bt, slsk and Manganese. Improve it from consumer findings: SMOL-31 (the request head now reaches the socket in one write) and SMOL-32 (an opt-in idle connection per client) landed first. Pooling, batching, zero-copy or multicore distribution each need a consumer that shows the cost.
- **HTTP/2 is maintenance only.** Its main fleet consumer is XSH's `net` client ([`xsh-net`](https://github.com/laputa-systems/xsh/tree/master/crates/xsh-net) enables `http2` on h12tiny-client and the Hyper fork), which offers `h2` by ALPN to external HTTPS servers; Enforcement below lists every recorded consumer. Keep protocol correctness and security fixes. Do not refactor connection ownership or pursue scalability work (upstream hyperium/h2#531 and #917): the inherited connection-wide `Arc<Mutex<Inner>>` in `laputa-h2-futures-lite` stays until a consumer shows contention on it. h12tiny-server serves HTTP/1.1 only: no fleet server enabled server-side HTTP/2, so it was removed (owner, 2026-12-18), and the client's HTTP/2 tests run against a test-only Hyper peer.
- **HTTP/3 is not scheduled.** It enters when a consumer needs what QUIC provides, such as lossy or mobile links or connection migration, and the transport is measured on that workload. Bulk transfer between fleet hosts favours TCP. The starting donors are Quinn, which has a smol runtime, and hyperium/h3; Graviola must be qualified for QUIC. Track QMux (draft-ietf-quic-qmux) and HTTP/3 over QMux without implementing a moving draft.
- **Enforcement.** Stuff's `audit-banned` rule fails a fleet Rust repository whose `Cargo.lock` holds `laputa-h2-futures-lite`, unless the `http-version` role in [`fleet/dependency-roles.toml`](https://github.com/laputa-systems/stuff/blob/main/fleet/dependency-roles.toml) records its requirement ([laputa-systems/stuff#463](https://github.com/laputa-systems/stuff/pull/463)). The recorded exceptions are XSH's `net` client, Manganese's headless fetch (its own `h2-client` over a vendored copy) and Tansu's documented HTTP/2 prior-knowledge transport, which uses the Hyper fork directly. A new consumer adds its reason there or stays on HTTP/1.1.

## Sequence

No standalone campaign is queued. Use the current findings and their acceptance criteria for selected maintenance or consumer work; retain each item's existing decisions and prerequisites.

## Retired: Twelve Dollar local benchmark

The owner dropped this campaign on 2026-12-09. Its former measurements, attribution, Axum comparison, optimization and closeout requirements are retired. Do not wait for a quiet host or schedule further runs under the old campaign.

B0, A1, H1, A2, R1, H2, H3 and M1 were accepted. M2 had one valid historical hold at `819cab9`; later benchmark changes invalidated that revision-specific confirmation. The remaining campaign was not accepted, and the historical local results do not establish current performance or leaderboard parity.

The [full former plan](https://github.com/laputa-systems/smolith/blob/afa03ae84316294a7f6f6388664182d2901ec2f6/docs/roadmap.md) remains in Git history. The [benchmark directory](../benchmarks/twelve-dollar/README.md), its useful tests and any preserved raw results remain for reference; retirement does not authorize deleting them. A new HTTP benchmark effort needs an explicit owner decision with its own scope and acceptance, rather than inheriting this retired queue.

## Later

- H12T-12, H12T-14, H12T-15: revisit production invariants for retry, driver errors, limits, draining and TLS trust against current behavior.
- No ticket recorded: qualify protocol conformance, interoperability and fault handling using external tools and reproducible cases.
- No ticket recorded: independently verify staged release consumption and controlled latency and memory baselines.
- No ticket recorded: improve Hyper API documentation, examples and guides.
- No ticket recorded: assess higher-level Hyper client, proxy helpers, automatic protocol selection and builder patterns for this fork's consumers.
- No ticket recorded: HTTP/3 and QUIC, under the entry condition in [Protocol direction](#protocol-direction).
- No ticket recorded: assess stable Hyper event and metrics observability.
- No ticket recorded: decide whether `Serve::production()` needs a separate idle keep-alive bound.

HTTP findings use the H12T prefix and stay in [docs/h12tiny/TODO.md](h12tiny/TODO.md).
