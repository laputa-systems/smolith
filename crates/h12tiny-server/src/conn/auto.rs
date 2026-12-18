//! HTTP/1.1 server connection builder.
//!
//! Hyper owns all HTTP/1 framing and dispatch. This module adds the connection
//! setup deadline and, for TLS streams, ALPN dispatch. HTTP/2 is not served:
//! a client that negotiates `h2` is refused with an unsupported error.

use h12tiny_core::runtime::AsyncIoTimer;
use hyper::rt::{Read, ReadBufCursor, Timer, Write};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::task::{Context, Poll};
use std::time::Duration;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

/// I/O accepted by the connection driver.
///
/// Upgrade-enabled drivers require a sendable stream because Hyper moves
/// the raw upgraded stream into the application-owned upgrade future.  The
/// non-upgrade build keeps the historical `Read + Write + Unpin` contract.
#[cfg(feature = "upgrade")]
pub trait ConnectionIo: Read + Write + Unpin + Send {}

#[cfg(feature = "upgrade")]
impl<T: Read + Write + Unpin + Send> ConnectionIo for T {}

#[cfg(not(feature = "upgrade"))]
pub trait ConnectionIo: Read + Write + Unpin {}

#[cfg(not(feature = "upgrade"))]
impl<T: Read + Write + Unpin> ConnectionIo for T {}

/// TLS transport accepted by [`Builder::serve_tls_connection`].
///
/// The upgrade build requires a sendable TLS stream for the same reason as
/// [`ConnectionIo`]; non-upgrade builds preserve the original async-I/O
/// bounds.
#[cfg(feature = "upgrade")]
pub trait TlsIo: futures_io::AsyncRead + futures_io::AsyncWrite + Unpin + Send {}

#[cfg(feature = "upgrade")]
impl<T: futures_io::AsyncRead + futures_io::AsyncWrite + Unpin + Send> TlsIo for T {}

#[cfg(not(feature = "upgrade"))]
pub trait TlsIo: futures_io::AsyncRead + futures_io::AsyncWrite + Unpin {}

#[cfg(not(feature = "upgrade"))]
impl<T: futures_io::AsyncRead + futures_io::AsyncWrite + Unpin> TlsIo for T {}

struct Opened<T> {
    inner: T,
    opened: Option<Arc<AtomicBool>>,
}

impl<T> Read for Opened<T>
where
    T: Read + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let (Some(opened), Poll::Ready(Ok(()))) = (&self.opened, &result) {
            opened.store(true, Ordering::Relaxed);
        }
        result
    }
}

impl<T> Write for Opened<T>
where
    T: Write + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// HTTP/1.1 server connection builder.
///
/// The executor argument is not used: HTTP/1 connections spawn no tasks. It
/// keeps existing `Builder::new(executor)` callers compiling.
#[derive(Clone, Debug)]
pub struct Builder<E> {
    http1: hyper::server::conn::http1::Builder,
    setup_timeout: Option<Duration>,
    _executor: E,
}

impl<E: Default> Default for Builder<E> {
    fn default() -> Self {
        Self::new(E::default())
    }
}

impl<E> Builder<E> {
    /// Creates a server connection builder.
    pub fn new(executor: E) -> Self {
        Self {
            http1: hyper::server::conn::http1::Builder::new(),
            setup_timeout: None,
            _executor: executor,
        }
    }

    pub(crate) fn set_setup_timeout(&mut self, timeout: Option<Duration>) {
        self.setup_timeout = timeout;
    }

    /// Returns a mutable view of the HTTP/1 configuration.
    pub fn http1(&mut self) -> Http1Builder<'_, E> {
        Http1Builder { inner: self }
    }

    /// Restricts this builder to HTTP/1.1, which is the only protocol served.
    pub fn http1_only(self) -> Self {
        self
    }

    /// Binds one accepted IO stream to a Hyper service.
    ///
    /// When a setup timeout is configured, the connection fails with
    /// `io::ErrorKind::TimedOut` if the peer sends no byte before it expires.
    /// The deadline does not limit an established request or response.
    pub fn serve_connection<I, S, B>(&self, io: I, service: S) -> Connection<I, S>
    where
        S: hyper::service::Service<
            http::Request<hyper::body::Incoming>,
            Response = http::Response<B>,
        >,
        S::Future: 'static,
        S::Error: Into<Error>,
        B: http_body::Body + 'static,
        B::Error: Into<Error>,
        I: ConnectionIo + 'static,
    {
        self.start(io, service, self.setup_timeout)
    }

    fn start<I, S, B>(&self, io: I, service: S, setup_timeout: Option<Duration>) -> Connection<I, S>
    where
        S: hyper::service::Service<
            http::Request<hyper::body::Incoming>,
            Response = http::Response<B>,
        >,
        S::Future: 'static,
        S::Error: Into<Error>,
        B: http_body::Body + 'static,
        B::Error: Into<Error>,
        I: ConnectionIo + 'static,
    {
        let setup = setup_timeout.map(|timeout| Setup {
            deadline: AsyncIoTimer.sleep(timeout),
            opened: Arc::new(AtomicBool::new(false)),
        });
        let io = Opened {
            inner: io,
            opened: setup.as_ref().map(|setup| setup.opened.clone()),
        };
        #[cfg(feature = "upgrade")]
        let conn = self.http1.serve_connection(io, service).with_upgrades();
        #[cfg(not(feature = "upgrade"))]
        let conn = self.http1.serve_connection(io, service);
        Connection { conn, setup }
    }

    /// Binds an already-handshaken TLS stream using its negotiated ALPN
    /// protocol. No ALPN or `http/1.1` serves HTTP/1.1. `h2` returns an
    /// unsupported error; unknown ALPN values return an invalid-data error.
    ///
    /// The caller owns TLS acceptance (for example, by passing an
    /// `async_net::TcpStream` to `TlsAcceptor::accept`). This method applies
    /// [`h12tiny_core::io::FuturesIo`] after the handshake, preserving the low-level,
    /// runtime-neutral server surface while making ALPN dispatch explicit.
    #[cfg(feature = "tls")]
    pub fn serve_tls_connection<I, S, B>(
        &self,
        io: futures_rustls::server::TlsStream<I>,
        service: S,
    ) -> Result<
        Connection<h12tiny_core::io::FuturesIo<futures_rustls::server::TlsStream<I>>, S>,
    >
    where
        S: hyper::service::Service<
            http::Request<hyper::body::Incoming>,
            Response = http::Response<B>,
        >,
        S::Future: 'static,
        S::Error: Into<Error>,
        B: http_body::Body + 'static,
        B::Error: Into<Error>,
        I: TlsIo + 'static,
    {
        match io.get_ref().1.alpn_protocol() {
            Some(b"http/1.1") | None => {
                Ok(self.start(h12tiny_core::io::FuturesIo::new(io), service, None))
            }
            Some(b"h2") => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "HTTP/2 is not supported",
            )
            .into()),
            Some(other) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected TLS ALPN protocol {other:?}"),
            )
            .into()),
        }
    }
}

struct Setup {
    deadline: Pin<Box<dyn hyper::rt::Sleep>>,
    opened: Arc<AtomicBool>,
}

#[cfg(not(feature = "upgrade"))]
type Http1Connection<I, S> = hyper::server::conn::http1::Connection<Opened<I>, S>;

#[cfg(feature = "upgrade")]
type Http1Connection<I, S> = hyper::server::conn::http1::UpgradeableConnection<Opened<I>, S>;

pin_project_lite::pin_project! {
    /// Future returned by [`Builder::serve_connection`].
    #[must_use = "futures do nothing unless polled"]
    pub struct Connection<I, S>
    where
        S: hyper::service::HttpService<hyper::body::Incoming>,
    {
        #[pin]
        conn: Http1Connection<I, S>,
        setup: Option<Setup>,
    }
}

impl<I, S, B> Connection<I, S>
where
    S: hyper::service::HttpService<hyper::body::Incoming, ResBody = B>,
    S::Error: Into<Error>,
    I: ConnectionIo,
    B: http_body::Body + 'static,
    B::Error: Into<Error>,
{
    /// Requests the connection to stop gracefully.  The returned future must
    /// continue to be polled for the shutdown to complete.
    pub fn graceful_shutdown(self: Pin<&mut Self>) {
        self.project().conn.graceful_shutdown();
    }
}

impl<I, S, B> Future for Connection<I, S>
where
    S: hyper::service::Service<http::Request<hyper::body::Incoming>, Response = http::Response<B>>,
    S::Future: 'static,
    S::Error: Into<Error>,
    B: http_body::Body + 'static,
    B::Error: Into<Error>,
    I: ConnectionIo + 'static,
{
    type Output = Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.conn.poll(cx) {
            Poll::Ready(result) => Poll::Ready(result.map_err(Into::into)),
            Poll::Pending => {
                if let Some(setup) = this.setup.as_mut() {
                    if setup.opened.load(Ordering::Relaxed) {
                        *this.setup = None;
                    } else if setup.deadline.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "connection setup deadline expired",
                        )
                        .into()));
                    }
                }
                Poll::Pending
            }
        }
    }
}

pub struct Http1Builder<'a, E> {
    inner: &'a mut Builder<E>,
}
impl<E> Http1Builder<'_, E> {
    /// Enables or disables HTTP/1 keep-alive.
    pub fn keep_alive(&mut self, enabled: bool) -> &mut Self {
        self.inner.http1.keep_alive(enabled);
        self
    }

    /// Enables HTTP/1 half-close handling.
    pub fn half_close(&mut self, enabled: bool) -> &mut Self {
        self.inner.http1.half_close(enabled);
        self
    }

    /// Writes HTTP/1 response header names in title case when enabled.
    pub fn title_case_headers(&mut self, enabled: bool) -> &mut Self {
        self.inner.http1.title_case_headers(enabled);
        self
    }

    /// Preserves original HTTP/1 header casing when enabled.
    pub fn preserve_header_case(&mut self, enabled: bool) -> &mut Self {
        self.inner.http1.preserve_header_case(enabled);
        self
    }

    /// Sets the maximum HTTP/1 connection buffer size.
    pub fn max_buf_size(&mut self, max: usize) -> &mut Self {
        self.inner.http1.max_buf_size(max);
        self
    }

    /// Sets how long a client may take to send complete HTTP/1 request headers.
    ///
    /// Requires a Hyper timer; [`crate::lifecycle::Serve::production`] installs
    /// one. `None` disables the timeout.
    pub fn header_read_timeout(&mut self, timeout: impl Into<Option<Duration>>) -> &mut Self {
        self.inner.http1.header_read_timeout(timeout);
        self
    }

    /// Controls automatic `Date` response headers.
    pub fn auto_date_header(&mut self, enabled: bool) -> &mut Self {
        self.inner.http1.auto_date_header(enabled);
        self
    }

    /// Configures the Hyper timer used by HTTP/1 header timeouts.
    pub fn timer<M>(&mut self, timer: M) -> &mut Self
    where
        M: hyper::rt::Timer + Send + Sync + 'static,
    {
        self.inner.http1.timer(timer);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::Opened;
    use bytes::Bytes;
    use hyper::rt::{Read, ReadBufCursor, Write};
    use std::collections::VecDeque;
    use std::io;
    use std::pin::Pin;
    use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    #[derive(Debug)]
    struct Chunks {
        chunks: VecDeque<Vec<u8>>,
        writes: Vec<u8>,
        pending_on_empty: bool,
    }

    impl Chunks {
        fn new(chunks: impl IntoIterator<Item = &'static [u8]>) -> Self {
            Self {
                chunks: chunks.into_iter().map(|chunk| chunk.to_vec()).collect(),
                writes: Vec::new(),
                pending_on_empty: false,
            }
        }
    }

    impl Read for Chunks {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            mut buf: ReadBufCursor<'_>,
        ) -> Poll<io::Result<()>> {
            let Some(chunk) = self.chunks.pop_front() else {
                if self.pending_on_empty {
                    return Poll::Pending;
                }
                return Poll::Ready(Ok(()));
            };
            let len = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..len]);
            if len < chunk.len() {
                self.chunks.push_front(chunk[len..].to_vec());
            }
            Poll::Ready(Ok(()))
        }
    }

    impl Write for Chunks {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_once<F: std::future::Future>(future: &mut Pin<&mut F>) -> Poll<F::Output> {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        future.as_mut().poll(&mut cx)
    }

    #[test]
    fn setup_deadline_covers_silent_connections_only() {
        use std::future::Future;

        struct Deadline(Arc<AtomicBool>);
        impl Future for Deadline {
            type Output = ();
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                if self.0.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }
        impl hyper::rt::Sleep for Deadline {}

        struct EmptyBody;
        impl http_body::Body for EmptyBody {
            type Data = Bytes;
            type Error = io::Error;
            fn poll_frame(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<http_body::Frame<Bytes>, io::Error>>> {
                Poll::Ready(None)
            }
        }

        for prefix in [
            b"".as_slice(),
            b"GE".as_slice(),
            b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".as_slice(),
        ] {
            let mut io = Chunks::new([prefix].into_iter().filter(|chunk| !chunk.is_empty()));
            io.pending_on_empty = true;
            let service = hyper::service::service_fn(|_| {
                std::future::pending::<Result<http::Response<EmptyBody>, io::Error>>()
            });
            let mut builder = super::Builder::new(());
            builder.set_setup_timeout(Some(Duration::from_secs(3600)));
            let mut connection = builder.serve_connection(io, service);
            let expired = Arc::new(AtomicBool::new(false));
            connection
                .setup
                .as_mut()
                .expect("setup deadline armed")
                .deadline = Box::pin(Deadline(expired.clone()));
            let mut connection = Box::pin(connection);
            assert!(poll_once(&mut connection.as_mut()).is_pending());
            expired.store(true, Ordering::SeqCst);
            if prefix.is_empty() {
                let Poll::Ready(Err(error)) = poll_once(&mut connection.as_mut()) else {
                    panic!("setup must expire")
                };
                assert_eq!(
                    error.downcast_ref::<io::Error>().unwrap().kind(),
                    io::ErrorKind::TimedOut,
                );
            } else {
                assert!(
                    poll_once(&mut connection.as_mut()).is_pending(),
                    "a peer that has sent bytes survives setup expiry",
                );
            }
        }
    }

    #[test]
    fn opened_marks_the_first_read_and_delegates_writes() {
        let opened = Arc::new(AtomicBool::new(false));
        let mut stream = Opened {
            inner: Chunks::new(vec![&b"socket"[..]]),
            opened: Some(opened.clone()),
        };
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut bytes = [std::mem::MaybeUninit::<u8>::uninit(); 3];
        let mut read = hyper::rt::ReadBuf::uninit(&mut bytes);
        assert!(!opened.load(Ordering::Relaxed));
        assert!(matches!(
            Pin::new(&mut stream).poll_read(&mut cx, read.unfilled()),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(read.filled(), b"soc");
        assert!(opened.load(Ordering::Relaxed));

        assert!(matches!(
            Pin::new(&mut stream).poll_write(&mut cx, b"out"),
            Poll::Ready(Ok(3))
        ));
        assert_eq!(stream.inner.writes, b"out");
    }
}
