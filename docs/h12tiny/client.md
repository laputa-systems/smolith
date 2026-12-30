# Clients

Both clients require absolute URIs and share request normalization.
The default async connector and blocking client accept `http` and `https`,
verifying HTTPS against the host system trust store (see
[TLS configuration](tls.md)). A custom async `Dialer` receives the origin
URI unchanged and owns scheme and transport policy. The transports have
separate lifecycle contracts.

## Futures-I/O client

`h12tiny-client` uses the configured executor for connection drivers. Its
default connector performs DNS, TCP, Rustls, and ALPN; a custom `Dialer`
owns transport selection. The client normalizes Host and HTTP/1 request
targets and uses the `http` URI types without a URL stack.

The default connector resolves names with `SystemResolver`, which runs the
platform resolver on a blocking thread and has no cache or resolver timeout of
its own. `ConnectorBuilder::resolver` replaces it. The unpublished
`h12tiny-client-hickory` crate provides `HickoryResolver`, which queries
explicitly configured name servers with the owned Hickory DNS packages on the
`async-io` reactor and reads no system resolver configuration. Dropping its
resolution future, including when the DNS deadline expires, closes that
lookup's UDP sockets and stops its retries. A TCP connection to a name server
is shared by later lookups and closes, with every resolver background task,
when the resolver is dropped. Hickory's response cache follows the caller's
`ResolverOpts`.

Cleartext defaults to HTTP/1.1 when H1 is compiled, and to prior-knowledge H2
in an H2-only build. A dual-protocol client can explicitly select plaintext
H2 with `Protocol::Http2Only`.

`Protocol` is one policy, not a stack of independent flags. Selecting
`Http1Only` restricts TLS ALPN to HTTP/1.1, including a caller-built TLS
configuration. `Http2Only` requires h2 from ALPN but leaves the configured
offerings in place, so a peer that selects anything else fails cleanly as an
ALPN error. Selecting `Auto` later removes the HTTP/1.1 restriction. A custom
`Dialer` owns its own transport negotiation and may ignore the ALPN portion.

Pool identity uses the parsed scheme and authority; an explicit default port
and an omitted port remain distinct keys. HTTP/2 connections are not
coalesced across origins. H1 reservations are exclusive to one request
exchange; reuse also depends on response completion, EOF, upgrade state,
cancellation, and driver state. H2 connections are shared, and concurrent
requests for a new H2 origin share one establishment attempt. If its owner is
dropped or fails, waiters are released so a later attempt can proceed.

`pool_max_connections_per_host` and `pool_max_idle_per_host` take a nonzero
limit or `None` for unlimited; zero is not an unlimited sentinel. Call
`disable_pool` when connections must not be reused.

A failed reused connection retries at most twice by default. Only safe or
idempotent methods with an exactly empty body are retried; a non-empty or
streaming body is never replayed. Call `max_stale_retries(0)` to disable
retries. Terminal failures and driver failures are reported through
`DebugEvent` when a log is configured.

`Builder::production` applies the Internet-facing preset: 32 open and 16 idle
connections per origin, two stale retries, 10 s DNS/TCP/TLS deadlines, and
30 s response-header deadline. The 90 s pool idle timeout is unchanged. Later
builder calls override individual values.

Request deadlines have separate scopes: DNS, TCP establishment, TLS/ALPN, and
dispatch through response headers. These scopes exclude waiting for pool
capacity and streaming response-body time. Pool idle eviction is separate.
Every configured timeout must be greater than zero: a zero duration expires
before any work can start and is rejected by the builder that accepts it. Do
not replace these scopes with a whole-request deadline that expires active
body streams.

Dropping a request future closes an affected H1 session or resets the affected
H2 stream; establishment drop guards release abandoned connection attempts.
An H1 slot guard follows each counted socket through establishment, idle
storage, and waiter handoff. Closure, eviction, and cancellation release the
slot once and let requests waiting for capacity retry their dial.

## Blocking client

`h12tiny-client-sync` opens one HTTP/1.1 connection per request, sends
`Connection: close` unless the caller supplies `Connection`, and returns a
`ResponseBody` that owns that connection and implements `std::io::Read`.
Dropping the body closes the transport when no shutdown handle remains.
There is no pool, redirect policy, protocol upgrade, or async runtime; an
explicit proxy is supported (see below), and one idle connection is opt-in.

The request line and headers are serialized into one buffer and written once.
An in-memory body (`request`, `request_with_timeout`) that fits with them in
16 KiB joins that write, so a small POST is one socket write and one TLS
record. A larger body follows in one more write, and a `request_streaming`
body is read only after its head is sent.

`Builder::keep_alive(max_idle)` opts in to one idle connection per client,
shared by its clones. The client then omits `Connection: close` and, once a
response with `Content-Length`, chunked or no body has been read to its end,
keeps the connection for later requests to the same origin. Any error, a
close-delimited or HTTP/1.0 response, `Connection: close` from either side,
a body dropped before its end, and expiry of `max_idle` (checked when the
next request starts) drop it. A request that fails on a reused connection
before any response byte is sent again on a fresh connection only if its
extensions carry `Replayable`; a timeout or a streamed body is never
retried, and any other request surfaces the error. With the option off,
behavior and the `Connection: close` header are unchanged.

`Builder::resolver` replaces platform name resolution with a
`Resolver` (a closure `Fn(&str, u16) -> io::Result<Vec<SocketAddr>>` also
implements it). The resolver receives the bracket-free host and port and
returns candidates in preference order; the same resolver serves origin and
proxy lookups. `SystemResolver` keeps the `ToSocketAddrs` default. Policy
such as override tables or address-family filtering belongs in the caller's
resolver.

`Builder::proxy(Proxy::http(host, port).authorization(header))` routes traffic
through one HTTP proxy. `Proxy::https` reaches the proxy over TLS with the
client's TLS configuration (trust, pins, or disabled verification) and
`http/1.1` ALPN. `http` origins use absolute-form request targets sent to the
proxy; `https` origins send `CONNECT host:port` and, after a 2xx response,
negotiate TLS and ALPN with the origin. A non-2xx CONNECT response fails the
request with `ErrorKind::Proxy` and exposes status and headers through
`Error::proxy_response()` for caller credential handling. Plain `http` proxy
responses, including `407`, are ordinary responses returned to the caller.
`Proxy-Authorization` is sent only to the proxy and never to an origin; a
caller-supplied `Proxy-Authorization` header is stripped. Proxy selection,
environment fallbacks, bypass matching, SOCKS schemes, cookie storage, and
redirects remain caller policy. `connect_timeout` bounds each TCP candidate,
the TLS handshake to an `https` proxy, and for a tunnel the proxy CONNECT
exchange plus the origin TLS handshake.

`Client::connect_tunnel(proxy, host, port, timeout)` returns a `Tunnel` when
the caller speaks its own protocol over a CONNECT tunnel, such as Rustls and
HTTP to an origin. It applies the same proxy TLS verification, CONNECT
framing, `Proxy-Authorization` isolation, and `Error::proxy_response()`
reporting as a tunnelled request. `timeout` bounds only the CONNECT write and
response-head read; zero is rejected with `ErrorKind::InvalidTimeout`, and an
invalid target authority fails before any connection with
`ErrorKind::InvalidTarget`. Bytes received after the response head
are returned before further socket reads. `Tunnel` implements `Read` and
`Write`; `Tunnel::set_read_timeout` and `Tunnel::set_write_timeout` apply to
later socket operations, and `Tunnel::shutdown_handle` duplicates the socket
as a `SocketShutdown` for interruption from another thread.

`request_streaming_chunked` sends a `std::io::Read` body with
`Transfer-Encoding: chunked` in 16 KiB reads without knowing its length in
advance. Requests carrying `Content-Length`, or a different
`Transfer-Encoding`, are rejected with `ErrorKind::SendRequest`; a reader
error fails with `SendRequest` and a reader timeout reports `Timeout`. The body is consumed once and never
replayed. Truncated fixed-length or chunked responses surface
`UnexpectedEof` from the body reader; malformed chunk framing surfaces
`InvalidData`; a timeout surfaces `TimedOut` or `WouldBlock`. Dropping the
body closes the socket, and `shutdown_handle()` wakes a blocked read.

A response head may end with a CRLF blank line or a bare-LF blank line (each
line choosing its own ending), and an obs-fold continuation line (leading SP
or HTAB) extends the previous header value, as RFC 9112 permits recipients
to accept and as NPH CGI scripts send them. A stray carriage return inside a
line, or a continuation line with no preceding header, fails with
`ErrorKind::Response`.

Every response carries a `ResponseHead` extension with its status line and
head bytes as received, through the blank line that ends the head. Read it
with `ResponseHead::from_response(&response)` or
`response.extensions().get::<ResponseHead>()`. `status_line()` returns the
received status line without its line ending, `reason_phrase()` returns the
bytes after the status code and its separating space, and `as_bytes()`
returns the whole head with its original line endings. A server's
non-canonical reason phrase is therefore preserved, and when `decode` removes
`Content-Encoding` and `Content-Length` from the parsed headers the received
head still carries them. An informational response before the final head is
not included.

With the optional `decode` feature, `Builder::decode_content(true)`
transparently decodes one `Content-Encoding` of `gzip`, `x-gzip`, or
`deflate` as the body streams, using `zlib-rs`. Decoding is off by default.
Decoded responses omit `Content-Encoding` and `Content-Length` so their
headers match the decoded body. Unsupported or multiple encodings fail the
request with `ErrorKind::UnsupportedContentEncoding`. A corrupt, truncated,
or trailing-data compressed body fails the body read and never reports a
clean end of stream.

`Error::is_tls()` covers TLS, ALPN, and pin failures; `Error::is_pin_mismatch()`
and `ErrorKind::Pin` classify public-key pin mismatches.

`request_with_timeout` shares one deadline across socket writes and interim
and final response headers, including socket operations inside Rustls.
Connection setup has its separate `connect_timeout`; the dispatch deadline
is cleared before returning the response body. `ResponseBody::set_read_timeout`
changes the timeout for subsequent network reads even when data is buffered.
`ResponseBody::shutdown_handle` duplicates the socket for explicit shutdown
from another thread. Shutdown wakes blocked socket I/O. Discard the response
after shutdown and drop the handle with the body.
`is_complete()` records fixed-length and chunked completion, and real EOF for
close-delimited bodies. A timed-out chunked read keeps accepted separator,
size-line, chunk, and trailer progress, so a later `Read` continues that body. Streaming uploads use `request_streaming` with a
declared content length and a `std::io::Read` body; callers own the behavior
of that reader.

A request whose method is CONNECT returns `UnsupportedUpgrade` on a
successful response; use `Client::connect_tunnel` for a tunnel stream.
Non-success CONNECT responses use ordinary HTTP response framing.

## Normalization

Requests require an absolute URI for origin selection. HTTP/1 uses origin-form
targets, except CONNECT which uses authority form. The shared normalizer
preserves explicit Host values or synthesizes Host when enabled, handles root
paths and default ports, and supports IPv4 and bracketed IPv6 authorities.
Neither client discovers proxies or adds URI-to-Unix-socket policy; the
blocking client accepts an explicit proxy configuration. Redirects, cookie
storage, credential handling, and SOCKS remain caller policy.

Origin extraction rejects empty, malformed, and out-of-range explicit ports
with `InvalidPort` before either client invokes its connector. Default ports
apply only when no port is supplied.
