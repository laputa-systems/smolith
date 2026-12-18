# Interoperability and benchmark tools

Start the deterministic endpoint server in one terminal:

```sh
cargo run --release --features server,http1,tls --example interop-server
```

It listens on `http://127.0.0.1:3000` and
`https://127.0.0.1:3443` by default. The TLS listener uses the committed
localhost fixture and advertises `http/1.1`; the server does not speak HTTP/2. Its
certificate is suitable for local `curl --insecure` checks only. Endpoints are `/0`,
`/1k`, `/64k`, `/1m`, and `/headers`; `/headers` returns 32 repeated
`x-bench-NN` headers with an empty body.

For external checks, point the harness at complete endpoint URLs. The
independent URL should be an h2c endpoint from `nghttpd`, or an HTTPS server
whose certificate is trusted by h12tiny's normal web-PKI client policy:

```sh
H12TINY_HTTP1_URL=http://127.0.0.1:3000/1k \
H12TINY_HTTPS_URL=https://127.0.0.1:3443/1k \
H12TINY_NGHTTPD_URL=http://127.0.0.1:8080/1k \
scripts/interop.sh
```

`interop.sh` checks HTTP/1.1 and TLS HTTP/1.1 with curl and runs the internal
`client-load` example against the independent H2 URL. `H12TINY_EXPECTED_BYTES` defaults to `1024`; set it to
`0` or `65536` when using `/0` or `/64k`.

For a performance run, use the same body size and loopback server:

```sh
H12TINY_HTTP1_URL=http://127.0.0.1:3000/64k \
H12TINY_REQUESTS=10000 H12TINY_CONNECTIONS=16 \
scripts/bench.sh
```

The benchmark invokes oha. See `--help` for all environment controls.

For a repeated comparison across endpoints and connection counts, run the
matrix against a server that is already listening:

```sh
scripts/bench-matrix.sh
```

It runs oha over `/0`, `/1k`, `/64k`, and `/headers` at 1, 16, and 128
connections by default, keeps the raw output under `.work/bench/<timestamp>/`,
and prints requests per second per cell. Use `H12TINY_BENCH_URL`,
`H12TINY_BENCH_TLS`, `H12TINY_BENCH_REQUESTS`, `H12TINY_BENCH_PATHS`, and
`H12TINY_BENCH_CONNECTIONS` to narrow a run, for example
`H12TINY_BENCH_PATHS=/1m H12TINY_BENCH_REQUESTS=2000` for the 1 MiB body.

`client-load` defaults to no retained diagnostics, so it does not retain a
lifecycle event per request. Pass `--debug-events` when a diagnostic run needs
event-derived
`tcp_connections`, `tls_handshakes`, `h1_connections`, and `h2_sessions`.
Those observations are single-run diagnostics, not a benchmark score or a
replacement for server-side metrics.

Build, feature-isolation, dependency, and test commands are listed in
[`docs/h12tiny/verification.md`](../docs/h12tiny/verification.md).
