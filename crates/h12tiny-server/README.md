# h12tiny-server

Runtime-neutral HTTP/1.1 server primitives for h12tiny. Connection policy
applies the setup deadline and TLS ALPN check, and runs the listener lifecycle.
It has no client pool or router, and it does not serve HTTP/2.

## Features

No feature is enabled by default.

- `http1`: HTTP/1.1 connections.
- `tls`: HTTPS with Rustls.
- `upgrade`: raw HTTP/1 upgrades; implies `http1`.

See the [server guide](../../docs/h12tiny/server.md).
