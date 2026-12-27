# h12tiny-client-sync

Blocking direct-origin HTTP/1.1 client for h12tiny. It uses only `std::net` and,
with the optional `tls` feature, synchronous Rustls. There is no HTTP/2, executor,
connection pool, automatic proxy policy, redirect policy, or background driver.
An explicit HTTP or HTTPS proxy (including `CONNECT` for HTTPS origins and a
`Tunnel` stream), a custom resolver, chunked streaming uploads, and opt-in
response decoding are available through explicit builder calls.

Each request opens a connection and sends `Connection: close`, and dropping a
response body closes its connection. `Builder::keep_alive` opts in to one idle
connection per client, kept only after a fully read length-delimited response;
see the client guide.

## Features

- `tls`: HTTPS with Rustls and `h12tiny-tls-system` trust, explicit roots,
  client identities, public-key pinning, and explicit disabled verification.
- `decode`: opt-in transparent gzip/deflate response decoding using `zlib-rs`.

See the [client guide](../../docs/h12tiny/client.md).
