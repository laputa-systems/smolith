#![cfg(any(feature = "http1", feature = "http2"))]

//! An opt-in [`Resolver`] for `h12tiny-client` backed by the owned Hickory
//! DNS resolver, with its sockets and timers on Smolith's `async-io` reactor.
//!
//! [`SystemResolver`](h12tiny_client::SystemResolver) remains the client
//! default. Install [`HickoryResolver`] with
//! [`ConnectorBuilder::resolver`](h12tiny_client::ConnectorBuilder::resolver)
//! to resolve names against explicitly configured name servers. The resolver
//! reads no system resolver configuration.
//!
//! Dropping a resolution future drops its Hickory lookup: its UDP query
//! sockets close and no further attempts are sent. A TCP connection to a name
//! server is shared with later lookups and closes when the resolver is
//! dropped, which also ends every background task the resolver started.
//!
//! ```no_run
//! use std::net::{IpAddr, Ipv4Addr};
//!
//! use h12tiny_client::Connector;
//! use h12tiny_client_hickory::config::{NameServerConfig, ResolverConfig, ResolverOpts};
//! use h12tiny_client_hickory::HickoryResolver;
//! use h12tiny_core::runtime::BoxSendFuture;
//!
//! #[derive(Clone)]
//! struct SmolExecutor;
//!
//! impl hyper::rt::Executor<BoxSendFuture> for SmolExecutor {
//!     fn execute(&self, future: BoxSendFuture) {
//!         smol::spawn(future).detach();
//!     }
//! }
//!
//! let name_server = NameServerConfig::udp_and_tcp(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)));
//! let config = ResolverConfig::from_name_servers(vec![name_server]);
//! let resolver = HickoryResolver::try_new(config, ResolverOpts::default(), SmolExecutor)?;
//! let connector = Connector::builder().resolver(resolver).build();
//! # drop(connector);
//! # Ok::<(), h12tiny_client_hickory::NetError>(())
//! ```

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("h12tiny-client-hickory supports Linux and macOS");

use std::fmt;
use std::future::Future;
use std::io;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use async_io::{Async, Timer};
use async_trait::async_trait;
use futures_util::future::{self, Either};
use h12tiny_client::{DialError, ResolveFuture, Resolver};
use h12tiny_core::runtime::{BoxExecutor, BoxSendFuture};
use hickory_resolver::net::runtime::{DnsTcpStream, DnsUdpSocket, RuntimeProvider, Spawn, Time};

#[doc(inline)]
pub use hickory_resolver::config;
#[doc(inline)]
pub use hickory_resolver::net::NetError;

/// Resolves direct-origin hosts with Hickory DNS.
///
/// Answers are IPv4 and IPv6 addresses in the order Hickory returns them for
/// the configured lookup strategy; h12tiny then applies its own address-family
/// ordering and Happy Eyeballs racing. IP literals resolve without a query.
pub struct HickoryResolver {
    resolver: hickory_resolver::Resolver<SmolithRuntime>,
}

impl HickoryResolver {
    /// Builds a resolver that queries the name servers in `config`.
    ///
    /// `options` selects Hickory's timeouts, attempts, lookup strategy,
    /// hosts-file use, and response cache. `executor` drives the resolver's
    /// background connection tasks; they end when the resolver is dropped.
    ///
    /// # Errors
    ///
    /// Returns Hickory's error when it rejects the configuration.
    pub fn try_new<E>(
        config: config::ResolverConfig,
        options: config::ResolverOpts,
        executor: E,
    ) -> Result<Self, NetError>
    where
        E: hyper::rt::Executor<BoxSendFuture> + Send + Sync + 'static,
    {
        let runtime = SmolithRuntime(BoxExecutor::new(executor));
        let resolver = hickory_resolver::Resolver::builder_with_config(config, runtime)
            .with_options(options)
            .build()?;
        Ok(Self { resolver })
    }
}

impl fmt::Debug for HickoryResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HickoryResolver")
            .field("options", self.resolver.options())
            .finish_non_exhaustive()
    }
}

impl Resolver for HickoryResolver {
    fn resolve(&self, host: String, port: u16) -> ResolveFuture {
        let resolver = self.resolver.clone();
        Box::pin(async move {
            let lookup = resolver
                .lookup_ip(host)
                .await
                .map_err(|error| Box::new(error) as DialError)?;
            Ok(lookup.iter().map(|ip| SocketAddr::new(ip, port)).collect())
        })
    }
}

#[derive(Clone)]
struct SmolithRuntime(BoxExecutor);

impl Spawn for SmolithRuntime {
    fn spawn_bg(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        self.0.execute(task);
    }
}

impl RuntimeProvider for SmolithRuntime {
    type Handle = Self;
    type Timer = SmolithTimer;
    type Udp = UdpQuerySocket;
    type Tcp = TcpConnection;

    fn create_handle(&self) -> Self::Handle {
        self.clone()
    }

    fn connect_tcp(
        &self,
        server: SocketAddr,
        bind: Option<SocketAddr>,
        timeout: Option<Duration>,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Tcp>>>> {
        Box::pin(async move {
            let connect = async move {
                let stream = match bind {
                    None => Async::<TcpStream>::connect(server).await?,
                    Some(local) => connect_from(local, server).await?,
                };
                stream.get_ref().set_nodelay(true)?;
                Ok(TcpConnection(stream))
            };
            match timeout {
                None => connect.await,
                Some(timeout) => SmolithTimer::timeout(timeout, connect).await?,
            }
        })
    }

    fn bind_udp(
        &self,
        local: SocketAddr,
        _server: SocketAddr,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Udp>>>> {
        Box::pin(future::ready(
            Async::<UdpSocket>::bind(local).map(UdpQuerySocket),
        ))
    }
}

async fn connect_from(local: SocketAddr, server: SocketAddr) -> io::Result<Async<TcpStream>> {
    use rustix::net::{AddressFamily, SocketType};

    let family = match server {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    };
    #[cfg(target_os = "linux")]
    let socket = rustix::net::socket_with(
        family,
        SocketType::STREAM,
        rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
        Some(rustix::net::ipproto::TCP),
    )?;
    #[cfg(target_os = "macos")]
    let socket = {
        let socket = rustix::net::socket(family, SocketType::STREAM, Some(rustix::net::ipproto::TCP))?;
        rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
        rustix::io::ioctl_fionbio(&socket, true)?;
        rustix::net::sockopt::set_socket_nosigpipe(&socket, true)?;
        socket
    };
    rustix::net::bind(&socket, &local)?;
    match rustix::net::connect(&socket, &server) {
        Ok(()) | Err(rustix::io::Errno::INPROGRESS) => {}
        Err(error) => return Err(error.into()),
    }
    let stream = Async::new(TcpStream::from(socket))?;
    stream.writable().await?;
    match stream.get_ref().take_error()? {
        None => Ok(stream),
        Some(error) => Err(error),
    }
}

struct SmolithTimer;

#[async_trait]
impl Time for SmolithTimer {
    async fn delay_for(duration: Duration) {
        Timer::after(duration).await;
    }

    async fn timeout<F: 'static + Future + Send>(
        duration: Duration,
        future: F,
    ) -> io::Result<F::Output> {
        match future::select(Box::pin(future), Timer::after(duration)).await {
            Either::Left((output, _)) => Ok(output),
            Either::Right(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "DNS operation timed out",
            )),
        }
    }
}

struct UdpQuerySocket(Async<UdpSocket>);

impl DnsUdpSocket for UdpQuerySocket {
    type Time = SmolithTimer;

    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        loop {
            match self.0.get_ref().recv_from(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    ready!(self.0.poll_readable(cx))?;
                }
                result => return Poll::Ready(result),
            }
        }
    }

    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        target: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        loop {
            match self.0.get_ref().send_to(buf, target) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    ready!(self.0.poll_writable(cx))?;
                }
                result => return Poll::Ready(result),
            }
        }
    }
}

struct TcpConnection(Async<TcpStream>);

impl futures_io::AsyncRead for TcpConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl futures_io::AsyncWrite for TcpConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

impl DnsTcpStream for TcpConnection {
    type Time = SmolithTimer;
}
