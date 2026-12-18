# h12tiny-client-sync

Blocking direct-origin HTTP/1.1 client for h12tiny. It uses only `std::net` and,
with the optional `tls` feature, synchronous Rustls. There is no HTTP/2, executor,
connection pool, proxy policy, redirect policy, or background driver.

Each request opens a connection and sends `Connection: close`, and dropping a
response body closes its connection. `Builder::keep_alive` opts in to one idle
connection per client, kept only after a fully read length-delimited response;
see the client guide.

## Features

- `tls`: HTTPS with Rustls and operating-system trust from `h12tiny-tls-system`.

See the [client guide](../../docs/h12tiny/client.md).
