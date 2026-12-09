# Roadmap

This is the single plan for this repository: all current and future work, and the handoff for resuming it. "Resume the roadmap" means continue from **Status**.

## Status

- **Maintenance and consumer work; no standalone benchmark campaign queued.** Runtime and HTTP correctness, compatibility, release work and consumer fixes remain in scope.
- **Twelve Dollar retired by owner direction (2026-12-09).** Drop the old HTTP benchmark campaign. M2, M3, M4, E1, O1 and C1 are no longer queued, and host availability does not reopen them. This is cancellation, not completed qualification or acceptance.
- **Backlog:** [TODO.md](../TODO.md) retains the current findings. Consumer work includes SMOL-29 and SMOL-30 for ctrs and SMOL-31 for Stats. SMOL-32 still needs its recorded owner decision; retiring the benchmark does not choose a connection-reuse design.
- **Next:** select a concrete library or consumer requirement from that backlog when requested. Do not replace Twelve Dollar with another benchmark campaign or revive its measurement, attribution, comparison or optimization sequence through a generic resume request.
- **Evidence:** preserve the benchmark implementation, tests and recorded results as historical material. The retirement changes neither library behavior nor its verification requirements.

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
- No ticket recorded: assess HTTP/3 integration and QUIC abstraction for the fork.
- No ticket recorded: assess stable Hyper event and metrics observability.
- No ticket recorded: decide whether `Serve::production()` needs a separate idle keep-alive bound.
