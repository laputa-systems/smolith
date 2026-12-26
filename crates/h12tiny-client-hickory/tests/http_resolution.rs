#![cfg(feature = "http1")]

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use h12tiny_client::{Client, Connector, ErrorKind, RequestOptions, ResponseInfo};
use h12tiny_client_hickory::config::{
    LookupIpStrategy, NameServerConfig, ProtocolConfig, ResolveHosts, ResolverConfig, ResolverOpts,
};
use h12tiny_client_hickory::HickoryResolver;
use h12tiny_core::runtime::BoxSendFuture;
use h12tiny_util::Empty;
use http::{Request, Uri};

const A: u16 = 1;
const AAAA: u16 = 28;
const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const PEER_DEADLINE: Duration = Duration::from_secs(5);
const JOIN_DEADLINE: Duration = Duration::from_secs(10);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_FLOOR: Duration = Duration::from_millis(333);
const DROP_GRACE: Duration = Duration::from_millis(100);

type LiveCount = Arc<(Mutex<usize>, Condvar)>;

#[derive(Clone, Default)]
struct TaskCountingExecutor {
    live: LiveCount,
}

struct LiveTask(LiveCount);

impl LiveTask {
    fn start(live: &LiveCount) -> Self {
        *live.0.lock().unwrap() += 1;
        Self(live.clone())
    }
}

impl Drop for LiveTask {
    fn drop(&mut self) {
        let (count, idle) = &*self.0;
        let mut count = count.lock().unwrap();
        *count -= 1;
        if *count == 0 {
            idle.notify_all();
        }
    }
}

impl TaskCountingExecutor {
    fn live(&self) -> usize {
        *self.live.0.lock().unwrap()
    }

    fn wait_until_idle(&self, deadline: Duration) {
        let (count, idle) = &*self.live;
        let (count, wait) = idle
            .wait_timeout_while(count.lock().unwrap(), deadline, |count| *count != 0)
            .unwrap();
        assert!(
            !wait.timed_out(),
            "{} resolver tasks still running after {deadline:?}",
            *count
        );
    }
}

impl hyper::rt::Executor<BoxSendFuture> for TaskCountingExecutor {
    fn execute(&self, future: BoxSendFuture) {
        let live = LiveTask::start(&self.live);
        smol::spawn(async move {
            let _live = live;
            future.await;
        })
        .detach();
    }
}

enum Wake {
    Tcp(SocketAddr),
    Udp(SocketAddr),
}

struct PeerThread {
    stop: Arc<AtomicBool>,
    wake: Wake,
    finished: mpsc::Receiver<()>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PeerThread {
    fn spawn(wake: Wake, run: impl FnOnce(&AtomicBool) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (finished_tx, finished) = mpsc::channel();
        let handle = {
            let stop = stop.clone();
            thread::spawn(move || {
                run(&stop);
                let _ = finished_tx.send(());
            })
        };
        Self {
            stop,
            wake,
            finished,
            handle: Some(handle),
        }
    }
}

impl Drop for PeerThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        match self.wake {
            Wake::Tcp(addr) => {
                let _ = TcpStream::connect(addr);
            }
            Wake::Udp(addr) => {
                if let Ok(socket) = UdpSocket::bind((LOOPBACK, 0)) {
                    let _ = socket.send_to(&[], addr);
                }
            }
        }
        let stopped = self.finished.recv_timeout(JOIN_DEADLINE);
        let Some(handle) = self.handle.take() else {
            return;
        };
        if matches!(stopped, Err(mpsc::RecvTimeoutError::Timeout)) {
            if !thread::panicking() {
                panic!("peer thread did not stop within {JOIN_DEADLINE:?}");
            }
            return;
        }
        let result = handle.join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

#[derive(Clone, Debug)]
struct Query {
    id: [u8; 2],
    name: String,
    record_type: u16,
    question_end: usize,
}

impl Query {
    fn parse(packet: &[u8]) -> Self {
        let mut labels = Vec::new();
        let mut offset = 12;
        while packet[offset] != 0 {
            let length = usize::from(packet[offset]);
            labels.push(String::from_utf8_lossy(&packet[offset + 1..offset + 1 + length]).to_ascii_lowercase());
            offset += length + 1;
        }
        let record_type = u16::from_be_bytes([packet[offset + 1], packet[offset + 2]]);
        Self {
            id: [packet[0], packet[1]],
            name: labels.join("."),
            record_type,
            question_end: offset + 5,
        }
    }
}

enum Reply {
    Loopback,
    Truncated,
}

fn reply(query: &Query, packet: &[u8], reply: Reply) -> Vec<u8> {
    let mut response = packet[..query.question_end].to_vec();
    response[0..2].copy_from_slice(&query.id);
    let truncated = matches!(reply, Reply::Truncated);
    response[2] = if truncated { 0x83 } else { 0x81 };
    response[3] = 0x80;
    let answers = u8::from(!truncated && query.record_type == A);
    response[4..12].copy_from_slice(&[0, 1, 0, answers, 0, 0, 0, 0]);
    if answers == 1 {
        response.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]);
        response.extend_from_slice(&LOOPBACK.octets());
    }
    response
}

#[derive(Clone, Copy)]
enum UdpMode {
    Answer,
    Silent,
    Truncate,
    AnswerOnceAllArrive(usize),
}

struct Received {
    at: Instant,
    source: SocketAddr,
    query: Query,
}

struct UdpPeer {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<Received>>>,
    arrivals: mpsc::Receiver<()>,
    _thread: PeerThread,
}

impl UdpPeer {
    fn start(mode: UdpMode) -> Self {
        let socket = UdpSocket::bind((LOOPBACK, 0)).unwrap();
        let addr = socket.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let (arrived, arrivals) = mpsc::channel();
        let thread = {
            let received = received.clone();
            PeerThread::spawn(Wake::Udp(addr), move |stop| {
                let mut held = Vec::new();
                let mut packet = [0; 2048];
                loop {
                    let (length, source) = socket.recv_from(&mut packet).expect("DNS peer receive");
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let query = Query::parse(&packet[..length]);
                    received.lock().unwrap().push(Received {
                        at: Instant::now(),
                        source,
                        query: query.clone(),
                    });
                    let _ = arrived.send(());
                    match mode {
                        UdpMode::Answer => {
                            socket.send_to(&reply(&query, &packet[..length], Reply::Loopback), source).unwrap();
                        }
                        UdpMode::Silent => {}
                        UdpMode::Truncate => {
                            socket.send_to(&reply(&query, &packet[..length], Reply::Truncated), source).unwrap();
                        }
                        UdpMode::AnswerOnceAllArrive(count) => {
                            held.push((source, query.clone(), packet[..length].to_vec()));
                            if held.len() == count {
                                for (source, query, packet) in held.drain(..) {
                                    socket.send_to(&reply(&query, &packet, Reply::Loopback), source).unwrap();
                                }
                            }
                        }
                    }
                }
            })
        };
        Self {
            addr,
            received,
            arrivals,
            _thread: thread,
        }
    }

    fn wait_for_query(&self) {
        self.arrivals
            .recv_timeout(PEER_DEADLINE)
            .expect("the resolver sent no DNS query");
    }

    fn names(&self) -> HashSet<(String, u16)> {
        let received = self.received.lock().unwrap();
        received
            .iter()
            .map(|received| (received.query.name.clone(), received.query.record_type))
            .collect()
    }

    fn assert_lookup_stopped(&self, dropped_at: Instant) {
        let window_end = Instant::now() + RETRY_FLOOR * 3;
        while let Some(remaining) = window_end.checked_duration_since(Instant::now()) {
            if self.arrivals.recv_timeout(remaining).is_err() {
                break;
            }
        }
        let (late, ports) = {
            let received = self.received.lock().unwrap();
            let late: Vec<_> = received
                .iter()
                .filter(|received| received.at > dropped_at + DROP_GRACE)
                .map(|received| received.source)
                .collect();
            let mut ports: Vec<u16> = received.iter().map(|received| received.source.port()).collect();
            ports.sort_unstable();
            ports.dedup();
            (late, ports)
        };
        assert!(!ports.is_empty(), "the lookup never reached the DNS peer");
        assert!(late.is_empty(), "queries arrived after the lookup was dropped: {late:?}");
        for port in ports {
            UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))
                .unwrap_or_else(|error| panic!("query socket on port {port} is still open: {error}"));
        }
    }
}

enum TcpMode {
    Answer,
    HoldUntilClosed,
}

#[derive(Debug, PartialEq, Eq)]
enum TcpEvent {
    Query { source: SocketAddr, name: String },
    Closed,
}

struct TcpPeer {
    events: mpsc::Receiver<TcpEvent>,
    _thread: PeerThread,
}

impl TcpPeer {
    fn start(addr: SocketAddr, mode: TcpMode) -> Self {
        let listener = TcpListener::bind(addr).unwrap();
        let (events, receiver) = mpsc::channel();
        let thread = PeerThread::spawn(Wake::Tcp(addr), move |stop| {
            let (mut stream, source) = listener.accept().unwrap();
            if stop.load(Ordering::SeqCst) {
                return;
            }
            stream.set_read_timeout(Some(PEER_DEADLINE)).unwrap();
            let mut size = [0; 2];
            stream.read_exact(&mut size).unwrap();
            let mut packet = vec![0; usize::from(u16::from_be_bytes(size))];
            stream.read_exact(&mut packet).unwrap();
            let query = Query::parse(&packet);
            events
                .send(TcpEvent::Query {
                    source,
                    name: query.name.clone(),
                })
                .unwrap();
            match mode {
                TcpMode::Answer => {
                    let answer = reply(&query, &packet, Reply::Loopback);
                    stream.write_all(&u16::try_from(answer.len()).unwrap().to_be_bytes()).unwrap();
                    stream.write_all(&answer).unwrap();
                    let mut rest = Vec::new();
                    let _ = stream.read_to_end(&mut rest);
                }
                TcpMode::HoldUntilClosed => {
                    let mut byte = [0; 1];
                    assert_eq!(stream.read(&mut byte).unwrap(), 0, "the resolver sent more bytes");
                    events.send(TcpEvent::Closed).unwrap();
                }
            }
        });
        Self {
            events: receiver,
            _thread: thread,
        }
    }

    fn next_event(&self) -> TcpEvent {
        self.events
            .recv_timeout(PEER_DEADLINE)
            .expect("the TCP DNS peer saw nothing")
    }
}

struct HttpServer {
    addr: SocketAddr,
    _thread: PeerThread,
}

impl HttpServer {
    fn start() -> Self {
        let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let thread = PeerThread::spawn(Wake::Tcp(addr), move |stop| {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                serve(stream.unwrap());
            }
        });
        Self { addr, _thread: thread }
    }

    fn uri(&self, host: &str) -> Uri {
        format!("http://{host}:{}/", self.addr.port()).parse().unwrap()
    }
}

fn serve(mut stream: TcpStream) {
    stream.set_read_timeout(Some(PEER_DEADLINE)).unwrap();
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).unwrap() == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let host = head
        .lines()
        .find_map(|line| line.strip_prefix("Host: "))
        .expect("request has a Host header");
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{host}",
        host.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn options(strategy: LookupIpStrategy) -> ResolverOpts {
    let mut options = ResolverOpts::default();
    options.use_hosts_file = ResolveHosts::Never;
    options.ip_strategy = strategy;
    options.timeout = LOOKUP_TIMEOUT;
    options.attempts = 1;
    options
}

fn name_server(addr: SocketAddr, tcp_bind: Option<SocketAddr>) -> ResolverConfig {
    let mut server = NameServerConfig::udp_and_tcp(addr.ip());
    for connection in &mut server.connections {
        connection.port = addr.port();
        if matches!(connection.protocol, ProtocolConfig::Tcp) {
            connection.bind_addr = tcp_bind;
        }
    }
    ResolverConfig::from_name_servers(vec![server])
}

fn client(config: ResolverConfig, options: ResolverOpts, executor: TaskCountingExecutor) -> Client<Empty<Bytes>> {
    let resolver = HickoryResolver::try_new(config, options, executor).unwrap();
    let mut builder = Client::builder(TaskCountingExecutor::default());
    builder.connector(Connector::builder().resolver(resolver).build());
    builder.build()
}

fn body(response: http::Response<hyper::body::Incoming>) -> Bytes {
    use h12tiny_util::BodyExt;

    smol::block_on(response.into_body().collect()).unwrap().to_bytes()
}

#[test]
fn request_connects_to_the_address_hickory_resolved() {
    let http = HttpServer::start();
    let dns = UdpPeer::start(UdpMode::Answer);
    let client = client(
        name_server(dns.addr, None),
        options(LookupIpStrategy::default()),
        TaskCountingExecutor::default(),
    );

    let response = smol::block_on(client.get(http.uri("resolver-proof.test"))).unwrap();

    assert_eq!(response.status(), 200);
    let connection = ResponseInfo::from_response(&response).unwrap().connection();
    assert_eq!(connection.peer_addr(), Some(http.addr));
    let host = format!("resolver-proof.test:{}", http.addr.port());
    assert_eq!(body(response), host.as_bytes());
    assert_eq!(
        dns.names(),
        HashSet::from([
            ("resolver-proof.test".to_owned(), A),
            ("resolver-proof.test".to_owned(), AAAA),
        ])
    );
}

#[test]
fn ip_literal_origin_sends_no_query() {
    let http = HttpServer::start();
    let dns = UdpPeer::start(UdpMode::Answer);
    let client = client(
        name_server(dns.addr, None),
        options(LookupIpStrategy::default()),
        TaskCountingExecutor::default(),
    );

    let response = smol::block_on(client.get(http.uri("127.0.0.1"))).unwrap();

    assert_eq!(response.status(), 200);
    assert!(dns.names().is_empty(), "an IP literal was sent to DNS: {:?}", dns.names());
}

#[test]
fn dns_timeout_fails_the_request_and_stops_the_lookup() {
    let dns = UdpPeer::start(UdpMode::Silent);
    let client = client(
        name_server(dns.addr, None),
        options(LookupIpStrategy::Ipv4Only),
        TaskCountingExecutor::default(),
    );
    let deadline = Duration::from_millis(100);
    let request = Request::get("http://deadline.test/").body(Empty::new()).unwrap();
    let request_options = RequestOptions::new().with_dns_timeout(deadline).unwrap();

    let started = Instant::now();
    let error = smol::block_on(client.request_with_options(request, request_options)).unwrap_err();
    let elapsed = started.elapsed();

    assert_eq!(error.kind(), ErrorKind::DnsTimeout);
    assert!(elapsed >= deadline, "the request failed before its DNS deadline: {elapsed:?}");
    assert!(elapsed < LOOKUP_TIMEOUT, "the request waited for Hickory's own timeout: {elapsed:?}");
    dns.assert_lookup_stopped(started + elapsed);
}

#[test]
fn cancelling_a_request_stops_its_udp_lookup() {
    let dns = UdpPeer::start(UdpMode::Silent);
    let client = client(
        name_server(dns.addr, None),
        options(LookupIpStrategy::Ipv4Only),
        TaskCountingExecutor::default(),
    );

    let request = smol::spawn(client.get("http://cancel.test/".parse().unwrap()));
    dns.wait_for_query();
    let outcome = smol::block_on(request.cancel());
    let cancelled_at = Instant::now();

    assert!(outcome.is_none(), "the request completed instead of being cancelled");
    dns.assert_lookup_stopped(cancelled_at);
}

#[test]
fn truncated_answer_retries_over_tcp_from_the_configured_source() {
    let http = HttpServer::start();
    let dns = UdpPeer::start(UdpMode::Truncate);
    let tcp = TcpPeer::start(dns.addr, TcpMode::Answer);
    let source = TcpListener::bind((LOOPBACK, 0)).unwrap().local_addr().unwrap();
    let client = client(
        name_server(dns.addr, Some(source)),
        options(LookupIpStrategy::Ipv4Only),
        TaskCountingExecutor::default(),
    );

    let response = smol::block_on(client.get(http.uri("tcp-fallback.test"))).unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(
        tcp.next_event(),
        TcpEvent::Query {
            source,
            name: "tcp-fallback.test".to_owned()
        }
    );
}

#[test]
fn cancelled_tcp_lookup_closes_its_connection_with_the_client() {
    let dns = UdpPeer::start(UdpMode::Truncate);
    let tcp = TcpPeer::start(dns.addr, TcpMode::HoldUntilClosed);
    let resolver_tasks = TaskCountingExecutor::default();
    let client = client(
        name_server(dns.addr, None),
        options(LookupIpStrategy::Ipv4Only),
        resolver_tasks.clone(),
    );

    let request = smol::spawn(client.get("http://tcp-cancel.test/".parse().unwrap()));
    assert!(matches!(tcp.next_event(), TcpEvent::Query { name, .. } if name == "tcp-cancel.test"));
    assert!(resolver_tasks.live() > 0, "the TCP connection has no resolver task");
    assert!(smol::block_on(request.cancel()).is_none());
    drop(client);

    assert_eq!(tcp.next_event(), TcpEvent::Closed);
    resolver_tasks.wait_until_idle(PEER_DEADLINE);
}

#[test]
fn concurrent_requests_resolve_in_parallel() {
    const REQUESTS: usize = 4;
    let http = HttpServer::start();
    let dns = UdpPeer::start(UdpMode::AnswerOnceAllArrive(REQUESTS));
    let client = client(
        name_server(dns.addr, None),
        options(LookupIpStrategy::Ipv4Only),
        TaskCountingExecutor::default(),
    );

    let requests: Vec<_> = (0..REQUESTS)
        .map(|index| smol::spawn(client.get(http.uri(&format!("parallel-{index}.test")))))
        .collect();
    let statuses: Vec<_> = requests
        .into_iter()
        .map(|request| smol::block_on(request).unwrap().status())
        .collect();

    assert!(statuses.iter().all(|status| *status == 200), "{statuses:?}");
    let expected: HashSet<_> = (0..REQUESTS).map(|index| (format!("parallel-{index}.test"), A)).collect();
    assert_eq!(dns.names(), expected);
}
