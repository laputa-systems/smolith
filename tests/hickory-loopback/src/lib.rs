#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use hickory_resolver::config::{NameServerConfig, ResolverConfig};
    use hickory_resolver::net::runtime::{DnsTcpStream, DnsUdpSocket, RuntimeProvider, Spawn, Time};
    use hickory_resolver::Resolver;
    use smol::io::{AsyncRead, AsyncWrite};
    use smol::{Async, Timer};

    #[derive(Clone, Default)]
    struct Handle(Arc<Mutex<Vec<smol::Task<()>>>>);

    impl Spawn for Handle {
        fn spawn_bg(&mut self, future: impl Future<Output = ()> + Send + 'static) {
            let mut tasks = self.0.lock().unwrap();
            while let Some(index) = tasks.iter().position(smol::Task::is_finished) {
                smol::block_on(tasks.swap_remove(index));
            }
            assert!(tasks.len() < 8);
            tasks.push(smol::spawn(future));
        }
    }

    #[derive(Clone, Default)]
    struct Runtime(Handle);

    struct RuntimeOwner(Handle);

    impl Drop for RuntimeOwner {
        fn drop(&mut self) {
            let tasks = std::mem::take(&mut *self.0.0.lock().unwrap());
            for task in tasks {
                let _ = smol::block_on(task.cancel());
            }
        }
    }

    struct Peer {
        stop: mpsc::SyncSender<()>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Peer {
        fn start(run: impl FnOnce(mpsc::Receiver<()>) + Send + 'static) -> Self {
            let (stop, signal) = mpsc::sync_channel(1);
            Self { stop, thread: Some(thread::spawn(move || run(signal))) }
        }

        fn finish(mut self) {
            let _ = self.stop.send(());
            self.thread.take().unwrap().join().unwrap();
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct Clock;

    #[async_trait]
    impl Time for Clock {
        async fn delay_for(duration: Duration) {
            Timer::after(duration).await;
        }

        async fn timeout<F: 'static + Future + Send>(duration: Duration, future: F) -> io::Result<F::Output> {
            smol::future::or(async { Ok(future.await) }, async {
                Timer::after(duration).await;
                Err(io::Error::new(io::ErrorKind::TimedOut, "DNS timeout"))
            }).await
        }
    }

    struct Datagram(Async<UdpSocket>);

    #[async_trait]
    impl DnsUdpSocket for Datagram {
        type Time = Clock;

        fn poll_recv_from(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<(usize, SocketAddr)>> {
            loop {
                match self.0.get_ref().recv_from(buf) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::task::ready!(self.0.poll_readable(cx))?;
                    }
                    result => return Poll::Ready(result),
                }
            }
        }

        fn poll_send_to(&self, cx: &mut Context<'_>, buf: &[u8], target: SocketAddr) -> Poll<io::Result<usize>> {
            loop {
                match self.0.get_ref().send_to(buf, target) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::task::ready!(self.0.poll_writable(cx))?;
                    }
                    result => return Poll::Ready(result),
                }
            }
        }
    }

    struct Stream(Async<TcpStream>);

    impl AsyncRead for Stream {
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_close(cx)
        }
    }

    impl DnsTcpStream for Stream {
        type Time = Clock;
    }

    impl RuntimeProvider for Runtime {
        type Handle = Handle;
        type Timer = Clock;
        type Udp = Datagram;
        type Tcp = Stream;

        fn create_handle(&self) -> Handle { self.0.clone() }

        fn connect_tcp(&self, server: SocketAddr, bind: Option<SocketAddr>, timeout: Option<Duration>) -> Pin<Box<dyn Future<Output = io::Result<Stream>> + Send>> {
            Box::pin(async move {
                if bind.is_some() {
                    return Err(io::Error::new(io::ErrorKind::Unsupported, "bound TCP not exercised by this proof"));
                }
                let result = Clock::timeout(timeout.unwrap_or(Duration::from_secs(5)), Async::<TcpStream>::connect(server)).await??;
                Ok(Stream(result))
            })
        }

        fn bind_udp(&self, local: SocketAddr, _: SocketAddr) -> Pin<Box<dyn Future<Output = io::Result<Datagram>> + Send>> {
            Box::pin(async move { Ok(Datagram(Async::<UdpSocket>::bind(local)?)) })
        }
    }

    fn resolver(addr: SocketAddr, timeout: Duration) -> (Resolver<Runtime>, RuntimeOwner) {
        let mut server = NameServerConfig::udp_and_tcp(addr.ip());
        for connection in &mut server.connections { connection.port = addr.port(); }
        let handle = Handle::default();
        let mut builder = Resolver::builder_with_config(ResolverConfig::from_name_servers(vec![server]), Runtime(handle.clone()));
        builder.options_mut().timeout = timeout;
        builder.options_mut().attempts = 1;
        builder.options_mut().edns0 = false;
        (builder.build().unwrap(), RuntimeOwner(handle))
    }

    fn response(query: &[u8], truncated: bool) -> Vec<u8> {
        let mut end = 12;
        while query[end] != 0 { end += usize::from(query[end]) + 1; }
        end += 5;
        let mut packet = query[..end].to_vec();
        packet[2] = if truncated { 0x83 } else { 0x81 };
        packet[3] = 0x80;
        packet[6..12].copy_from_slice(&[0, u8::from(!truncated), 0, 0, 0, 0]);
        if !truncated {
            packet.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 192, 0, 2, 7]);
        }
        packet
    }

    #[test]
    fn udp_lookup_returns_address() {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = udp.local_addr().unwrap();
        let peer = Peer::start(move |stop| {
            let mut packet = [0; 2048];
            let (len, client) = udp.recv_from(&mut packet).unwrap();
            udp.send_to(&response(&packet[..len], false), client).unwrap();
            drop(stop);
        });
        let (resolver, _runtime) = resolver(addr, Duration::from_secs(2));
        let result = smol::block_on(resolver.ipv4_lookup("proof.test."));
        peer.finish();
        let answer = result.unwrap();
        assert!(answer.answers().iter().any(|record| matches!(&record.data, hickory_resolver::proto::rr::RData::A(ip) if ip.0 == Ipv4Addr::new(192, 0, 2, 7))));
    }

    #[test]
    fn truncated_udp_retries_tcp_and_returns_address() {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = udp.local_addr().unwrap();
        let tcp = TcpListener::bind(addr).unwrap();
        tcp.set_nonblocking(true).unwrap();
        let peer = Peer::start(move |stop| {
            let mut packet = [0; 2048];
            let (len, client) = udp.recv_from(&mut packet).unwrap();
            udp.send_to(&response(&packet[..len], true), client).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut stream, _) = loop {
                match tcp.accept() {
                    Ok(peer) => break peer,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        if stop.recv_timeout(Duration::from_millis(5)).is_ok() { return; }
                    }
                    Err(e) => panic!("TCP fallback: {e}"),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut size = [0; 2];
            stream.read_exact(&mut size).unwrap();
            let mut query = vec![0; usize::from(u16::from_be_bytes(size))];
            stream.read_exact(&mut query).unwrap();
            let answer = response(&query, false);
            stream.write_all(&(answer.len() as u16).to_be_bytes()).unwrap();
            stream.write_all(&answer).unwrap();
        });
        let (resolver, _runtime) = resolver(addr, Duration::from_secs(2));
        let result = smol::block_on(resolver.ipv4_lookup("proof.test."));
        peer.finish();
        let answer = result.unwrap();
        assert!(answer.answers().iter().any(|record| matches!(&record.data, hickory_resolver::proto::rr::RData::A(ip) if ip.0 == Ipv4Addr::new(192, 0, 2, 7))));
    }

    #[test]
    fn unanswered_lookup_obeys_deadline() {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let addr = udp.local_addr().unwrap();
        let peer = Peer::start(move |stop| {
            let mut packet = [0; 2048];
            udp.recv_from(&mut packet).unwrap();
            stop.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let start = Instant::now();
        let (resolver, _runtime) = resolver(addr, Duration::from_millis(100));
        let result = smol::block_on(resolver.ipv4_lookup("timeout.test."));
        let elapsed = start.elapsed();
        peer.finish();
        assert!(result.is_err());
        assert!(elapsed >= Duration::from_millis(75));
        assert!(elapsed < Duration::from_secs(3));
    }
}
