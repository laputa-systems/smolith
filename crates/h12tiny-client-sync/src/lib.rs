//! Blocking direct-origin HTTP/1.1 client.
//!
//! `h12tiny-client-sync` is deliberately independent of the futures-I/O
//! client. It uses only `std::net` and, with the optional `tls` feature,
//! synchronous Rustls. There is no HTTP/2 negotiation, executor, connection
//! pool, automatic proxy policy, redirect policy, or background driver. A
//! client may opt in to one idle connection with [`Builder::keep_alive`], an
//! explicit HTTP or HTTPS proxy with [`Builder::proxy`], a `CONNECT` tunnel
//! stream with [`Client::connect_tunnel`], a custom resolver with
//! [`Builder::resolver`], chunked streaming uploads with
//! [`Client::request_streaming_chunked`], and with the `decode` feature
//! transparent response decoding with [`Builder::decode_content`].
//!
//! Requests use absolute `http` or `https` URIs to select their peer. Before
//! bytes are written, the shared direct-origin normalization boundary derives
//! the authority, synthesizes `Host` when requested, and writes an HTTP/1.1
//! origin-form target, or an absolute-form target for a plain `http` origin
//! sent through an explicit proxy. Responses own their blocking body reader;
//! dropping a body closes its connection unless keep-alive is on and the
//! response was read to the end of its length-delimited body. Every response
//! carries a [`ResponseHead`] extension with the status line and head bytes as
//! received.

use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use h12tiny_client_normalize::{
    extract_origin, normalize_http1_request, Error as NormalizeError, Origin,
};
use http::header::{
    CONNECTION, CONTENT_LENGTH, PROXY_AUTHORIZATION, TRANSFER_ENCODING,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Version};

#[cfg(feature = "decode")]
use zlib_rs::{Inflate, InflateFlush, Status as InflateStatus};

/// The `http` crate whose `Request`/`Response` types form this client's API,
/// reexported so callers build requests with the exact version in use here.
pub use http;

const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 8 * 1024;
const MAX_TRAILER_BYTES: usize = 64 * 1024;
const MAX_COALESCED_REQUEST_BYTES: usize = 16 * 1024;

/// A direct-origin blocking HTTP/1.1 client.
#[derive(Clone)]
pub struct Client {
    connect_timeout: Option<Duration>,
    set_host: bool,
    keep_alive: Option<KeepAlive>,
    resolver: Arc<dyn Resolver>,
    proxy: Option<Proxy>,
    decode_content: bool,
    #[cfg(feature = "tls")]
    tls: std::sync::Arc<rustls::ClientConfig>,
}

/// Resolves a host and port into candidate socket addresses.
///
/// Candidates are tried in order, each bounded by [`Builder::connect_timeout`]
/// when configured. A closure with the same signature implements this trait.
pub trait Resolver: Send + Sync {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

impl<F> Resolver for F
where
    F: Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync,
{
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self(host, port)
    }
}

/// Platform name resolution through `ToSocketAddrs`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        (host, port).to_socket_addrs().map(Iterator::collect)
    }
}

/// An HTTP proxy endpoint for one client.
///
/// Policy such as configuration keys, environment fallbacks, and bypass
/// matching stays with the caller. Plain `http` origins are sent in
/// absolute-form to the proxy; `https` origins open a `CONNECT` tunnel and
/// then negotiate TLS and ALPN with the origin. A proxy built with
/// [`Proxy::https`] is reached over TLS, verified with the client's TLS
/// configuration and `http/1.1` ALPN. `Proxy-Authorization` is only sent to
/// the proxy and never to an origin.
#[derive(Clone, Debug)]
pub struct Proxy {
    host: String,
    port: u16,
    tls: bool,
    authorization: Option<HeaderValue>,
}

impl Proxy {
    /// Targets an HTTP proxy at `host` and `port` over TCP.
    pub fn http(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            tls: false,
            authorization: None,
        }
    }

    /// Targets an HTTP proxy at `host` and `port` over TLS.
    ///
    /// The connection to the proxy is a Rustls client session verified with
    /// the client's TLS configuration (system trust, explicit roots, pins, or
    /// disabled verification) and offers `http/1.1` through ALPN.
    pub fn https(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            tls: true,
            authorization: None,
        }
    }

    /// Supplies the proxy `Authorization` credential value.
    pub fn authorization(mut self, value: HeaderValue) -> Self {
        self.authorization = Some(value);
        self
    }
}

/// A `CONNECT` tunnel through an HTTP proxy.
///
/// Returned by [`Client::connect_tunnel`]. It is the stream the caller then
/// speaks its own protocol over, such as TLS and HTTP to an origin. Bytes
/// received after the `CONNECT` response head are returned before more socket
/// reads. Timeouts are unset on return; use [`Self::set_read_timeout`] and
/// [`Self::set_write_timeout`].
pub struct Tunnel {
    connection: Connection,
    buffered: Vec<u8>,
}

impl Tunnel {
    /// Sets the timeout for each subsequent read from the tunnel.
    ///
    /// `None` restores blocking reads. A zero duration is rejected by the
    /// platform, as on [`ResponseBody::set_read_timeout`].
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.connection.set_read_timeout(timeout)
    }

    /// Sets the timeout for each subsequent write to the tunnel.
    ///
    /// `None` restores blocking writes. A zero duration is rejected by the
    /// platform, as on [`ResponseBody::set_read_timeout`].
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.connection.set_write_timeout(timeout)
    }

    /// Duplicates the underlying socket for shutdown from another thread.
    pub fn shutdown_handle(&self) -> io::Result<SocketShutdown> {
        self.connection
            .socket()
            .try_clone()
            .map(SocketShutdown)
    }
}

impl Read for Tunnel {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if !self.buffered.is_empty() {
            let count = output.len().min(self.buffered.len());
            output[..count].copy_from_slice(&self.buffered[..count]);
            self.buffered.drain(..count);
            return Ok(count);
        }
        self.connection.read(output)
    }
}

impl Write for Tunnel {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.connection.write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.connection.flush()
    }
}

impl fmt::Debug for Tunnel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Tunnel")
            .finish_non_exhaustive()
    }
}

/// Status and headers returned by a proxy that rejected a CONNECT tunnel.
#[derive(Clone, Debug)]
pub struct ProxyResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
}

/// The status line and header block of a response, as received.
///
/// `http::Response` keeps only the parsed status code, version, and headers,
/// so a server's custom reason phrase and the original header block are
/// otherwise lost. This client attaches the received head to every response's
/// extensions; read it with [`ResponseHead::from_response`] or
/// `response.extensions().get::<ResponseHead>()`. It spans the status line
/// through the blank line that ends the head, keeping the received line
/// endings, reason phrase, and folded header lines; body bytes are never
/// included. An informational response before the final head is not included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseHead {
    raw: Box<[u8]>,
    /// Length of the status line without its line ending.
    status_line_end: usize,
}

impl ResponseHead {
    /// Returns the head attached to `response` by this client's request methods.
    pub fn from_response<B>(response: &Response<B>) -> Option<&Self> {
        response.extensions().get()
    }

    /// Returns the received head bytes: the status line, every header line,
    /// and the blank line that ends the head.
    pub fn as_bytes(&self) -> &[u8] {
        &self.raw
    }

    /// Returns the received status line without its line ending.
    pub fn status_line(&self) -> &[u8] {
        &self.raw[..self.status_line_end]
    }

    /// Returns the bytes after the status code and its separating space, or
    /// `None` when the status line ended at the status code.
    pub fn reason_phrase(&self) -> Option<&[u8]> {
        let mut fields = self.status_line().splitn(3, |byte| *byte == b' ');
        fields.next()?;
        fields.next()?;
        fields.next()
    }
}

/// Maximum compressed bytes read from a response body per pull.
#[cfg(feature = "decode")]
const MAX_DECODE_INPUT_BYTES: usize = 16 * 1024;

/// Marks a buffered request as safe to send a second time.
///
/// Insert it into the request's extensions. When [`Builder::keep_alive`] is on
/// and the request fails on a reused connection before any response byte
/// arrives (a write error, or the peer closing or resetting the connection),
/// the client sends it once more on a fresh connection. Timeouts are not
/// retried. The marker asserts that the server may safely see the request
/// twice; it is ignored by [`Client::request_streaming`], whose body is
/// consumed once, and when no connection was reused.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Replayable;

#[derive(Clone)]
struct KeepAlive {
    max_idle: Duration,
    slot: IdleSlot,
}

#[derive(Clone, Default)]
struct IdleSlot(Arc<Mutex<Option<Idle>>>);

struct Idle {
    origin: Origin,
    connection: Connection,
    since: Instant,
}

impl IdleSlot {
    fn take(&self, origin: &Origin, max_idle: Duration) -> Option<Connection> {
        let idle = self.0.lock().unwrap_or_else(PoisonError::into_inner).take()?;
        (idle.origin == *origin && idle.since.elapsed() <= max_idle).then_some(idle.connection)
    }

    fn put(&self, idle: Idle) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(idle);
    }
}

#[derive(Clone)]
struct Reuse {
    slot: IdleSlot,
    origin: Origin,
}

impl Client {
    /// Starts a builder for a small blocking client.
    pub fn builder() -> Builder {
        Builder::new()
    }

    /// Builds the default client configuration.
    pub fn new() -> Self {
        Self::builder().build()
    }

    /// Sends one request without a response-header timeout.
    ///
    /// The returned [`ResponseBody`] owns the connection. Configure a body
    /// idle timeout with [`ResponseBody::set_read_timeout`] before each read
    /// when a streaming caller needs one.
    pub fn request(&self, request: Request<Vec<u8>>) -> Result<Response<ResponseBody>, Error> {
        self.request_with_timeout(request, None)
    }

    /// Sends one request and bounds the request write plus response-header
    /// read with `timeout`.
    ///
    /// One absolute deadline covers those dispatch operations; connection
    /// establishment is governed separately by [`Builder::connect_timeout`].
    /// This is intentionally not a whole-response deadline. A response body
    /// can stream indefinitely when callers keep making progress; use
    /// [`ResponseBody::set_read_timeout`] to bound individual reads.
    pub fn request_with_timeout(
        &self,
        request: Request<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<Response<ResponseBody>, Error> {
        let (parts, body) = request.into_parts();
        let content_length = body.len() as u64;
        let replayable = parts.extensions.get::<Replayable>().is_some();
        self.send(
            parts,
            content_length,
            body.as_slice(),
            io::empty(),
            timeout,
            replayable,
        )
    }

    /// Sends one request whose body is read from `body` while it is written,
    /// so large uploads are never held in memory.
    ///
    /// Exactly `content_length` bytes are sent as the body, and a `Content-Length`
    /// header is synthesized from it unless the request already carries
    /// `Content-Length` or `Transfer-Encoding`. A caller-supplied framing
    /// header must agree with `content_length`; the client does not check it.
    /// A reader that ends early fails the request with
    /// [`ErrorKind::SendRequest`]. The body is consumed once, so the request is
    /// never replayed. `timeout` bounds the request write plus response-header
    /// read, as in [`Self::request_with_timeout`].
    pub fn request_streaming<R: Read>(
        &self,
        request: Request<R>,
        content_length: u64,
        timeout: Option<Duration>,
    ) -> Result<Response<ResponseBody>, Error> {
        let (parts, body) = request.into_parts();
        self.send(parts, content_length, &[], body, timeout, false)
    }

    /// Opens a `CONNECT` tunnel to `host` and `port` through `proxy`.
    ///
    /// The client's resolver and `connect_timeout` cover the TCP connection
    /// to the proxy and, for [`Proxy::https`], the TLS handshake to the proxy.
    /// `timeout` bounds only the `CONNECT` request write and response-head
    /// read; zero is rejected. The returned stream is ready for the caller's
    /// protocol, for example Rustls over the tunnel for an HTTPS origin.
    ///
    /// # Errors
    ///
    /// A target `host` that is not a valid authority returns
    /// [`ErrorKind::InvalidTarget`]. A zero `timeout` returns
    /// [`ErrorKind::InvalidTimeout`]. A non-2xx response returns
    /// [`ErrorKind::Proxy`] with its status and headers through
    /// [`Error::proxy_response`]. Connection, proxy, and TLS failures use the
    /// kinds described by [`Self::request`].
    pub fn connect_tunnel(
        &self,
        proxy: &Proxy,
        host: &str,
        port: u16,
        timeout: Option<Duration>,
    ) -> Result<Tunnel, Error> {
        if matches!(timeout, Some(timeout) if timeout.is_zero()) {
            return Err(Error::new(ErrorKind::InvalidTimeout));
        }
        let authority = tunnel_authority(host, port)?;
        let connection = self.connect_proxy(proxy)?;
        let deadline = DispatchDeadline::start(timeout)
            .map_err(|error| Error::from_io(ErrorKind::Proxy, error))?;
        let (connection, buffered) =
            self.open_proxy_tunnel(connection, &authority, proxy, deadline)?;
        Ok(Tunnel {
            connection,
            buffered,
        })
    }

    /// Sends one request whose body is streamed with chunked transfer encoding.
    ///
    /// The body is read once while it is written, so no length is known in
    /// advance and large uploads are never held in memory. A request carrying
    /// `Content-Length` is rejected, and a caller-supplied `Transfer-Encoding`
    /// must be exactly `chunked`. A reader error fails the request with
    /// [`ErrorKind::SendRequest`]; a reader timeout reports
    /// [`ErrorKind::Timeout`]. The body is consumed once, so the request is
    /// never replayed. `timeout` bounds the request write plus response-header
    /// read, as in [`Self::request_with_timeout`]; a blocking body reader is
    /// not preempted and must bound its own reads.
    pub fn request_streaming_chunked<R: Read>(
        &self,
        request: Request<R>,
        timeout: Option<Duration>,
    ) -> Result<Response<ResponseBody>, Error> {
        let (parts, mut body) = request.into_parts();
        if parts.headers.contains_key(CONTENT_LENGTH) {
            return Err(Error::with_source(
                ErrorKind::SendRequest,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "chunked request cannot carry Content-Length",
                ),
            ));
        }
        if parts.headers.contains_key(TRANSFER_ENCODING) {
            let transfer_encodings = parts
                .headers
                .get_all(TRANSFER_ENCODING)
                .iter()
                .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
                .map(trim_ows)
                .collect::<Vec<_>>();
            if transfer_encodings.len() != 1
                || !transfer_encodings[0].eq_ignore_ascii_case(b"chunked")
            {
                return Err(Error::with_source(
                    ErrorKind::SendRequest,
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "chunked request Transfer-Encoding must be chunked",
                    ),
                ));
            }
        }
        self.send_chunked(parts, &mut body, timeout)
    }

    fn send(
        &self,
        parts: http::request::Parts,
        content_length: u64,
        buffered_body: &[u8],
        mut body: impl Read,
        timeout: Option<Duration>,
        replayable: bool,
    ) -> Result<Response<ResponseBody>, Error> {
        if matches!(timeout, Some(timeout) if timeout.is_zero()) {
            return Err(Error::new(ErrorKind::InvalidTimeout));
        }

        let mut request = Request::from_parts(parts, ());
        let is_connect = request.method() == Method::CONNECT;
        match request.version() {
            Version::HTTP_10 | Version::HTTP_11 => {}
            _ => return Err(Error::new(ErrorKind::UnsupportedVersion)),
        }
        let origin = extract_origin(request.uri_mut(), is_connect).map_err(|error| {
            let kind = match error {
                NormalizeError::AbsoluteUriRequired => ErrorKind::AbsoluteUriRequired,
                NormalizeError::InvalidPort => ErrorKind::InvalidPort,
            };
            Error::with_source(kind, error)
        })?;
        normalize_http1_request(&mut request, self.set_host);
        let proxied_http = self.proxy.is_some()
            && origin.scheme().as_str() == "http"
            && !is_connect;
        if proxied_http {
            let absolute = absolute_form_uri(&origin, request.uri())?;
            *request.uri_mut() = absolute;
        }

        let head_request = request.method() == Method::HEAD;
        let mut parts = request.into_parts().0;
        parts.headers.remove(PROXY_AUTHORIZATION);
        if proxied_http {
            if let Some(authorization) = self
                .proxy
                .as_ref()
                .and_then(|proxy| proxy.authorization.clone())
            {
                parts.headers.insert(PROXY_AUTHORIZATION, authorization);
            }
        }
        let keep_alive = self
            .keep_alive
            .as_ref()
            .filter(|_| !has_close_token(&parts.headers));
        let idle = keep_alive.and_then(|keep_alive| keep_alive.slot.take(&origin, keep_alive.max_idle));
        let reuse = keep_alive.map(|keep_alive| Reuse {
            slot: keep_alive.slot.clone(),
            origin: origin.clone(),
        });
        let mut reused = idle.is_some();
        let mut connection = match idle {
            Some(connection) => connection,
            None => self.connect(&origin)?,
        };
        let deadline = DispatchDeadline::start(timeout)
            .map_err(|error| Error::from_io(ErrorKind::SendRequest, error))?;
        loop {
            let mut attempt = DispatchConnection {
                connection,
                deadline,
            };
            let result = write_request(
                &mut attempt,
                &mut parts,
                content_length,
                buffered_body,
                &mut body,
                self.keep_alive.is_none(),
            )
            .and_then(|()| {
                read_response(
                    attempt,
                    head_request,
                    is_connect,
                    reuse.clone(),
                    self.decode_content,
                )
            });
            match result {
                Err(error) if reused && replayable && error.before_response && !error.is_timeout() => {
                    reused = false;
                    connection = self.connect(&origin)?;
                }
                result => return result,
            }
        }
    }

    fn connect(&self, origin: &Origin) -> Result<Connection, Error> {
        let uri = origin.uri();
        let host = uri
            .host()
            .ok_or_else(|| Error::new(ErrorKind::Connect))?
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or_else(|| uri.host().expect("host was checked above"))
            .to_owned();
        let scheme = uri.scheme_str().unwrap_or_default();
        match scheme {
            "http" => match &self.proxy {
                Some(proxy) => self.connect_proxy(proxy),
                None => self
                    .connect_tcp(&host, uri.port_u16().unwrap_or(80))
                    .map(Connection::Tcp)
                    .map_err(|error| Error::from_io(ErrorKind::Connect, error)),
            },
            "https" => self.connect_tls(host, uri.port_u16().unwrap_or(443)),
            other => Err(Error::with_source(
                ErrorKind::UnsupportedScheme,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsupported URI scheme {other:?}"),
                ),
            )),
        }
    }

    fn connect_tcp(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let addresses = self.resolver.resolve(host, port)?;
        if addresses.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("resolver returned no addresses for {host}:{port}"),
            ));
        }
        let mut last_error = None;
        for address in addresses {
            let result = match self.connect_timeout {
                Some(timeout) => TcpStream::connect_timeout(&address, timeout),
                None => TcpStream::connect(address),
            };
            match result {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not resolve the direct-origin host to a socket address",
            )
        }))
    }

    fn connect_proxy(&self, proxy: &Proxy) -> Result<Connection, Error> {
        let host = strip_brackets(&proxy.host).to_owned();
        let stream = self
            .connect_tcp(&host, proxy.port)
            .map_err(|error| Error::from_io(ErrorKind::Connect, error))?;
        if !proxy.tls {
            return Ok(Connection::Tcp(stream));
        }
        #[cfg(feature = "tls")]
        {
            let deadline = DispatchDeadline::start(self.connect_timeout)
                .map_err(|error| Error::from_io(ErrorKind::Tls, error))?;
            self.tls_handshake(Connection::Tcp(stream), host, deadline)
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = &host;
            Err(Error::new(ErrorKind::TlsUnavailable))
        }
    }

    #[cfg(feature = "tls")]
    fn connect_tls(&self, host: String, port: u16) -> Result<Connection, Error> {
        match &self.proxy {
            Some(proxy) => {
                let connection = self.connect_proxy(proxy)?;
                let deadline = DispatchDeadline::start(self.connect_timeout)
                    .map_err(|error| Error::from_io(ErrorKind::Proxy, error))?;
                let (connection, leftover) = self.open_proxy_tunnel(
                    connection,
                    &tunnel_authority(&host, port)?,
                    proxy,
                    deadline,
                )?;
                if !leftover.is_empty() {
                    return Err(Error::with_source(
                        ErrorKind::Proxy,
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "proxy sent unexpected data after CONNECT",
                        ),
                    ));
                }
                self.tls_handshake(connection, host, deadline)
            }
            None => {
                let stream = self
                    .connect_tcp(&host, port)
                    .map_err(|error| Error::from_io(ErrorKind::Connect, error))?;
                let deadline = DispatchDeadline::start(self.connect_timeout)
                    .map_err(|error| Error::from_io(ErrorKind::Tls, error))?;
                self.tls_handshake(Connection::Tcp(stream), host, deadline)
            }
        }
    }

    #[cfg(feature = "tls")]
    fn tls_handshake(
        &self,
        mut connection: Connection,
        host: String,
        deadline: DispatchDeadline,
    ) -> Result<Connection, Error> {
        let server_name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| Error::with_source(ErrorKind::Tls, InvalidServerName(host.clone())))?;
        let mut session = rustls::ClientConnection::new(self.tls.clone(), server_name)
            .map_err(|error| Error::with_source(ErrorKind::Tls, error))?;
        {
            let mut header = [0; 5];
            let mut socket = DispatchSocket {
                stream: &mut connection,
                deadline,
                header: &mut header,
            };
            if let Err(cause) = session.complete_io(&mut socket) {
                let mut error = if error_is_pin_mismatch(&cause) {
                    Error::with_source(ErrorKind::Pin, cause)
                } else {
                    Error::from_io(ErrorKind::Tls, cause)
                };
                if socket.header.is_empty() {
                    error.first_record = Some(header);
                }
                return Err(error);
            }
            deadline
                .remaining_now()
                .map_err(|error| Error::from_io(ErrorKind::Tls, error))?;
        }
        match session.alpn_protocol() {
            Some(b"http/1.1") | None => {}
            Some(protocol) => {
                return Err(Error::with_source(
                    ErrorKind::Alpn,
                    UnsupportedAlpn(protocol.to_vec()),
                ))
            }
        }
        connection
            .set_timeouts(None, None)
            .map_err(|error| Error::from_io(ErrorKind::Tls, error))?;
        Ok(Connection::Tls(Box::new(TlsConnection {
            conn: session,
            sock: connection,
        })))
    }

    fn open_proxy_tunnel(
        &self,
        connection: Connection,
        authority: &str,
        proxy: &Proxy,
        deadline: DispatchDeadline,
    ) -> Result<(Connection, Vec<u8>), Error> {
        let mut request =
            format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n").into_bytes();
        if let Some(authorization) = &proxy.authorization {
            request.extend_from_slice(b"Proxy-Authorization: ");
            request.extend_from_slice(authorization.as_bytes());
            request.extend_from_slice(b"\r\n");
        }
        request.extend_from_slice(b"\r\n");
        let mut connection = DispatchConnection {
            connection,
            deadline,
        };
        connection
            .write_all(&request)
            .and_then(|()| connection.flush())
            .map_err(|error| Error::from_io(ErrorKind::Proxy, error))?;
        let mut buffered = Vec::new();
        loop {
            let head_end = read_response_head(&mut connection, &mut buffered)
                .map_err(remap_proxy_error)?;
            let head = buffered.drain(..head_end.end).collect::<Vec<_>>();
            buffered.drain(..head_end.delimiter);
            let ParsedHead { status, headers, .. } =
                parse_response_head(&head).map_err(remap_proxy_error)?;
            if status.is_informational() && status != StatusCode::SWITCHING_PROTOCOLS {
                continue;
            }
            if status.is_success() {
                let connection = connection.finish().map_err(remap_proxy_error)?;
                return Ok((connection, buffered));
            }
            return Err(Error::proxy_rejected(status, headers));
        }
    }

    #[cfg(not(feature = "tls"))]
    fn connect_tls(&self, _: String, _: u16) -> Result<Connection, Error> {
        Err(Error::new(ErrorKind::TlsUnavailable))
    }

    fn send_chunked<R: Read>(
        &self,
        parts: http::request::Parts,
        body: &mut R,
        timeout: Option<Duration>,
    ) -> Result<Response<ResponseBody>, Error> {
        if matches!(timeout, Some(timeout) if timeout.is_zero()) {
            return Err(Error::new(ErrorKind::InvalidTimeout));
        }
        let mut request = Request::from_parts(parts, ());
        let is_connect = request.method() == Method::CONNECT;
        match request.version() {
            Version::HTTP_10 | Version::HTTP_11 => {}
            _ => return Err(Error::new(ErrorKind::UnsupportedVersion)),
        }
        let origin = extract_origin(request.uri_mut(), is_connect).map_err(|error| {
            let kind = match error {
                NormalizeError::AbsoluteUriRequired => ErrorKind::AbsoluteUriRequired,
                NormalizeError::InvalidPort => ErrorKind::InvalidPort,
            };
            Error::with_source(kind, error)
        })?;
        normalize_http1_request(&mut request, self.set_host);
        let proxied_http = self.proxy.is_some()
            && origin.scheme().as_str() == "http"
            && !is_connect;
        if proxied_http {
            let absolute = absolute_form_uri(&origin, request.uri())?;
            *request.uri_mut() = absolute;
        }
        let head_request = request.method() == Method::HEAD;
        let mut parts = request.into_parts().0;
        parts.headers.remove(PROXY_AUTHORIZATION);
        if proxied_http {
            if let Some(authorization) = self
                .proxy
                .as_ref()
                .and_then(|proxy| proxy.authorization.clone())
            {
                parts.headers.insert(PROXY_AUTHORIZATION, authorization);
            }
        }
        let keep_alive = self
            .keep_alive
            .as_ref()
            .filter(|_| !has_close_token(&parts.headers));
        let idle = keep_alive.and_then(|keep_alive| keep_alive.slot.take(&origin, keep_alive.max_idle));
        let reuse = keep_alive.map(|keep_alive| Reuse {
            slot: keep_alive.slot.clone(),
            origin: origin.clone(),
        });
        let connection = match idle {
            Some(connection) => connection,
            None => self.connect(&origin)?,
        };
        let deadline = DispatchDeadline::start(timeout)
            .map_err(|error| Error::from_io(ErrorKind::SendRequest, error))?;
        let mut attempt = DispatchConnection {
            connection,
            deadline,
        };
        write_request_chunked(
            &mut attempt,
            &mut parts,
            body,
            self.keep_alive.is_none(),
        )
        .and_then(|()| {
            read_response(
                attempt,
                head_request,
                is_connect,
                reuse,
                self.decode_content,
            )
        })
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for [`Client`] connection and request-normalization policy.
pub struct Builder {
    client: Client,
}

impl Builder {
    fn new() -> Self {
        Self {
            client: Client {
                connect_timeout: None,
                set_host: true,
                keep_alive: None,
                resolver: Arc::new(SystemResolver),
                proxy: None,
                decode_content: false,
                #[cfg(feature = "tls")]
                tls: std::sync::Arc::new(default_tls_config()),
            },
        }
    }

    /// Replaces platform name resolution with a caller-supplied resolver.
    ///
    /// The resolver receives the connection host without IPv6 brackets and
    /// the port, and returns candidate addresses in preference order. The
    /// same resolver serves origin and proxy host lookups.
    pub fn resolver(mut self, resolver: Arc<dyn Resolver>) -> Self {
        self.client.resolver = resolver;
        self
    }

    /// Routes this client's connections through an HTTP or HTTPS proxy.
    ///
    /// [`Proxy::http`] reaches the proxy over TCP and [`Proxy::https`] over
    /// TLS with this client's TLS configuration. `http` origins use
    /// absolute-form request targets sent to the proxy; `https` origins open
    /// a `CONNECT` tunnel and then negotiate TLS and ALPN with the origin.
    /// Policy such as proxy configuration, environment fallbacks, and bypass
    /// matching stays with the caller.
    pub fn proxy(mut self, proxy: Proxy) -> Self {
        self.client.proxy = Some(proxy);
        self
    }

    /// Transparently decodes gzip and deflate response bodies.
    ///
    /// Off by default, leaving response bodies raw. When enabled, responses
    /// whose single `Content-Encoding` is `gzip`, `x-gzip`, or `deflate` are
    /// decoded as they stream; unsupported encodings fail the response with
    /// [`ErrorKind::UnsupportedContentEncoding`]. Decoded responses omit
    /// `Content-Encoding` and `Content-Length`. Corrupt, truncated, or
    /// trailing-data compressed streams fail the body read instead of
    /// reporting a clean end of stream.
    #[cfg(feature = "decode")]
    pub fn decode_content(mut self, enabled: bool) -> Self {
        self.client.decode_content = enabled;
        self
    }

    /// Bounds each TCP candidate connection and the TLS handshake after DNS
    /// resolution. Resolution is synchronous and cannot be preempted. For an
    /// `https` proxy the handshake bound applies to the proxy TLS session, and
    /// for a proxy tunnel the same bound covers the proxy CONNECT exchange and
    /// the origin TLS handshake. A zero duration is rejected because it
    /// expires before any connection attempt can start.
    pub fn connect_timeout(mut self, timeout: Duration) -> Result<Self, Error> {
        if timeout.is_zero() {
            return Err(Error::new(ErrorKind::InvalidTimeout));
        }
        self.client.connect_timeout = Some(timeout);
        Ok(self)
    }

    /// Controls whether a missing `Host` header is synthesized from the
    /// absolute request URI. The default is `true`.
    pub fn set_host(mut self, enabled: bool) -> Self {
        self.client.set_host = enabled;
        self
    }

    /// Keeps one idle connection for later requests to the same origin.
    ///
    /// Off by default: every request then opens its own connection and sends
    /// `Connection: close`. With this option the client omits that header
    /// and, once a response with a `Content-Length` or chunked body (or no
    /// body) has been read to its end, retains the connection for up to
    /// `max_idle`. There is one slot per client, shared by its clones, and no
    /// pool: a concurrent request opens its own connection, and the last
    /// connection returned wins the slot.
    ///
    /// Any error, a close-delimited or HTTP/1.0 response, `Connection: close`
    /// from either side, a body dropped before its end, or a request to
    /// another origin drops the connection. Expiry is checked when the next
    /// request starts; an idle connection is not closed in the background.
    /// See [`Replayable`] for requests that survive a stale connection. A
    /// zero `max_idle` is rejected.
    pub fn keep_alive(mut self, max_idle: Duration) -> Result<Self, Error> {
        if max_idle.is_zero() {
            return Err(Error::new(ErrorKind::InvalidTimeout));
        }
        self.client.keep_alive = Some(KeepAlive {
            max_idle,
            slot: IdleSlot::default(),
        });
        Ok(self)
    }

    /// Replaces the Rustls configuration used for HTTPS connections.
    #[cfg(feature = "tls")]
    pub fn tls_config(mut self, config: rustls::ClientConfig) -> Self {
        self.client.tls = std::sync::Arc::new(config);
        self
    }

    /// Finalizes the blocking client.
    pub fn build(self) -> Client {
        self.client
    }
}

#[cfg(feature = "tls")]
pub use h12tiny_tls_system::{
    ClientTrustSource, PlatformChainFailure, SpkiPin, SystemTrustError, SystemTrustErrorKind,
    SystemTrustSource, certificate_spki_sha256, client_identity_from_pem_files, is_pin_mismatch,
    root_store_from_pem_directory, root_store_from_pem_file,
};

/// Rustls configuration builder for the blocking HTTP/1.1 client.
///
/// It selects Graviola explicitly and verifies against the host system trust
/// store, offering only `http/1.1` through ALPN. The system verifier refreshes
/// the store as it changes; use [`Builder::tls_config`] for an explicit
/// static configuration such as a private verifier. Call
/// [`ClientTlsConfigBuilder::build_with_trust_source`] when the selected
/// source matters.
#[cfg(feature = "tls")]
pub struct ClientTlsConfigBuilder {
    inner: h12tiny_tls_system::SystemClientConfigBuilder,
}

#[cfg(feature = "tls")]
impl ClientTlsConfigBuilder {
    /// Starts with h12tiny's explicit Graviola provider and system trust.
    ///
    /// The store loads when [`Self::build`] runs and refreshes on later
    /// handshakes. A missing, unreadable, empty, or invalid store fails
    /// closed instead of falling back to embedded roots.
    pub fn new() -> Self {
        Self::with_provider(std::sync::Arc::new(rustls_graviola::default_provider()))
    }

    /// Starts with an explicitly supplied Rustls provider and system trust.
    pub fn with_provider(provider: std::sync::Arc<rustls::crypto::CryptoProvider>) -> Self {
        Self {
            inner: h12tiny_tls_system::SystemClientConfigBuilder::new(
                provider,
                vec![b"http/1.1".to_vec()],
            ),
        }
    }

    /// Replaces the system trust store with an explicit one for server
    /// certificate validation. Replacement never merges with system roots.
    pub fn root_certificates(mut self, roots: rustls::RootCertStore) -> Self {
        self.inner = self.inner.root_certificates(roots);
        self
    }

    /// Replaces system trust with roots loaded from one PEM file.
    ///
    /// Loading fails closed on unreadable, empty, malformed, or
    /// non-certificate input and never merges system roots.
    pub fn root_certificates_from_pem_file(
        self,
        path: &std::path::Path,
    ) -> Result<Self, SystemTrustError> {
        self.inner
            .root_certificates_from_pem_file(path)
            .map(|inner| Self { inner })
    }

    /// Replaces system trust with roots loaded from PEM files in one
    /// directory.
    ///
    /// Loading fails closed on unreadable, empty, malformed, or
    /// non-certificate input and never merges system roots.
    pub fn root_certificates_from_pem_directory(
        self,
        path: &std::path::Path,
    ) -> Result<Self, SystemTrustError> {
        self.inner
            .root_certificates_from_pem_directory(path)
            .map(|inner| Self { inner })
    }

    /// Adds one trust anchor to the store under construction.
    ///
    /// With the default system trust this snapshots the system store at
    /// build time and adds the anchor to that snapshot. Prefer
    /// [`Self::root_certificates`] with an explicit store when the snapshot
    /// boundary matters.
    pub fn add_root_certificate(
        self,
        certificate: rustls::pki_types::CertificateDer<'static>,
    ) -> Result<Self, rustls::Error> {
        self.inner
            .add_root_certificate(certificate)
            .map(|inner| Self { inner })
            .map_err(system_build_error)
    }

    /// Restricts TLS negotiation to exactly these protocol versions.
    ///
    /// By default, Rustls' safe protocol versions supported by the selected
    /// provider are used. Supplying an empty list makes [`Self::build`] return
    /// a Rustls configuration error rather than silently broadening policy.
    pub fn protocol_versions(
        mut self,
        versions: impl IntoIterator<Item = &'static rustls::SupportedProtocolVersion>,
    ) -> Self {
        self.inner = self.inner.protocol_versions(versions);
        self
    }

    /// Configures no TLS client authentication, which is the default.
    pub fn no_client_auth(mut self) -> Self {
        self.inner = self.inner.no_client_auth();
        self
    }

    /// Configures a certificate chain and private key for mutual TLS.
    pub fn client_auth(
        mut self,
        certificate_chain: Vec<rustls::pki_types::CertificateDer<'static>>,
        private_key: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> Self {
        self.inner = self.inner.client_auth(certificate_chain, private_key);
        self
    }

    /// Loads a client certificate chain and private key from PEM files.
    ///
    /// `private_key` defaults to the certificate file when `None`. Loading
    /// fails closed on unreadable, empty, malformed, encrypted, or ambiguous
    /// input.
    pub fn client_auth_from_pem_files(
        self,
        certificate_chain: &std::path::Path,
        private_key: Option<&std::path::Path>,
    ) -> Result<Self, SystemTrustError> {
        self.inner
            .client_auth_from_pem_files(certificate_chain, private_key)
            .map(|inner| Self { inner })
    }

    /// Requires the server leaf public key to match at least one pin.
    ///
    /// An empty pin list fails closed. Pinning disables session resumption so
    /// every new connection verifies the presented public key.
    pub fn pinned_public_keys(
        self,
        pins: impl IntoIterator<Item = SpkiPin>,
    ) -> Result<Self, SystemTrustError> {
        self.inner
            .pinned_public_keys(pins)
            .map(|inner| Self { inner })
    }

    /// Disables server certificate chain and hostname verification.
    ///
    /// This is an explicit, dangerous opt-in. TLS handshake signature checks
    /// and any configured public-key pins still apply.
    pub fn danger_no_certificate_verification(mut self) -> Self {
        self.inner = self.inner.danger_no_certificate_verification();
        self
    }

    /// Finishes a configuration that can negotiate HTTP/1.1 only.
    ///
    /// System trust loads now and fails closed when unavailable. Explicit
    /// stores are used as supplied.
    pub fn build(self) -> Result<rustls::ClientConfig, rustls::Error> {
        self.inner.build().map_err(system_build_error)
    }

    /// Finishes the configuration and reports which trust source won.
    pub fn build_with_trust_source(
        self,
    ) -> Result<(rustls::ClientConfig, h12tiny_tls_system::ClientTrustSource), rustls::Error> {
        self.inner
            .build_with_trust_source()
            .map_err(system_build_error)
    }
}

#[cfg(feature = "tls")]
fn system_build_error(error: h12tiny_tls_system::SystemTrustError) -> rustls::Error {
    rustls::Error::General(error.to_string())
}

#[cfg(feature = "tls")]
impl Default for ClientTlsConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Error returned while establishing, writing, or parsing one request.
#[derive(Debug)]
pub struct Error {
    #[cfg(feature = "tls")]
    first_record: Option<[u8; 5]>,
    kind: ErrorKind,
    source: Option<Box<dyn StdError + Send + Sync>>,
    before_response: bool,
    proxy_response: Option<Box<ProxyResponse>>,
}

/// Stable classification for a blocking client failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ErrorKind {
    AbsoluteUriRequired,
    InvalidPort,
    InvalidTarget,
    UnsupportedScheme,
    TlsUnavailable,
    Connect,
    Tls,
    Pin,
    Alpn,
    Proxy,
    UnsupportedVersion,
    UnsupportedUpgrade,
    SendRequest,
    Response,
    UnsupportedContentEncoding,
    Timeout,
    InvalidTimeout,
}

impl Error {
    fn new(kind: ErrorKind) -> Self {
        Self {
            kind,
            source: None,
            #[cfg(feature = "tls")]
            first_record: None,
            before_response: false,
            proxy_response: None,
        }
    }

    fn before_response(mut self) -> Self {
        self.before_response = true;
        self
    }

    fn with_source(kind: ErrorKind, source: impl Into<Box<dyn StdError + Send + Sync>>) -> Self {
        Self {
            kind,
            source: Some(source.into()),
            #[cfg(feature = "tls")]
            first_record: None,
            before_response: false,
            proxy_response: None,
        }
    }

    fn proxy_rejected(status: StatusCode, headers: HeaderMap) -> Self {
        let mut error = Self::new(ErrorKind::Proxy);
        error.proxy_response = Some(Box::new(ProxyResponse { status, headers }));
        error
    }

    fn from_io(kind: ErrorKind, error: io::Error) -> Self {
        let kind = if is_timeout(&error) {
            ErrorKind::Timeout
        } else {
            kind
        };
        Self::with_source(kind, error)
    }

    /// Status and headers returned when a proxy rejected a `CONNECT` tunnel.
    ///
    /// Present for [`ErrorKind::Proxy`] rejections of a `CONNECT` request or
    /// [`Client::connect_tunnel`], such as `407 Proxy Authentication Required`.
    /// Plain `http` proxy responses through [`Self::request`], including
    /// rejections, are ordinary responses returned from the request call and
    /// are not reported here.
    pub fn proxy_response(&self) -> Option<&ProxyResponse> {
        self.proxy_response.as_deref()
    }

    /// Reports whether the request failed during TLS establishment or
    /// certificate, hostname, ALPN, or public-key pin policy.
    pub fn is_tls(&self) -> bool {
        matches!(self.kind, ErrorKind::Tls | ErrorKind::Alpn | ErrorKind::Pin)
    }

    /// Reports whether TLS failed because the server public key matched no pin.
    pub fn is_pin_mismatch(&self) -> bool {
        self.kind == ErrorKind::Pin
    }

    /// The first five bytes received during a failed TLS handshake, if complete.
    /// These bytes may come from a plaintext peer.
    #[cfg(feature = "tls")]
    pub fn first_record_header(&self) -> Option<[u8; 5]> {
        self.first_record
    }

    /// Returns the boundary at which this request failed.
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Reports whether the configured blocking I/O timer expired.
    pub const fn is_timeout(&self) -> bool {
        matches!(self.kind, ErrorKind::Timeout)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.kind {
            ErrorKind::AbsoluteUriRequired => "client requests require an absolute URI",
            ErrorKind::InvalidPort => "request URI contains an invalid port",
            ErrorKind::InvalidTarget => "tunnel target authority is invalid",
            ErrorKind::UnsupportedScheme => "request URI scheme is unsupported",
            ErrorKind::TlsUnavailable => "HTTPS requires the `tls` feature",
            ErrorKind::Connect => "connection establishment failed",
            ErrorKind::Tls => "TLS negotiation or certificate validation failed",
            ErrorKind::Pin => "server public key does not match a pinned public key",
            ErrorKind::Alpn => "TLS ALPN did not select HTTP/1.1",
            ErrorKind::Proxy => "HTTP proxy request failed",
            ErrorKind::UnsupportedVersion => "request HTTP version is unsupported",
            ErrorKind::UnsupportedUpgrade => "HTTP/1 protocol upgrades are unsupported",
            ErrorKind::SendRequest => "HTTP request dispatch failed",
            ErrorKind::Response => "HTTP response framing failed",
            ErrorKind::UnsupportedContentEncoding => {
                "HTTP response content encoding is unsupported"
            }
            ErrorKind::Timeout => "blocking HTTP operation timed out",
            ErrorKind::InvalidTimeout => "timeout must be greater than zero",
        })
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn StdError + 'static))
    }
}

/// Blocking response body that owns its TCP or TLS connection.
pub struct ResponseBody {
    connection: Option<Connection>,
    buffered: Vec<u8>,
    mode: BodyMode,
    reuse: Option<Reuse>,
    read_timeout_set: bool,
    #[cfg(feature = "decode")]
    decoder: Option<ContentDecoder>,
}

#[cfg(feature = "decode")]
struct ContentDecoder {
    inflate: Inflate,
    input: Vec<u8>,
    input_pos: usize,
    finished: bool,
    failed: bool,
}

#[cfg(feature = "decode")]
impl ContentDecoder {
    fn new(window_bits: u8) -> Self {
        Self {
            inflate: Inflate::new(true, window_bits),
            input: Vec::new(),
            input_pos: 0,
            finished: false,
            failed: false,
        }
    }
}

/// A handle to interrupt I/O on a blocking connection or tunnel.
///
/// Dropping this handle releases its socket reference. Calling
/// [`Self::shutdown`] aborts the connection for the owner too.
#[derive(Debug)]
pub struct SocketShutdown(TcpStream);

impl SocketShutdown {
    /// Shuts down both directions of the connection, waking blocked socket I/O.
    ///
    /// The caller must discard the interrupted connection, response body, or
    /// tunnel.
    pub fn shutdown(&self) -> io::Result<()> {
        self.0.shutdown(std::net::Shutdown::Both)
    }
}

/// A handle to interrupt I/O on a blocking response connection.
#[doc(inline)]
pub use SocketShutdown as ResponseBodyShutdown;

impl ResponseBody {
    /// Duplicates the underlying socket for shutdown from another thread.
    ///
    /// Keep the handle only as long as the body so the duplicate does not
    /// extend the lifetime of the connection after reading. A client built
    /// with [`Builder::keep_alive`] hands its connection back when the body
    /// ends, after which this fails and an existing handle would act on the
    /// idle connection.
    pub fn shutdown_handle(&self) -> io::Result<ResponseBodyShutdown> {
        self.connection()?.socket().try_clone().map(SocketShutdown)
    }

    /// Sets the timeout for each subsequent blocking body read.
    ///
    /// `None` restores the platform's default blocking behavior. A zero
    /// duration is rejected by `TcpStream` and is therefore not a timeout
    /// shorthand.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        if self.is_complete() {
            return Ok(());
        }
        self.connection()?.set_read_timeout(timeout)?;
        self.read_timeout_set = timeout.is_some();
        Ok(())
    }

    fn connection(&self) -> io::Result<&Connection> {
        self.connection.as_ref().ok_or_else(connection_released)
    }

    fn connection_mut(&mut self) -> io::Result<&mut Connection> {
        self.connection.as_mut().ok_or_else(connection_released)
    }

    fn release_if_reusable(&mut self) {
        #[cfg(feature = "decode")]
        if self
            .decoder
            .as_ref()
            .is_some_and(|decoder| !decoder.finished || decoder.failed)
        {
            return;
        }
        let framed_end = matches!(
            self.mode,
            BodyMode::Empty
                | BodyMode::ContentLength(0)
                | BodyMode::Chunked(ChunkedBody::Complete)
        );
        if !framed_end || !self.buffered.is_empty() {
            return;
        }
        let (Some(reuse), Some(connection)) = (self.reuse.take(), self.connection.take()) else {
            return;
        };
        if self.read_timeout_set && connection.set_read_timeout(None).is_err() {
            return;
        }
        reuse.slot.put(Idle {
            origin: reuse.origin,
            connection,
            since: Instant::now(),
        });
    }

    /// Reports whether HTTP framing has already reached the end of this body.
    ///
    /// This is true after an empty or fixed-length body is consumed, or after
    /// the final chunk and trailers are parsed. Close-delimited bodies need an
    /// EOF read before their completion can be known.
    pub fn is_complete(&self) -> bool {
        #[cfg(feature = "decode")]
        if self
            .decoder
            .as_ref()
            .is_some_and(|decoder| !decoder.finished || decoder.failed)
        {
            return false;
        }
        matches!(
            self.mode,
            BodyMode::Empty
                | BodyMode::ContentLength(0)
                | BodyMode::Chunked(ChunkedBody::Complete)
                | BodyMode::EofComplete
        )
    }

    fn read_buffered(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if !self.buffered.is_empty() {
            let count = output.len().min(self.buffered.len());
            output[..count].copy_from_slice(&self.buffered[..count]);
            self.buffered.drain(..count);
            return Ok(count);
        }
        self.connection_mut()?.read(output)
    }

    fn read_exact_buffered(&mut self, output: &mut [u8]) -> io::Result<()> {
        let mut offset = 0;
        while offset < output.len() {
            let read = self.read_buffered(&mut output[offset..])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "HTTP response ended before its declared body framing completed",
                ));
            }
            offset += read;
        }
        Ok(())
    }

    fn read_line(&mut self, max_len: usize) -> io::Result<Vec<u8>> {
        loop {
            if let Some(end) = find_crlf(&self.buffered) {
                let line = self.buffered.drain(..end).collect();
                self.buffered.drain(..2);
                return Ok(line);
            }
            if self.buffered.len() >= max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP chunk line exceeds the configured limit",
                ));
            }
            let mut input = [0_u8; 4096];
            let read = self.connection_mut()?.read(&mut input)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "HTTP response ended in a chunk line",
                ));
            }
            self.buffered.extend_from_slice(&input[..read]);
        }
    }

    fn read_chunked(&mut self, output: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.mode {
                BodyMode::Chunked(ChunkedBody::Complete) => return Ok(0),
                BodyMode::Chunked(ChunkedBody::Data { remaining }) => {
                    let wanted = output
                        .len()
                        .min(usize::try_from(remaining.get()).unwrap_or(usize::MAX));
                    let read = self.read_buffered(&mut output[..wanted])?;
                    if read == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "HTTP response ended in a chunk",
                        ));
                    }
                    let count = u64::try_from(read).expect("usize fits in u64");
                    let remaining = remaining.get() - count;
                    self.mode = match NonZeroU64::new(remaining) {
                        Some(remaining) => BodyMode::Chunked(ChunkedBody::Data { remaining }),
                        None => BodyMode::Chunked(ChunkedBody::Separator(SeparatorProgress::Start)),
                    };
                    return Ok(read);
                }
                BodyMode::Chunked(ChunkedBody::Separator(progress)) => {
                    let mut byte = [0_u8; 1];
                    self.read_exact_buffered(&mut byte)?;
                    self.mode = match (progress, byte[0]) {
                        (SeparatorProgress::Start, b'\r') => BodyMode::Chunked(
                            ChunkedBody::Separator(SeparatorProgress::AfterCarriageReturn),
                        ),
                        (SeparatorProgress::AfterCarriageReturn, b'\n') => {
                            BodyMode::Chunked(ChunkedBody::Size)
                        }
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "HTTP chunk data was not followed by CRLF",
                            ))
                        }
                    };
                }
                BodyMode::Chunked(ChunkedBody::Size) => {
                    let line = self.read_line(MAX_CHUNK_LINE_BYTES)?;
                    let size = parse_chunk_size(&line)?;
                    self.mode = match NonZeroU64::new(size) {
                        Some(remaining) => BodyMode::Chunked(ChunkedBody::Data { remaining }),
                        None => BodyMode::Chunked(ChunkedBody::Trailers { counted: 0 }),
                    };
                }
                BodyMode::Chunked(ChunkedBody::Trailers { counted }) => {
                    let line = self.read_line(MAX_CHUNK_LINE_BYTES)?;
                    let counted = counted.saturating_add(line.len().saturating_add(2));
                    self.mode = BodyMode::Chunked(ChunkedBody::Trailers { counted });
                    if counted > MAX_TRAILER_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "HTTP response trailers exceed the configured limit",
                        ));
                    }
                    if line.is_empty() {
                        self.mode = BodyMode::Chunked(ChunkedBody::Complete);
                        return Ok(0);
                    }
                    if !line.contains(&b':') {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "malformed HTTP response trailer",
                        ));
                    }
                }
                _ => unreachable!("chunked reader requires chunked body state"),
            }
        }
    }
}

impl Read for ResponseBody {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        #[cfg(feature = "decode")]
        let read = if self.decoder.is_some() {
            self.read_decoded(output)?
        } else {
            self.read_framed(output)?
        };
        #[cfg(not(feature = "decode"))]
        let read = self.read_framed(output)?;
        self.release_if_reusable();
        Ok(read)
    }
}

#[cfg(feature = "decode")]
impl ResponseBody {
    fn read_decoded(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let Some(mut decoder) = self.decoder.take() else {
            return self.read_framed(output);
        };
        if decoder.failed {
            self.decoder = Some(decoder);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "compressed response is unusable after an earlier error",
            ));
        }
        let result = self.decode_into(&mut decoder, output);
        if let Err(error) = &result {
            if !matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                decoder.failed = true;
            }
        }
        self.decoder = Some(decoder);
        result
    }

    fn decode_into(
        &mut self,
        decoder: &mut ContentDecoder,
        output: &mut [u8],
    ) -> io::Result<usize> {
        loop {
            if decoder.finished {
                let mut probe = [0_u8; 4096];
                if self.read_framed(&mut probe)? == 0 {
                    return Ok(0);
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "compressed response has trailing data",
                ));
            }
            if decoder.input_pos >= decoder.input.len() {
                let mut buffer = [0_u8; MAX_DECODE_INPUT_BYTES];
                let read = self.read_framed(&mut buffer)?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "compressed response ended before its stream end",
                    ));
                }
                decoder.input.clear();
                decoder.input_pos = 0;
                decoder.input.extend_from_slice(&buffer[..read]);
            }
            let before_in = decoder.inflate.total_in();
            let before_out = decoder.inflate.total_out();
            let status = decoder
                .inflate
                .decompress(
                    &decoder.input[decoder.input_pos..],
                    output,
                    InflateFlush::NoFlush,
                )
                .map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid compressed response: {}", error.as_str()),
                    )
                })?;
            let consumed = usize::try_from(decoder.inflate.total_in() - before_in)
                .expect("consumed bytes fit in usize");
            let produced = usize::try_from(decoder.inflate.total_out() - before_out)
                .expect("produced bytes fit in usize");
            decoder.input_pos += consumed;
            let input_remaining = decoder.input_pos < decoder.input.len();
            if !input_remaining {
                decoder.input.clear();
                decoder.input_pos = 0;
            }
            match status {
                InflateStatus::StreamEnd => {
                    decoder.finished = true;
                    if input_remaining {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "compressed response has trailing data",
                        ));
                    }
                    if produced > 0 {
                        return Ok(produced);
                    }
                }
                InflateStatus::Ok | InflateStatus::BufError => {
                    if produced > 0 {
                        return Ok(produced);
                    }
                    if consumed == 0 && input_remaining {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "compressed response made no progress",
                        ));
                    }
                }
            }
        }
    }
}

impl ResponseBody {
    fn read_framed(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        match self.mode {
            BodyMode::Empty => Ok(0),
            BodyMode::Eof => {
                let read = self.read_buffered(output)?;
                if read == 0 {
                    self.mode = BodyMode::EofComplete;
                }
                Ok(read)
            }
            BodyMode::EofComplete => Ok(0),
            BodyMode::ContentLength(remaining) => {
                if remaining == 0 {
                    return Ok(0);
                }
                let wanted = output
                    .len()
                    .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let read = self.read_buffered(&mut output[..wanted])?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "HTTP response ended before its Content-Length",
                    ));
                }
                self.mode = BodyMode::ContentLength(
                    remaining - u64::try_from(read).expect("usize fits in u64"),
                );
                Ok(read)
            }
            BodyMode::Chunked(_) => self.read_chunked(output),
        }
    }
}

impl fmt::Debug for ResponseBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResponseBody")
            .finish_non_exhaustive()
    }
}

enum Connection {
    Tcp(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<TlsConnection>),
}

#[cfg(feature = "tls")]
struct TlsConnection {
    conn: rustls::ClientConnection,
    sock: Connection,
}

impl Connection {
    fn socket(&self) -> &TcpStream {
        match self {
            Self::Tcp(stream) => stream,
            #[cfg(feature = "tls")]
            Self::Tls(stream) => stream.sock.socket(),
        }
    }

    fn set_timeouts(
        &self,
        read_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> io::Result<()> {
        let socket = self.socket();
        socket
            .set_read_timeout(read_timeout)
            .and_then(|()| socket.set_write_timeout(write_timeout))
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket().set_read_timeout(timeout)
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket().set_write_timeout(timeout)
    }
}

impl Read for Connection {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(output),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => rustls::Stream::new(&mut tls.conn, &mut tls.sock).read(output),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(input),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => rustls::Stream::new(&mut tls.conn, &mut tls.sock).write(input),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(_) => Ok(()),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => rustls::Stream::new(&mut tls.conn, &mut tls.sock).flush(),
        }
    }
}

#[derive(Clone, Copy)]
enum BodyMode {
    Empty,
    ContentLength(u64),
    Chunked(ChunkedBody),
    Eof,
    EofComplete,
}

#[derive(Clone, Copy)]
enum ChunkedBody {
    Size,
    Data { remaining: NonZeroU64 },
    Separator(SeparatorProgress),
    Trailers { counted: usize },
    Complete,
}

#[derive(Clone, Copy)]
enum SeparatorProgress {
    Start,
    AfterCarriageReturn,
}

#[derive(Clone, Copy, Debug)]
enum DispatchDeadline {
    Unlimited,
    At(Instant),
}

impl DispatchDeadline {
    fn start(timeout: Option<Duration>) -> io::Result<Self> {
        match timeout {
            Some(duration) => Self::at(duration, Instant::now()),
            None => Ok(Self::Unlimited),
        }
    }

    fn at(duration: Duration, now: Instant) -> io::Result<Self> {
        now.checked_add(duration)
            .map(Self::At)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "request timeout exceeds the monotonic clock range",
                )
            })
    }

    fn remaining_now(self) -> io::Result<Option<Duration>> {
        match self {
            Self::Unlimited => Ok(None),
            Self::At(_) => self.remaining_at(Instant::now()),
        }
    }

    fn remaining_at(self, now: Instant) -> io::Result<Option<Duration>> {
        match self {
            Self::Unlimited => Ok(None),
            Self::At(deadline) => match deadline.checked_duration_since(now) {
                Some(remaining) if !remaining.is_zero() => Ok(Some(remaining)),
                _ => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request dispatch deadline elapsed",
                )),
            },
        }
    }

    fn set_read_timeout(self, stream: &TcpStream) -> io::Result<()> {
        match self {
            Self::Unlimited => Ok(()),
            Self::At(_) => stream.set_read_timeout(self.remaining_now()?),
        }
    }

    fn set_write_timeout(self, stream: &TcpStream) -> io::Result<()> {
        match self {
            Self::Unlimited => Ok(()),
            Self::At(_) => stream.set_write_timeout(self.remaining_now()?),
        }
    }
}

/// Applies one request deadline to every socket operation through final headers.
struct DispatchConnection {
    connection: Connection,
    deadline: DispatchDeadline,
}

#[cfg(feature = "tls")]
struct DispatchSocket<'a> {
    header: &'a mut [u8],
    stream: &'a mut Connection,
    deadline: DispatchDeadline,
}

#[cfg(feature = "tls")]
impl Read for DispatchSocket<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.deadline.set_read_timeout(self.stream.socket())?;
        let n = check_deadline_after(self.deadline, self.stream.read(output))?;
        let take = n.min(self.header.len());
        self.header.write_all(&output[..take])?;
        Ok(n)
    }
}

#[cfg(feature = "tls")]
impl Write for DispatchSocket<'_> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.deadline.set_write_timeout(self.stream.socket())?;
        check_deadline_after(self.deadline, self.stream.write(input))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.deadline.set_write_timeout(self.stream.socket())?;
        check_deadline_after(self.deadline, self.stream.flush())
    }
}

impl DispatchConnection {
    fn finish(self) -> Result<Connection, Error> {
        if matches!(self.deadline, DispatchDeadline::At(_)) {
            self.deadline
                .remaining_now()
                .map_err(|error| Error::from_io(ErrorKind::Response, error))?;
            self.connection
                .set_timeouts(None, None)
                .map_err(|error| Error::from_io(ErrorKind::Response, error))?;
        }
        Ok(self.connection)
    }

    fn check_after<T>(&self, result: io::Result<T>) -> io::Result<T> {
        check_deadline_after(self.deadline, result)
    }
}

fn check_deadline_after<T>(
    deadline: DispatchDeadline,
    result: io::Result<T>,
) -> io::Result<T> {
    match result {
        Ok(value) => {
            deadline.remaining_now()?;
            Ok(value)
        }
        Err(error) => Err(error),
    }
}

impl Read for DispatchConnection {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let result = match &mut self.connection {
            Connection::Tcp(stream) => {
                self.deadline.set_read_timeout(stream)?;
                stream.read(output)
            }
            #[cfg(feature = "tls")]
            Connection::Tls(tls) => {
                let mut socket = DispatchSocket {
                    header: &mut [],
                    stream: &mut tls.sock,
                    deadline: self.deadline,
                };
                rustls::Stream::new(&mut tls.conn, &mut socket).read(output)
            }
        };
        self.check_after(result)
    }
}

impl Write for DispatchConnection {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        let result = match &mut self.connection {
            Connection::Tcp(stream) => {
                self.deadline.set_write_timeout(stream)?;
                stream.write(input)
            }
            #[cfg(feature = "tls")]
            Connection::Tls(tls) => {
                let mut socket = DispatchSocket {
                    header: &mut [],
                    stream: &mut tls.sock,
                    deadline: self.deadline,
                };
                rustls::Stream::new(&mut tls.conn, &mut socket).write(input)
            }
        };
        self.check_after(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = match &mut self.connection {
            Connection::Tcp(_) => Ok(()),
            #[cfg(feature = "tls")]
            Connection::Tls(tls) => {
                let mut socket = DispatchSocket {
                    header: &mut [],
                    stream: &mut tls.sock,
                    deadline: self.deadline,
                };
                rustls::Stream::new(&mut tls.conn, &mut socket).flush()
            }
        };
        self.check_after(result)
    }
}

fn tunnel_authority(host: &str, port: u16) -> Result<String, Error> {
    let host = strip_brackets(host);
    if host.is_empty() {
        return Err(Error::new(ErrorKind::InvalidTarget));
    }
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    match http::uri::Authority::try_from(authority.as_str()) {
        Ok(parsed)
            if parsed.as_str() == authority
                && !authority.contains('@')
                && parsed.port_u16() == Some(port) =>
        {
            Ok(authority)
        }
        _ => Err(Error::new(ErrorKind::InvalidTarget)),
    }
}

fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

fn absolute_form_uri(origin: &Origin, origin_form: &http::Uri) -> Result<http::Uri, Error> {
    let uri = origin.uri();
    let host = uri
        .host()
        .ok_or_else(|| Error::new(ErrorKind::AbsoluteUriRequired))?;
    let authority = match origin.authority().port_u16() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let mut parts = http::uri::Parts::default();
    parts.scheme = Some(origin.scheme().clone());
    parts.authority = Some(authority.parse::<http::uri::Authority>().map_err(|error| {
        Error::with_source(ErrorKind::AbsoluteUriRequired, error)
    })?);
    parts.path_and_query = Some(
        origin_form
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/")),
    );
    http::Uri::from_parts(parts).map_err(|error| {
        Error::with_source(ErrorKind::AbsoluteUriRequired, error)
    })
}

fn serialize_request_head(parts: &http::request::Parts) -> Vec<u8> {
    let mut head = Vec::with_capacity(512);
    head.extend_from_slice(parts.method.as_str().as_bytes());
    head.push(b' ');
    head.extend_from_slice(parts.uri.to_string().as_bytes());
    head.extend_from_slice(b" HTTP/1.1\r\n");
    for (name, value) in &parts.headers {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    head
}

fn apply_connection_close(parts: &mut http::request::Parts, send_close: bool) {
    if send_close && !parts.headers.contains_key(CONNECTION) {
        parts
            .headers
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
}

/// Writes the request line, headers, and any in-memory body that fits beside
/// them as one buffer, so a small request is one socket write and one TLS
/// record. A streamed body follows its head in separate writes.
fn write_request(
    connection: &mut impl Write,
    parts: &mut http::request::Parts,
    content_length: u64,
    buffered_body: &[u8],
    body: impl Read,
    send_close: bool,
) -> Result<(), Error> {
    if !parts.headers.contains_key(CONTENT_LENGTH) && !parts.headers.contains_key(TRANSFER_ENCODING)
    {
        let value = HeaderValue::from_str(&content_length.to_string())
            .expect("the decimal length of a body is a valid HTTP header value");
        parts.headers.insert(CONTENT_LENGTH, value);
    }
    apply_connection_close(parts, send_close);
    let mut head = serialize_request_head(parts);
    let mut separate_body = buffered_body;
    if head.len() + buffered_body.len() <= MAX_COALESCED_REQUEST_BYTES {
        head.extend_from_slice(buffered_body);
        separate_body = &[];
    }
    let send_error = |error| Error::from_io(ErrorKind::SendRequest, error);
    let write_error = |error| send_error(error).before_response();
    connection.write_all(&head).map_err(write_error)?;
    if !separate_body.is_empty() {
        connection.write_all(separate_body).map_err(write_error)?;
    }
    let streamed = content_length.saturating_sub(buffered_body.len() as u64);
    let sent = io::copy(&mut body.take(streamed), &mut *connection).map_err(send_error)?
        + buffered_body.len() as u64;
    if sent != content_length {
        return Err(Error::with_source(
            ErrorKind::SendRequest,
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "request body ended before its declared length",
            ),
        ));
    }
    connection.flush().map_err(write_error)
}

fn write_request_chunked(
    connection: &mut impl Write,
    parts: &mut http::request::Parts,
    body: &mut impl Read,
    send_close: bool,
) -> Result<(), Error> {
    if !parts.headers.contains_key(TRANSFER_ENCODING) {
        parts
            .headers
            .insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    }
    apply_connection_close(parts, send_close);
    let head = serialize_request_head(parts);
    let send_error = |error| Error::from_io(ErrorKind::SendRequest, error);
    let write_error = |error| send_error(error).before_response();
    connection.write_all(&head).map_err(write_error)?;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = body
            .read(&mut buffer)
            .map_err(|error| Error::from_io(ErrorKind::SendRequest, error))?;
        if read == 0 {
            break;
        }
        let size = format!("{read:x}\r\n").into_bytes();
        connection.write_all(&size).map_err(write_error)?;
        connection.write_all(&buffer[..read]).map_err(write_error)?;
        connection.write_all(b"\r\n").map_err(write_error)?;
    }
    connection.write_all(b"0\r\n\r\n").map_err(write_error)?;
    connection.flush().map_err(write_error)
}

fn remap_proxy_error(mut error: Error) -> Error {
    if error.kind == ErrorKind::Response {
        error.kind = ErrorKind::Proxy;
    }
    error
}

#[cfg(feature = "tls")]
fn error_is_pin_mismatch(error: &io::Error) -> bool {
    fn check(error: &(dyn StdError + 'static)) -> bool {
        if let Some(tls_error) = error.downcast_ref::<rustls::Error>() {
            return h12tiny_tls_system::is_pin_mismatch(tls_error);
        }
        if let Some(io_error) = error.downcast_ref::<io::Error>() {
            if let Some(inner) = io_error.get_ref() {
                if check(inner) {
                    return true;
                }
            }
        }
        error.source().is_some_and(check)
    }
    check(error)
}

#[cfg(feature = "decode")]
fn response_decoder(
    headers: &HeaderMap,
    mode: BodyMode,
) -> Result<Option<ContentDecoder>, Error> {
    if matches!(mode, BodyMode::Empty | BodyMode::ContentLength(0)) {
        return Ok(None);
    }
    let codings = headers
        .get_all(http::header::CONTENT_ENCODING)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .map(trim_ows)
        .filter(|coding| !coding.is_empty())
        .collect::<Vec<_>>();
    if codings.is_empty() {
        return Ok(None);
    }
    if codings.len() != 1 {
        return Err(content_encoding_error(
            "HTTP response has multiple content encodings",
        ));
    }
    let coding = codings[0];
    if coding.eq_ignore_ascii_case(b"identity") {
        Ok(None)
    } else if coding.eq_ignore_ascii_case(b"gzip") || coding.eq_ignore_ascii_case(b"x-gzip") {
        Ok(Some(ContentDecoder::new(31)))
    } else if coding.eq_ignore_ascii_case(b"deflate") {
        Ok(Some(ContentDecoder::new(47)))
    } else {
        Err(content_encoding_error(&format!(
            "unsupported HTTP Content-Encoding {}",
            String::from_utf8_lossy(coding)
        )))
    }
}

#[cfg(feature = "decode")]
fn content_encoding_error(message: &str) -> Error {
    Error::with_source(
        ErrorKind::UnsupportedContentEncoding,
        io::Error::new(io::ErrorKind::InvalidData, message.to_owned()),
    )
}

fn read_response(
    mut connection: DispatchConnection,
    head_request: bool,
    connect_request: bool,
    reuse: Option<Reuse>,
    decode_content: bool,
) -> Result<Response<ResponseBody>, Error> {
    let mut buffered = Vec::new();
    let mut response_started = false;
    loop {
        let head_end = read_response_head(&mut connection, &mut buffered).map_err(|error| {
            if response_started || !buffered.is_empty() {
                error
            } else {
                error.before_response()
            }
        })?;
        response_started = true;
        let raw_head = buffered
            .drain(..head_end.end + head_end.delimiter)
            .collect::<Vec<_>>();
        let ParsedHead {
            status,
            version,
            headers,
            status_line_end,
        } = parse_response_head(&raw_head[..head_end.end])?;
        // RFC 9112 interim responses do not carry a message body. Continue
        // until the final response while retaining any bytes already read.
        if status.is_informational() && status != StatusCode::SWITCHING_PROTOCOLS {
            continue;
        }
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::new(ErrorKind::UnsupportedUpgrade));
        }
        if connect_request && status.is_success() {
            return Err(Error::new(ErrorKind::UnsupportedUpgrade));
        }
        let mode = response_body_mode(&headers, status, head_request)?;
        #[cfg(feature = "decode")]
        let decoder = if decode_content {
            response_decoder(&headers, mode)?
        } else {
            None
        };
        #[cfg(not(feature = "decode"))]
        let _ = decode_content;
        #[cfg(feature = "decode")]
        let headers = {
            let mut headers = headers;
            if decoder.is_some() {
                headers.remove(http::header::CONTENT_ENCODING);
                headers.remove(CONTENT_LENGTH);
            }
            headers
        };
        let connection = connection.finish()?;
        let reuse = reuse.filter(|_| {
            version == Version::HTTP_11
                && !has_close_token(&headers)
                && !matches!(mode, BodyMode::Eof)
        });
        let mut body = ResponseBody {
            connection: Some(connection),
            buffered,
            mode,
            reuse,
            read_timeout_set: false,
            #[cfg(feature = "decode")]
            decoder,
        };
        body.release_if_reusable();
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.version_mut() = version;
        *response.headers_mut() = headers;
        response.extensions_mut().insert(ResponseHead {
            raw: raw_head.into_boxed_slice(),
            status_line_end,
        });
        return Ok(response);
    }
}

fn read_response_head(
    connection: &mut DispatchConnection,
    buffered: &mut Vec<u8>,
) -> Result<HeadEnd, Error> {
    loop {
        if let Some(head_end) = find_head_end_delimited(buffered) {
            return Ok(head_end);
        }
        if buffered.len() >= MAX_RESPONSE_HEAD_BYTES {
            return Err(response_error(
                "HTTP response headers exceed the configured limit",
            ));
        }
        let mut input = [0_u8; 4096];
        let read = connection
            .read(&mut input)
            .map_err(|error| Error::from_io(ErrorKind::Response, error))?;
        if read == 0 {
            return Err(response_error(
                "connection closed before HTTP response headers",
            ));
        }
        buffered.extend_from_slice(&input[..read]);
    }
}

/// Parsed fields of one received HTTP/1.x response head.
#[derive(Debug)]
struct ParsedHead {
    status: StatusCode,
    version: Version,
    headers: HeaderMap,
    /// Length of the status line without its line ending.
    status_line_end: usize,
}

fn parse_response_head(head: &[u8]) -> Result<ParsedHead, Error> {
    let mut lines = head.split(|byte| *byte == b'\n');
    let status_line = strip_line_crlf(
        lines
            .next()
            .ok_or_else(|| response_error("malformed HTTP response status line"))?,
    )?;
    let status_line_end = status_line.len();
    let status_line = std::str::from_utf8(status_line)
        .map_err(|_| response_error("HTTP response status line was not ASCII"))?;
    let mut fields = status_line.splitn(3, ' ');
    let version = match fields.next() {
        Some("HTTP/1.0") => Version::HTTP_10,
        Some("HTTP/1.1") => Version::HTTP_11,
        _ => return Err(response_error("response did not use HTTP/1.x")),
    };
    let status = fields
        .next()
        .ok_or_else(|| response_error("HTTP response omitted its status code"))?
        .parse::<u16>()
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .ok_or_else(|| response_error("HTTP response supplied an invalid status code"))?;

    let mut folded: Vec<(&[u8], Cow<'_, [u8]>)> = Vec::new();
    for line in lines {
        let line = strip_line_crlf(line)?;
        if line.is_empty() {
            return Err(response_error(
                "unexpected empty line in HTTP response headers",
            ));
        }
        // A continuation line (obs-fold: leading SP or HTAB) extends the previous header
        // value. RFC 9112 deprecates the form, but libcurl accepts it and some CGIs send it.
        if matches!(line.first(), Some(b' ' | b'\t')) {
            let Some((_, value)) = folded.last_mut() else {
                return Err(response_error("malformed HTTP response header"));
            };
            let addition = trim_ows(line);
            if !addition.is_empty() {
                let mut joined = value.to_vec();
                if !trim_ows(&joined).is_empty() {
                    joined.push(b' ');
                }
                joined.extend_from_slice(addition);
                *value = Cow::Owned(joined);
            }
            continue;
        }
        let separator = line
            .iter()
            .position(|byte| *byte == b':')
            .ok_or_else(|| response_error("malformed HTTP response header"))?;
        folded.push((&line[..separator], Cow::Borrowed(trim_ows(&line[separator + 1..]))));
    }
    let mut headers = HeaderMap::new();
    for (name, value) in folded {
        let name = HeaderName::from_bytes(name)
            .map_err(|_| response_error("HTTP response header name was invalid"))?;
        let value = HeaderValue::from_bytes(&value)
            .map_err(|_| response_error("HTTP response header value was invalid"))?;
        headers.append(name, value);
    }
    Ok(ParsedHead {
        status,
        version,
        headers,
        status_line_end,
    })
}

fn strip_line_crlf(line: &[u8]) -> Result<&[u8], Error> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.contains(&b'\r') {
        return Err(response_error(
            "HTTP response header was not CRLF terminated",
        ));
    }
    Ok(line)
}

fn response_body_mode(
    headers: &HeaderMap,
    status: StatusCode,
    head_request: bool,
) -> Result<BodyMode, Error> {
    if head_request
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return Ok(BodyMode::Empty);
    }
    let transfer_codings = headers
        .get_all(TRANSFER_ENCODING)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .map(trim_ows)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    if !transfer_codings.is_empty() {
        if headers.contains_key(CONTENT_LENGTH)
            || transfer_codings.len() != 1
            || !transfer_codings[0].eq_ignore_ascii_case(b"chunked")
        {
            return Err(response_error(
                "HTTP response has unsupported or ambiguous transfer framing",
            ));
        }
        return Ok(BodyMode::Chunked(ChunkedBody::Size));
    }

    let mut content_length = None;
    for value in headers.get_all(CONTENT_LENGTH).iter() {
        let value = std::str::from_utf8(trim_ows(value.as_bytes()))
            .map_err(|_| response_error("HTTP Content-Length was not ASCII"))?
            .parse::<u64>()
            .map_err(|_| response_error("HTTP Content-Length was invalid"))?;
        match content_length {
            Some(previous) if previous != value => {
                return Err(response_error(
                    "HTTP response has conflicting Content-Length values",
                ))
            }
            _ => content_length = Some(value),
        }
    }
    Ok(match content_length {
        Some(length) => BodyMode::ContentLength(length),
        None => BodyMode::Eof,
    })
}

/// The end of an HTTP response head in a buffered stream.
struct HeadEnd {
    /// Bytes from the start of the buffer up to (not including) the line break that ends the
    /// last header line.
    end: usize,
    /// Bytes from `end` through the blank line that terminates the head.
    delimiter: usize,
}

#[cfg(test)]
fn find_head_end(bytes: &[u8]) -> Option<usize> {
    find_head_end_delimited(bytes).map(|head_end| head_end.end)
}

/// Scans lines for the blank line that ends an HTTP head.
///
/// The standard form ends every line with CRLF; some servers, notably NPH CGI scripts, end
/// their lines with a bare LF, and libcurl accepts that too. Each line may carry its own
/// CRLF or LF ending, so a mixed head terminates at the first blank line of either form.
/// The scan stops at the first `\n` that ends an empty line, without rescanning the buffer.
fn find_head_end_delimited(bytes: &[u8]) -> Option<HeadEnd> {
    let mut line_start = 0;
    let mut last_content_end = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let line = &bytes[line_start..index];
        let is_blank = line.is_empty() || line == b"\r";
        if is_blank {
            return Some(HeadEnd {
                end: last_content_end,
                delimiter: index - last_content_end + 1,
            });
        }
        let content = line.strip_suffix(b"\r").unwrap_or(line);
        last_content_end = line_start + content.len();
        line_start = index + 1;
    }
    None
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|window| window == b"\r\n")
}

fn trim_ows(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.first(), Some(b' ' | b'\t')) {
        bytes = &bytes[1..];
    }
    while matches!(bytes.last(), Some(b' ' | b'\t')) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn parse_chunk_size(line: &[u8]) -> io::Result<u64> {
    let size = line.split(|byte| *byte == b';').next().unwrap_or_default();
    let size = std::str::from_utf8(trim_ows(size))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HTTP chunk size was not ASCII"))?;
    u64::from_str_radix(size, 16)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HTTP chunk size was invalid"))
}

fn response_error(message: &'static str) -> Error {
    Error::with_source(
        ErrorKind::Response,
        io::Error::new(io::ErrorKind::InvalidData, message),
    )
}

fn connection_released() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "the response body returned its connection for reuse",
    )
}

fn has_close_token(headers: &HeaderMap) -> bool {
    headers
        .get_all(CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .any(|token| trim_ows(token).eq_ignore_ascii_case(b"close"))
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

#[cfg(feature = "tls")]
fn default_tls_config() -> rustls::ClientConfig {
    h12tiny_tls_system::system_client_config_lazy(
        std::sync::Arc::new(rustls_graviola::default_provider()),
        vec![b"http/1.1".to_vec()],
    )
}

#[cfg(feature = "tls")]
#[derive(Debug)]
struct InvalidServerName(String);

#[cfg(feature = "tls")]
impl fmt::Display for InvalidServerName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid TLS server name {:?}", self.0)
    }
}

#[cfg(feature = "tls")]
impl StdError for InvalidServerName {}

#[cfg(feature = "tls")]
#[derive(Debug)]
struct UnsupportedAlpn(Vec<u8>);

#[cfg(feature = "tls")]
impl fmt::Display for UnsupportedAlpn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "server selected unsupported ALPN {:?}", self.0)
    }
}

#[cfg(feature = "tls")]
impl StdError for UnsupportedAlpn {}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use http::Request;

    use super::{Client, ErrorKind};

    #[cfg(feature = "tls")]
    #[test]
    fn failed_handshake_keeps_only_a_complete_first_header() {
        for (reply, expected) in [(b"HTTP/1.1".as_slice(), Some(*b"HTTP/")), (b"HT", None)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let peer = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.read_exact(&mut [0; 5]).unwrap();
                socket.write_all(reply).unwrap();
                socket.shutdown(std::net::Shutdown::Write).unwrap();
                let _ = std::io::copy(&mut socket, &mut std::io::sink());
            });
            let client = Client::builder().build();
            let error = client.connect_tls(addr.ip().to_string(), addr.port()).err().unwrap();
            assert_eq!(error.first_record_header(), expected);
            peer.join().unwrap();
        }
    }

    struct ReleasedBody {
        release: mpsc::Receiver<()>,
        sent_first: bool,
        sent_second: bool,
    }

    impl Read for ReleasedBody {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if output.is_empty() || self.sent_second {
                return Ok(0);
            }
            if !self.sent_first {
                self.sent_first = true;
                output[0] = b'a';
                return Ok(1);
            }
            self.release.recv().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "request body release signal was dropped",
                )
            })?;
            self.sent_second = true;
            output[0] = b'b';
            Ok(1)
        }
    }

    #[test]
    fn dispatch_deadline_uses_the_remaining_budget_at_the_supplied_instant() {
        let start = Instant::now();
        let deadline = super::DispatchDeadline::at(Duration::from_secs(10), start).unwrap();

        assert_eq!(
            deadline.remaining_at(start).unwrap(),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            deadline.remaining_at(start + Duration::from_secs(3)).unwrap(),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            deadline
                .remaining_at(start + Duration::from_secs(10))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::TimedOut
        );
        assert_eq!(
            deadline
                .remaining_at(start + Duration::from_secs(11))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::TimedOut
        );
        assert_eq!(
            super::DispatchDeadline::start(None)
                .unwrap()
                .remaining_at(start + Duration::from_secs(20))
                .unwrap(),
            None
        );
        assert_eq!(
            super::DispatchDeadline::at(Duration::MAX, start)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn invalid_explicit_port_has_its_own_error_kind() {
        let request = Request::builder()
            .uri("http://127.0.0.1:8080x/path")
            .body(Vec::new())
            .unwrap();

        let error = match Client::new().request(request) {
            Err(error) => error,
            Ok(_) => panic!("an invalid port must not fall back to the scheme default"),
        };
        assert_eq!(error.kind(), ErrorKind::InvalidPort);
    }

    #[test]
    fn writes_normalized_request_and_reads_chunked_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (request_sent, request_received) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            loop {
                let mut input = [0_u8; 1024];
                let read = stream.read(&mut input).unwrap();
                request.extend_from_slice(&input[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            request_sent.send(request).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst \r\n6\r\nsecond\r\n0\r\n\r\n",
                )
                .unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/catalog?available=true"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new().request(request).unwrap();
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).unwrap();
        assert_eq!(body, b"first second");

        let request = request_received
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        let request = std::str::from_utf8(&request).unwrap();
        assert!(request.starts_with("GET /catalog?available=true HTTP/1.1\r\n"));
        let request_lower = request.to_ascii_lowercase();
        assert!(request_lower.contains(&format!("host: {address}\r\n")));
        assert!(request_lower.contains("content-length: 0\r\n"));
        assert!(request_lower.contains("connection: close\r\n"));
        server.join().unwrap();
    }

    #[test]
    fn streams_exactly_the_declared_request_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap_or_default();
            request
        });

        // The reader holds more than the declared length; only 5 bytes may be sent.
        let request = Request::builder()
            .method("PUT")
            .uri(format!("http://{address}/object"))
            .body(std::io::Cursor::new(b"hello world".to_vec()))
            .unwrap();
        let error = Client::new()
            .request_streaming(request, 5, Some(Duration::from_millis(200)))
            .expect_err("the server never responds");
        assert!(error.is_timeout());

        let request = String::from_utf8(server.join().unwrap()).unwrap();
        assert!(request.starts_with("PUT /object HTTP/1.1\r\n"));
        assert!(request.to_ascii_lowercase().contains("content-length: 5\r\n"));
        assert!(request.ends_with("\r\n\r\nhello"));
    }

    #[test]
    fn short_streamed_request_body_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut sink = Vec::new();
            stream.read_to_end(&mut sink).unwrap_or_default();
        });

        let request = Request::builder()
            .method("PUT")
            .uri(format!("http://{address}/object"))
            .body(std::io::Cursor::new(b"abc".to_vec()))
            .unwrap();
        let error = Client::new()
            .request_streaming(request, 10, None)
            .expect_err("the reader is shorter than the declared length");
        assert_eq!(error.kind(), ErrorKind::SendRequest);
        server.join().unwrap();
    }

    #[test]
    fn zero_timeouts_are_rejected_before_io() {
        let error = match Client::builder().connect_timeout(Duration::ZERO) {
            Ok(_) => panic!("zero connect timeout was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::InvalidTimeout);

        let request = Request::get("http://127.0.0.1:1/").body(Vec::new()).unwrap();
        let error = match Client::new().request_with_timeout(request, Some(Duration::ZERO)) {
            Ok(_) => panic!("zero request timeout was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::InvalidTimeout);
    }

    #[test]
    fn classifies_response_header_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });

        let request = Request::builder()
            .uri(format!("http://{address}/slow"))
            .body(Vec::new())
            .unwrap();
        let error = match Client::new()
            .request_with_timeout(request, Some(Duration::from_millis(20)))
        {
            Err(error) => error,
            Ok(_) => panic!("a stalled response head must time out"),
        };
        assert_eq!(error.kind(), ErrorKind::Timeout);
        server.join().unwrap();
    }

    #[test]
    fn response_body_read_timeout_can_be_refreshed_after_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Drain the whole request head before responding. The client
            // writes the head with several small writes, so a single read
            // usually returns a prefix; responding and closing on a prefix
            // resets the connection while the client is still sending.
            let mut request = Vec::new();
            loop {
                let mut input = [0_u8; 1024];
                let read = stream.read(&mut input).unwrap();
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&input[..read]);
                if super::find_head_end(&request).is_some() {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx")
                .unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/timeout"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new()
            .request_with_timeout(request, Some(Duration::from_secs(1)))
            .unwrap();
        let mut byte = [0_u8; 1];
        response.body_mut().read_exact(&mut byte).unwrap();
        assert!(response.body().is_complete());
        server.join().unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_millis(900)))
            .expect("a completed body does not reconfigure its closed socket");
    }

    #[test]
    fn response_body_shutdown_closes_a_stalled_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request_head(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nx")
                .unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        let request = Request::builder()
            .uri(format!("http://{address}/stalled"))
            .body(Vec::new())
            .unwrap();
        let mut body = Client::new().request(request).unwrap().into_body();
        body.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        drop(body.shutdown_handle().unwrap());
        let mut byte = [0_u8; 1];
        body.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'x']);

        let shutdown = body.shutdown_handle().unwrap();
        std::thread::scope(|scope| {
            let (reading, wait_for_read) = mpsc::sync_channel(0);
            scope.spawn(move || {
                wait_for_read.recv().unwrap();
                shutdown.shutdown().unwrap();
            });
            reading.send(()).unwrap();
            assert_eq!(
                body.read_exact(&mut byte).unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        });
        server.join().unwrap();
    }

    #[test]
    fn buffered_body_timeout_refresh_applies_to_the_next_network_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait_for_release) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nx")
                .unwrap();
            stream.flush().unwrap();
            wait_for_release.recv().unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/timeout"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new().request(request).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();

        let (read_finished, read_result) = mpsc::channel();
        let mut body = response.into_body();
        let reader = std::thread::spawn(move || {
            let mut bytes = [0; 2];
            read_finished.send(body.read_exact(&mut bytes)).unwrap();
        });
        let result = read_result.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        server.join().unwrap();
        reader.join().unwrap();

        let error = result
            .expect("the configured body timeout should end the network read")
            .expect_err("the server withheld the second body byte");
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
    }

    fn read_request_head(stream: &mut impl Read) {
        let mut request = Vec::new();
        loop {
            let mut input = [0_u8; 1024];
            let read = stream.read(&mut input).unwrap();
            assert_ne!(read, 0, "client closed before the request head");
            request.extend_from_slice(&input[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
    }

    fn chunked_response_head() -> &'static [u8] {
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
    }

    fn is_read_timeout(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    }

    #[test]
    fn chunked_read_retries_after_a_timeout_between_chunks() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait_for_release) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request_head(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nfirst\r\n")
                .unwrap();
            stream.flush().unwrap();
            wait_for_release.recv().unwrap();
            stream.write_all(b"6\r\nsecond\r\n0\r\n\r\n").unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/chunks"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new().request(request).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let mut first = [0_u8; 5];
        response.body_mut().read_exact(&mut first).unwrap();
        assert_eq!(&first, b"first");

        let error = response
            .body_mut()
            .read(&mut [0_u8; 1])
            .expect_err("the next chunk is withheld");
        assert!(is_read_timeout(&error), "{error}");

        release.send(()).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut rest = Vec::new();
        response.body_mut().read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"second");
        assert!(response.body().is_complete());
        server.join().unwrap();
    }

    #[test]
    fn chunked_read_retries_after_a_timeout_on_the_first_separator_byte() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait_for_release) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request_head(&mut stream);
            stream.write_all(chunked_response_head()).unwrap();
            stream.write_all(b"5\r\nfirst\r").unwrap();
            stream.flush().unwrap();
            wait_for_release.recv().unwrap();
            stream.write_all(b"\n6\r\nsecond\r\n0\r\n\r\n").unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/chunks"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new().request(request).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let mut first = [0_u8; 5];
        response.body_mut().read_exact(&mut first).unwrap();
        assert_eq!(&first, b"first");

        let error = response
            .body_mut()
            .read(&mut [0_u8; 1])
            .expect_err("the separator is only half delivered");
        assert!(is_read_timeout(&error), "{error}");

        release.send(()).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut rest = Vec::new();
        response.body_mut().read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"second");
        assert!(response.body().is_complete());
        server.join().unwrap();
    }

    #[test]
    fn chunked_read_retries_trailers_and_keeps_their_size_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait_for_release) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request_head(&mut stream);
            let value = vec![b'a'; 7000];
            stream.write_all(chunked_response_head()).unwrap();
            stream.write_all(b"1\r\nx\r\n0\r\n").unwrap();
            for _ in 0..5 {
                stream.write_all(b"X: ").unwrap();
                stream.write_all(&value).unwrap();
                stream.write_all(b"\r\n").unwrap();
            }
            stream.flush().unwrap();
            wait_for_release.recv().unwrap();
            for _ in 0..5 {
                stream.write_all(b"Y: ").unwrap();
                stream.write_all(&value).unwrap();
                stream.write_all(b"\r\n").unwrap();
            }
            stream.write_all(b"\r\n").unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/chunks"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new().request(request).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let mut byte = [0_u8; 1];
        response.body_mut().read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");

        let error = response
            .body_mut()
            .read(&mut [0_u8; 1])
            .expect_err("trailers are incomplete");
        assert!(is_read_timeout(&error), "{error}");

        release.send(()).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let error = response
            .body_mut()
            .read_to_end(&mut Vec::new())
            .expect_err("trailer bytes from both attempts count toward the limit");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "HTTP response trailers exceed the configured limit"
        );
        server.join().unwrap();
    }

    #[test]
    fn dispatch_timeout_does_not_carry_into_body_streaming() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, wait_for_release) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nx")
                .unwrap();
            stream.flush().unwrap();
            wait_for_release.recv().unwrap();
            stream
                .write_all(b"y")
                .expect("the server should deliver the final body byte");
        });

        let request = Request::builder()
            .uri(format!("http://{address}/timeout"))
            .body(Vec::new())
            .unwrap();
        let response = Client::new()
            .request_with_timeout(request, Some(Duration::from_millis(60)))
            .unwrap();
        let (read_finished, read_result) = mpsc::channel();
        let mut body = response.into_body();
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            read_finished
                .send(body.read_to_end(&mut bytes).map(|_| bytes))
                .unwrap();
        });

        let premature_result = read_result.recv_timeout(Duration::from_millis(180));
        release.send(()).unwrap();
        server.join().unwrap();
        reader.join().unwrap();

        assert!(
            matches!(premature_result, Err(mpsc::RecvTimeoutError::Timeout)),
            "the dispatch deadline must stop when final response headers arrive"
        );
        assert_eq!(read_result.recv().unwrap().unwrap(), b"xy");
    }

    #[test]
    fn request_write_and_final_headers_share_one_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (first_byte_sent, first_byte_received) = mpsc::channel();
        let (stop, wait_for_stop) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let head_end = loop {
                let mut input = [0_u8; 1024];
                let read = stream.read(&mut input).unwrap();
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&input[..read]);
                if let Some(end) = super::find_head_end(&request) {
                    if request.len() > end + 4 {
                        break end;
                    }
                }
            };
            first_byte_sent.send(()).unwrap();
            while request.len() < head_end + 6 {
                let mut input = [0_u8; 1024];
                let read = stream.read(&mut input).unwrap();
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&input[..read]);
            }
            match wait_for_stop.recv_timeout(Duration::from_millis(150)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        });

        let (release_body, wait_to_release_body) = mpsc::channel();
        let request = Request::builder()
            .method("POST")
            .uri(format!("http://{address}/shared-deadline"))
            .body(ReleasedBody {
                release: wait_to_release_body,
                sent_first: false,
                sent_second: false,
            })
            .unwrap();
        let (request_finished, request_result) = mpsc::channel();
        let client = Client::new();
        let request_task = std::thread::spawn(move || {
            request_finished
                .send(client.request_streaming(
                    request,
                    2,
                    Some(Duration::from_millis(250)),
                ))
                .unwrap();
        });

        let first_byte = first_byte_received.recv_timeout(Duration::from_secs(1));
        let (timer_sender, timer) = mpsc::channel::<()>();
        let timer_elapsed = matches!(
            timer.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(timer_sender);
        release_body.send(()).unwrap();

        let result = request_result.recv_timeout(Duration::from_secs(1));
        let _ = stop.send(());
        server.join().unwrap();
        request_task.join().unwrap();
        assert!(first_byte.is_ok(), "server should receive the first body byte");
        assert!(timer_elapsed, "body release should follow the controlled delay");
        let result = result.expect("the request should stop at its shared write/header deadline");
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("header time must come from the same budget as request writing"),
        };
        assert_eq!(error.kind(), ErrorKind::Timeout);
    }

    #[test]
    fn request_timeout_is_shared_across_interim_and_final_header_reads() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, wait_for_stop) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            stream.flush().unwrap();
            for fragment in [
                b"HTTP/1.1 200 OK\r\n".as_slice(),
                b"X-Last: value\r\n",
                b"Content-Length: 0\r\n\r\n",
            ] {
                match wait_for_stop.recv_timeout(Duration::from_millis(140)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if stream.write_all(fragment).is_err() {
                    return;
                }
                let _ = stream.flush();
            }
        });

        let request = Request::builder()
            .uri(format!("http://{address}/slow-head"))
            .body(Vec::new())
            .unwrap();
        let result = Client::new().request_with_timeout(
            request,
            Some(Duration::from_millis(250)),
        );
        let _ = stop.send(());
        server.join().unwrap();

        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("slow fragments must share one response-header deadline"),
        };
        assert_eq!(error.kind(), ErrorKind::Timeout);
    }

    #[test]
    fn successful_connect_is_unsupported_but_rejected_connect_is_framed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for response in [
                b"HTTP/1.1 200 Connection Established\r\nContent-Length: 1\r\n\r\nt".as_slice(),
                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 6\r\n\r\ndenied",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                // Drain the whole request head before responding. The client
                // writes the head with several small writes, so a single read
                // usually returns a prefix; responding and closing on a prefix
                // resets the connection while the client is still sending.
                let mut request = Vec::new();
                loop {
                    let mut input = [0_u8; 1024];
                    let read = stream.read(&mut input).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&input[..read]);
                    if super::find_head_end(&request).is_some() {
                        break;
                    }
                }
                stream.write_all(response).unwrap();
            }
        });

        let client = Client::new();
        let success = Request::builder()
            .method("CONNECT")
            .uri(format!("http://{address}/"))
            .body(Vec::new())
            .unwrap();
        let error = match client.request(success) {
            Err(error) => error,
            Ok(_) => panic!("successful CONNECT requires a bidirectional tunnel API"),
        };
        assert_eq!(error.kind(), ErrorKind::UnsupportedUpgrade);

        let rejected = Request::builder()
            .method("CONNECT")
            .uri(format!("http://{address}/"))
            .body(Vec::new())
            .unwrap();
        let mut response = client
            .request(rejected)
            .expect("a rejected CONNECT response uses ordinary HTTP framing");
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).unwrap();
        assert_eq!(response.status(), http::StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        assert_eq!(body, b"denied");
        server.join().unwrap();
    }

    #[test]
    fn close_delimited_body_reports_completion_after_real_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            loop {
                let mut input = [0_u8; 1024];
                let read = stream.read(&mut input).unwrap();
                request.extend_from_slice(&input[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nclose-delimited").unwrap();
        });

        let request = Request::builder()
            .uri(format!("http://{address}/eof"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new().request(request).unwrap();
        let mut empty = [];
        assert_eq!(response.body_mut().read(&mut empty).unwrap(), 0);
        assert!(!response.body().is_complete());

        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).unwrap();
        assert_eq!(body, b"close-delimited");
        assert!(response.body().is_complete());
        server.join().unwrap();
    }

    #[derive(Default)]
    struct RecordedWrites(Vec<Vec<u8>>);

    impl Write for RecordedWrites {
        fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
            self.0.push(input.to_vec());
            Ok(input.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn stats_post(body: &[u8]) -> http::request::Parts {
        Request::builder()
            .method("POST")
            .uri("/ingest")
            .header("host", "stats.example")
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .header("user-agent", "stats-agent")
            .header("accept", "application/json")
            .header("content-length", body.len().to_string())
            .body(())
            .unwrap()
            .into_parts()
            .0
    }

    #[test]
    fn small_fixed_length_request_is_one_write() {
        let body = [b'x'; 266];
        let mut writes = RecordedWrites::default();
        super::write_request(
            &mut writes,
            &mut stats_post(&body),
            266,
            &body,
            std::io::empty(),
            true,
        )
        .unwrap();

        assert_eq!(writes.0.len(), 1, "head and body share one write");
        let sent = &writes.0[0];
        assert!(sent.starts_with(b"POST /ingest HTTP/1.1\r\n"));
        assert!(sent.ends_with(&body));
        let head_end = super::find_head_end(sent).unwrap();
        assert_eq!(sent.len(), head_end + 4 + 266);
        assert!(std::str::from_utf8(&sent[..head_end])
            .unwrap()
            .to_ascii_lowercase()
            .contains("connection: close"));
    }

    #[test]
    fn large_fixed_length_body_follows_its_head_in_one_more_write() {
        let body = vec![b'y'; super::MAX_COALESCED_REQUEST_BYTES];
        let mut writes = RecordedWrites::default();
        super::write_request(
            &mut writes,
            &mut stats_post(&body),
            body.len() as u64,
            &body,
            std::io::empty(),
            true,
        )
        .unwrap();

        assert_eq!(writes.0.len(), 2);
        assert!(writes.0[0].ends_with(b"\r\n\r\n"));
        assert_eq!(writes.0[1], body);
    }

    #[test]
    fn streamed_body_is_not_read_before_its_head_is_written() {
        let mut writes = RecordedWrites::default();
        super::write_request(
            &mut writes,
            &mut stats_post(b"hello"),
            5,
            &[],
            std::io::Cursor::new(b"hello".to_vec()),
            true,
        )
        .unwrap();

        assert_eq!(writes.0.len(), 2);
        assert!(writes.0[0].ends_with(b"\r\n\r\n"));
        assert_eq!(writes.0[1], b"hello");
    }

    #[test]
    fn loopback_server_receives_a_small_post_in_one_read() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = [0_u8; 4096];
            let read = stream.read(&mut input).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            input[..read].to_vec()
        });

        let body = vec![b'z'; 266];
        let request = Request::builder()
            .method("POST")
            .uri(format!("http://{address}/ingest"))
            .header("content-type", "application/json")
            .header("authorization", "Bearer token")
            .header("user-agent", "stats-agent")
            .header("accept", "application/json")
            .body(body.clone())
            .unwrap();
        Client::new()
            .request_with_timeout(request, Some(Duration::from_secs(5)))
            .unwrap();

        let first_read = server.join().unwrap();
        assert!(first_read.ends_with(&body), "the first read holds the whole request");
    }

    /// Joins the one-shot loopback server thread on drop so a failing assertion does not leave
    /// it blocked in `accept`.
    struct ServerThread(Option<std::thread::JoinHandle<()>>);

    impl Drop for ServerThread {
        fn drop(&mut self) {
            if let Some(handle) = self.0.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn lf_only_head_and_folded_header_are_accepted() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let _server = ServerThread(Some(std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = [0_u8; 4096];
            let _ = stream.read(&mut input).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\nWWW-Authenticate: Basic realm=\"git\"\nWWW-Authenticate: Digest\n\trealm=\"git\",\n nonce=\"abc\"\nContent-Length: 2\n\nno",
                )
                .unwrap();
        })));

        let request = Request::builder()
            .uri(format!("http://{address}/repo/info/refs"))
            .body(Vec::new())
            .unwrap();
        let mut response = Client::new()
            .request_with_timeout(request, Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
        let challenges: Vec<String> = response
            .headers()
            .get_all("www-authenticate")
            .iter()
            .map(|value| value.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            challenges,
            vec![
                "Basic realm=\"git\"".to_owned(),
                "Digest realm=\"git\", nonce=\"abc\"".to_owned(),
            ]
        );
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).unwrap();
        assert_eq!(body, b"no");
    }

    #[test]
    fn crlf_terminator_wins_over_an_lf_body_first_byte() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n\nabc";
        let end = super::find_head_end_delimited(head).expect("terminator");
        assert_eq!(end.delimiter, 4);
        assert_eq!(&head[end.end + end.delimiter..], b"\nabc");

        let lf_head = b"HTTP/1.1 200 OK\nContent-Length: 4\n\n\nabc";
        let end = super::find_head_end_delimited(lf_head).expect("terminator");
        assert_eq!(end.delimiter, 2);
        assert_eq!(&lf_head[end.end + end.delimiter..], b"\nabc");
    }

    #[test]
    fn mixed_line_endings_terminate_the_head() {
        for (head, expected_status, expected_body) in [
            (
                b"HTTP/1.1 200 OK\nContent-Length: 4\n\r\nrest".as_slice(),
                http::StatusCode::OK,
                b"rest".as_slice(),
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\nrest".as_slice(),
                http::StatusCode::OK,
                b"rest".as_slice(),
            ),
        ] {
            let end = super::find_head_end_delimited(head).expect("mixed terminator");
            let parsed = super::parse_response_head(&head[..end.end]).expect("mixed head parses");
            assert_eq!(parsed.status, expected_status);
            assert_eq!(&head[end.end + end.delimiter..], expected_body);
        }
    }

    #[test]
    fn folded_header_lines_unfold_into_one_value() {
        let super::ParsedHead {
            status, headers, ..
        } = super::parse_response_head(
            b"HTTP/1.1 200 OK\nWWW-Authenticate: Digest\n realm=\"git\",\n\tnonce=\"abc\"\nX-Empty: value\n   ",
        )
        .expect("folded head parses");
        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(headers.get_all("www-authenticate").iter().count(), 1);
        assert_eq!(
            headers["www-authenticate"],
            "Digest realm=\"git\", nonce=\"abc\""
        );
        assert_eq!(headers["x-empty"], "value");
    }

    #[test]
    fn malformed_head_lines_stay_rejected() {
        let orphan =
            super::parse_response_head(b"HTTP/1.1 200 OK\n\torphaned: value").expect_err("a fold without a header");
        assert_eq!(orphan.kind(), ErrorKind::Response);
        let stray = super::parse_response_head(b"HTTP/1.1 200 OK\r\nHeader: a\rb")
            .expect_err("a bare carriage return inside a line");
        assert_eq!(stray.kind(), ErrorKind::Response);
    }

    const OK_TWO_BYTES: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    struct Plan {
        responses: Vec<&'static [u8]>,
        close_after: bool,
    }

    fn plan(responses: &[&'static [u8]], close_after: bool) -> Plan {
        Plan {
            responses: responses.to_vec(),
            close_after,
        }
    }

    fn accept_within(listener: &TcpListener) -> Option<TcpStream> {
        let give_up = Instant::now() + Duration::from_secs(5);
        while Instant::now() < give_up {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return Some(stream);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        None
    }

    fn read_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut request = Vec::new();
        loop {
            if let Some(end) = super::find_head_end(&request) {
                let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                if request.len() >= end + 4 + length {
                    return Some(request);
                }
            }
            let mut input = [0_u8; 1024];
            let read = stream.read(&mut input).unwrap_or(0);
            if read == 0 {
                return None;
            }
            request.extend_from_slice(&input[..read]);
        }
    }

    type Served = std::thread::JoinHandle<(Vec<Vec<u8>>, TcpListener)>;

    fn serve(listener: TcpListener, plans: Vec<Plan>, closed: mpsc::Sender<()>) -> Served {
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            let mut held = Vec::new();
            for plan in plans {
                let mut stream = accept_within(&listener).expect("the client opened the planned connection");
                for response in plan.responses {
                    requests.push(read_request(&mut stream).expect("the client sent the planned request"));
                    stream.write_all(response).unwrap();
                }
                if plan.close_after {
                    drop(stream);
                    let _ = closed.send(());
                } else {
                    held.push(stream);
                }
            }
            (requests, listener)
        })
    }

    fn assert_no_further_connection(listener: &TcpListener) {
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the client opened a connection the plan did not expect"
        );
    }

    fn post(
        client: &Client,
        address: std::net::SocketAddr,
        replayable: bool,
    ) -> Result<Vec<u8>, super::Error> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(format!("http://{address}/ingest"));
        if replayable {
            builder = builder.extension(super::Replayable);
        }
        let request = builder.body(b"ping".to_vec()).unwrap();
        let mut response = client.request_with_timeout(request, Some(Duration::from_secs(5)))?;
        let mut body = Vec::new();
        response
            .body_mut()
            .read_to_end(&mut body)
            .map_err(|error| super::Error::from_io(ErrorKind::Response, error))?;
        Ok(body)
    }

    fn keep_alive_client(max_idle: Duration) -> Client {
        Client::builder().keep_alive(max_idle).unwrap().build()
    }

    #[test]
    fn keep_alive_serves_sequential_requests_on_one_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, _) = mpsc::channel();
        let server = serve(
            listener,
            vec![plan(
                &[
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfirst",
                    b"HTTP/1.1 204 No Content\r\n\r\n",
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nsecond\r\n0\r\n\r\n",
                ],
                false,
            )],
            closed,
        );

        let client = keep_alive_client(Duration::from_secs(60));
        assert_eq!(post(&client, address, false).unwrap(), b"first");
        assert_eq!(post(&client, address, false).unwrap(), b"");
        assert_eq!(post(&client, address, false).unwrap(), b"second");

        let (requests, listener) = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests {
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(!request.contains("connection:"), "{request}");
        }
        assert_no_further_connection(&listener);
    }

    #[test]
    fn default_client_sends_connection_close_and_opens_a_connection_per_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, _) = mpsc::channel();
        let server = serve(
            listener,
            vec![plan(&[OK_TWO_BYTES], false), plan(&[OK_TWO_BYTES], false)],
            closed,
        );

        let client = Client::new();
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        assert_eq!(post(&client, address, false).unwrap(), b"ok");

        let (requests, listener) = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests {
            let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
            assert!(request.contains("connection: close\r\n"), "{request}");
        }
        assert_no_further_connection(&listener);
    }

    #[test]
    fn replayable_request_is_retried_after_the_server_closes_between_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, server_closed) = mpsc::channel();
        let server = serve(
            listener,
            vec![plan(&[OK_TWO_BYTES], true), plan(&[OK_TWO_BYTES], false)],
            closed,
        );

        let client = keep_alive_client(Duration::from_secs(60));
        assert_eq!(post(&client, address, true).unwrap(), b"ok");
        server_closed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(post(&client, address, true).unwrap(), b"ok");

        let (requests, listener) = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].ends_with(b"ping"), "the retry carries the whole body");
        assert_no_further_connection(&listener);
    }

    #[test]
    fn non_replayable_request_fails_after_the_server_closes_between_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, server_closed) = mpsc::channel();
        let server = serve(
            listener,
            vec![plan(&[OK_TWO_BYTES], true), plan(&[OK_TWO_BYTES], false)],
            closed,
        );

        let client = keep_alive_client(Duration::from_secs(60));
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        server_closed.recv_timeout(Duration::from_secs(5)).unwrap();
        let error = post(&client, address, false).expect_err("the stale connection is not retried");
        assert!(matches!(
            error.kind(),
            ErrorKind::SendRequest | ErrorKind::Response
        ));
        assert_eq!(
            post(&client, address, false).unwrap(),
            b"ok",
            "the failed connection was dropped, so the next request dials again"
        );

        let (requests, listener) = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert_no_further_connection(&listener);
    }

    #[test]
    fn idle_bound_expiry_drops_the_connection() {
        let error = match Client::builder().keep_alive(Duration::ZERO) {
            Ok(_) => panic!("zero idle bound was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::InvalidTimeout);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, _) = mpsc::channel();
        let server = serve(
            listener,
            vec![plan(&[OK_TWO_BYTES], false), plan(&[OK_TWO_BYTES], false)],
            closed,
        );

        let client = keep_alive_client(Duration::from_millis(100));
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(post(&client, address, false).unwrap(), b"ok");

        let (requests, listener) = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert_no_further_connection(&listener);
    }

    #[test]
    fn keep_alive_drops_connections_that_cannot_be_reused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, _) = mpsc::channel();
        let server = serve(
            listener,
            vec![
                plan(
                    &[b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"],
                    false,
                ),
                plan(&[b"HTTP/1.1 200 OK\r\n\r\nok"], true),
                plan(&[OK_TWO_BYTES], false),
                plan(&[b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok"], false),
                plan(&[OK_TWO_BYTES, OK_TWO_BYTES], false),
            ],
            closed,
        );

        let client = keep_alive_client(Duration::from_secs(60));
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        let request = Request::builder()
            .method("POST")
            .uri(format!("http://{address}/ingest"))
            .body(b"ping".to_vec())
            .unwrap();
        drop(
            client
                .request_with_timeout(request, Some(Duration::from_secs(5)))
                .unwrap(),
        );
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        assert_eq!(post(&client, address, false).unwrap(), b"ok");
        assert_eq!(post(&client, address, false).unwrap(), b"ok");

        let (requests, listener) = server.join().unwrap();
        assert_eq!(requests.len(), 6);
        assert_no_further_connection(&listener);
    }

    #[test]
    fn caller_supplied_connection_close_is_not_reused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (closed, _) = mpsc::channel();
        let server = serve(
            listener,
            vec![plan(&[OK_TWO_BYTES], false), plan(&[OK_TWO_BYTES], false)],
            closed,
        );

        let client = keep_alive_client(Duration::from_secs(60));
        for _ in 0..2 {
            let request = Request::builder()
                .uri(format!("http://{address}/ingest"))
                .header("Connection", "Close")
                .body(Vec::new())
                .unwrap();
            let mut response = client
                .request_with_timeout(request, Some(Duration::from_secs(5)))
                .unwrap();
            response.body_mut().read_to_end(&mut Vec::new()).unwrap();
        }

        let (_, listener) = server.join().unwrap();
        assert_no_further_connection(&listener);
    }

    #[test]
    fn streaming_post_body_can_refresh_its_idle_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (first_sent, first_received) = mpsc::channel();
        let (release, wait_for_release) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nfirst ",
                )
                .unwrap();
            stream.flush().unwrap();
            first_sent.send(()).unwrap();
            wait_for_release.recv().unwrap();
            stream.write_all(b"second").unwrap();
        });

        let request = Request::builder()
            .method("POST")
            .uri(format!("http://{address}/stream"))
            .header("content-type", "application/json")
            .body(b"{}".to_vec())
            .unwrap();
        let mut response = Client::new()
            .request_with_timeout(request, Some(Duration::from_secs(5)))
            .unwrap();
        first_received.recv_timeout(Duration::from_secs(1)).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::new(4, 999_000_000)))
            .expect("the streaming body accepts its first idle timeout");
        let mut first = [0_u8; 6];
        response.body_mut().read_exact(&mut first).unwrap();
        response
            .body_mut()
            .set_read_timeout(Some(Duration::new(4, 998_000_000)))
            .expect("the streaming body can refresh its idle timeout");
        release.send(()).unwrap();
        server.join().unwrap();
    }
}
