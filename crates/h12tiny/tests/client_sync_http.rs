#![cfg(feature = "client-sync")]

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use h12tiny::client_sync::{Client, ErrorKind, Proxy, ProxyResponse, ResponseHead};
use http::header::HeaderValue;
use http::Request;

#[path = "support/sync_server.rs"]
mod sync_server;

fn read_head(stream: &mut TcpStream) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let count = stream.read(&mut byte).expect("request head reads");
        assert_ne!(count, 0, "connection closed before request head completed");
        head.push(byte[0]);
    }
    head
}

fn serve_once(response: &'static [u8]) -> (SocketAddr, sync_server::Server<Vec<u8>>) {
    sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream.write_all(response).expect("response writes");
        stream.flush().expect("response flushes");
        head
    })
}

fn read_chunked_body(reader: &mut impl BufRead) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let mut line = Vec::new();
        let count = reader.read_until(b'\n', &mut line).expect("chunk size line");
        assert_ne!(count, 0, "connection ended before the terminal chunk");
        let line = std::str::from_utf8(&line).expect("chunk size is ASCII");
        let size = usize::from_str_radix(line.trim(), 16).expect("valid chunk size");
        if size == 0 {
            loop {
                let mut trailer = Vec::new();
                let count = reader.read_until(b'\n', &mut trailer).expect("trailers read");
                assert_ne!(count, 0, "connection ended in trailers");
                if trailer == b"\r\n" || trailer == b"\n" {
                    break;
                }
            }
            break;
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..]).expect("chunk payload");
        let mut crlf = [0_u8; 2];
        reader.read_exact(&mut crlf).expect("chunk terminator");
        assert_eq!(&crlf, b"\r\n");
    }
    body
}

#[test]
fn resolver_hook_routes_a_host_to_its_candidate_addresses() {
    let (address, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let port = address.port();
    let client = Client::builder()
        .resolver(Arc::new(move |host: &str, port: u16| {
            recorder
                .lock()
                .unwrap()
                .push((host.to_owned(), port));
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
        }))
        .build();
    let request = Request::builder()
        .uri(format!("http://routed.invalid:{port}/r"))
        .body(Vec::new())
        .unwrap();
    let response = client.request(request).expect("resolved request succeeds");
    assert_eq!(response.status(), 200);
    assert_eq!(seen.lock().unwrap().as_slice(), &[("routed.invalid".to_owned(), port)]);
    let head = server.join().expect("server joins");
    let text = String::from_utf8_lossy(&head);
    assert!(text.starts_with("GET /r HTTP/1.1\r\n"));
    assert!(text.to_ascii_lowercase().contains("host: routed.invalid"));
}

#[test]
fn resolver_returning_no_addresses_fails_closed() {
    let client = Client::builder()
        .resolver(Arc::new(|_: &str, _: u16| Ok(Vec::new())))
        .build();
    let request = Request::builder()
        .uri("http://empty.invalid/")
        .body(Vec::new())
        .unwrap();
    let error = client.request(request).expect_err("no address must fail");
    assert_eq!(error.kind(), ErrorKind::Connect);
}

#[test]
fn plain_http_proxy_receives_absolute_form_and_proxy_authorization() {
    let (proxy_address, proxy) =
        serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nvia!");
    let client = Client::builder()
        .proxy(
            Proxy::http("127.0.0.1", proxy_address.port())
                .authorization(HeaderValue::from_static("Basic cHJveHk6c2VjcmV0")),
        )
        .build();
    let request = Request::builder()
        .uri("http://user:secret@origin.example:8080/thing?x=1")
        .body(Vec::new())
        .unwrap();
    let mut response = client.request(request).expect("proxied request succeeds");
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"via!");
    let head = proxy.join().expect("proxy joins");
    let text = String::from_utf8_lossy(&head);
    assert!(
        text.starts_with("GET http://origin.example:8080/thing?x=1 HTTP/1.1\r\n"),
        "request line was {text:?}"
    );
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("host: origin.example:8080"));
    assert!(lower.contains("proxy-authorization: basic chjvehk6c2vjcmv0"));
    assert!(!text.contains("user:secret"), "proxy target leaked URI userinfo: {text:?}");
}

#[test]
fn caller_supplied_proxy_authorization_is_not_sent_to_an_origin() {
    let (address, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let client = Client::new();
    let request = Request::builder()
        .uri(format!("http://127.0.0.1:{}/direct", address.port()))
        .header("Proxy-Authorization", "Basic bGVha2VkOnNlY3JldA==")
        .body(Vec::new())
        .unwrap();
    let response = client.request(request).expect("direct request succeeds");
    assert_eq!(response.status(), 200);
    let head = server.join().expect("server joins");
    let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
    assert!(!text.contains("proxy-authorization"), "origin saw {text:?}");
}

#[test]
fn proxy_connect_rejection_returns_the_proxy_response() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
        head
    });
    let client = Client::builder()
        .proxy(
            Proxy::http("127.0.0.1", address.port())
                .authorization(HeaderValue::from_static("Basic cHJveHk6c2VjcmV0")),
        )
        .build();
    let request = Request::builder()
        .uri("https://origin.example:8443/repo.git/info/refs")
        .body(Vec::new())
        .unwrap();
    let error = client
        .request_with_timeout(request, Some(Duration::from_secs(2)))
        .expect_err("407 must fail the request");
    assert_eq!(error.kind(), ErrorKind::Proxy);
    let response: &ProxyResponse = error.proxy_response().expect("proxy response is kept");
    assert_eq!(response.status, 407);
    assert!(
        response
            .headers
            .get("proxy-authenticate")
            .is_some_and(|value| value == "Basic realm=\"x\"")
    );
    let head = proxy.join().expect("proxy joins");
    let text = String::from_utf8_lossy(&head);
    assert!(
        text.starts_with("CONNECT origin.example:8443 HTTP/1.1\r\n"),
        "CONNECT head was {text:?}"
    );
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("host: origin.example:8443"));
    assert!(lower.contains("proxy-authorization: basic chjvehk6c2vjcmv0"));
}

#[test]
fn redirect_responses_are_returned_without_following() {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/other\r\nContent-Length: 5\r\n\r\nmoved",
            )
            .unwrap();
        stream.flush().unwrap();
        head
    });
    let request = Request::builder()
        .uri(format!("http://127.0.0.1:{}/redirect", address.port()))
        .body(Vec::new())
        .unwrap();
    let mut response = Client::new()
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("redirect response itself succeeds");
    assert_eq!(response.status(), 302);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "http://127.0.0.1:1/other"
    );
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"moved");
    let head = String::from_utf8_lossy(&server.join().unwrap()).into_owned();
    assert!(head.starts_with("GET /redirect HTTP/1.1\r\n"));
}

struct Chunks(VecDeque<Vec<u8>>);

impl Read for Chunks {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let Some(mut chunk) = self.0.pop_front() else {
            return Ok(0);
        };
        let count = output.len().min(chunk.len());
        output[..count].copy_from_slice(&chunk[..count]);
        if count < chunk.len() {
            chunk.drain(..count);
            self.0.push_front(chunk);
        }
        Ok(count)
    }
}

#[test]
fn chunked_streaming_upload_sends_chunked_body_without_length() {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(stream) = sync_server::accept(&listener, &stop) else {
            return (String::new(), Vec::new());
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = Vec::new();
        loop {
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).unwrap();
            head.extend_from_slice(&line);
            if line == b"\r\n" || line.is_empty() {
                break;
            }
        }
        let body = read_chunked_body(&mut reader);
        let mut stream = reader.into_inner();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        stream.flush().unwrap();
        (String::from_utf8_lossy(&head).into_owned(), body)
    });
    let payload = (0..100_000u32).flat_map(u32::to_le_bytes).collect::<Vec<_>>();
    let chunks = payload
        .chunks(4096)
        .map(|chunk| chunk.to_vec())
        .collect::<VecDeque<_>>();
    let request = Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1:{}/git-upload-pack", address.port()))
        .body(Chunks(chunks))
        .unwrap();
    let mut response = Client::new()
        .request_streaming_chunked(request, Some(Duration::from_secs(5)))
        .expect("chunked upload completes");
    assert_eq!(response.status(), 200);
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"ok");
    let (head, received) = server.join().unwrap();
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains("transfer-encoding: chunked"), "{head:?}");
    assert!(!lower.contains("content-length"), "{head:?}");
    assert_eq!(received, payload);
}

#[test]
fn chunked_streaming_upload_rejects_conflicting_framing() {
    let client = Client::new();
    let request = Request::builder()
        .method("POST")
        .uri("http://127.0.0.1:1/never")
        .header("Content-Length", "3")
        .body(io::Cursor::new(b"abc".to_vec()))
        .unwrap();
    let error = client
        .request_streaming_chunked(request, None)
        .expect_err("Content-Length must be rejected");
    assert_eq!(error.kind(), ErrorKind::SendRequest);

    for value in ["gzip", "", ",", "chunked, gzip", "gzip, chunked"] {
        let request = Request::builder()
            .method("POST")
            .uri("http://127.0.0.1:1/never")
            .header("Transfer-Encoding", value)
            .body(io::Cursor::new(b"abc".to_vec()))
            .unwrap();
        let error = client
            .request_streaming_chunked(request, None)
            .expect_err("non-chunked Transfer-Encoding must be rejected");
        assert_eq!(error.kind(), ErrorKind::SendRequest, "value {value:?}");
    }
}

#[test]
fn plain_http_proxy_rejection_is_an_ordinary_response() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
        head
    });
    let client = Client::builder()
        .proxy(Proxy::http("127.0.0.1", address.port()))
        .build();
    let request = Request::builder()
        .uri("http://origin.example/repo.git/info/refs")
        .body(Vec::new())
        .unwrap();
    let response = client
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("proxy 407 is a framed response for plain http origins");
    assert_eq!(response.status(), 407);
    assert!(
        response
            .headers()
            .get("proxy-authenticate")
            .is_some_and(|value| value == "Basic realm=\"x\"")
    );
    let head = proxy.join().unwrap();
    assert!(String::from_utf8_lossy(&head)
        .starts_with("GET http://origin.example/repo.git/info/refs HTTP/1.1\r\n"));
}

struct FailingReader {
    sent: bool,
}

impl Read for FailingReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if !self.sent {
            self.sent = true;
            let bytes = b"partial";
            output[..bytes.len()].copy_from_slice(bytes);
            return Ok(bytes.len());
        }
        Err(io::Error::other("reader failed"))
    }
}

#[test]
fn chunked_streaming_upload_surfaces_reader_errors() {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let head = read_head(&mut stream);
        let mut sink = [0_u8; 4096];
        loop {
            match stream.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        head
    });
    let request = Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1:{}/upload", address.port()))
        .body(FailingReader { sent: false })
        .unwrap();
    let error = Client::new()
        .request_streaming_chunked(request, Some(Duration::from_secs(3)))
        .expect_err("reader error must fail the request");
    assert_eq!(error.kind(), ErrorKind::SendRequest);
    let head = server.join().unwrap();
    assert!(String::from_utf8_lossy(&head).starts_with("POST /upload HTTP/1.1\r\n"));
}

#[test]
fn chunked_streaming_upload_maps_reader_timeout_to_timeout() {
    struct TimedOutReader;
    impl Read for TimedOutReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "reader timed out"))
        }
    }
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return;
        };
        let _ = read_head(&mut stream);
    });
    let request = Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1:{}/upload", address.port()))
        .body(TimedOutReader)
        .unwrap();
    let error = Client::new()
        .request_streaming_chunked(request, Some(Duration::from_secs(3)))
        .expect_err("reader timeout must fail the request");
    assert_eq!(error.kind(), ErrorKind::Timeout);
    server.join().unwrap();
}

#[test]
fn truncated_content_length_body_reports_unexpected_eof() {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return;
        };
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
            .unwrap();
        stream.flush().unwrap();
    });
    let request = Request::builder()
        .uri(format!("http://127.0.0.1:{}/truncated", address.port()))
        .body(Vec::new())
        .unwrap();
    let mut response = Client::new()
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("headers arrive");
    let mut body = Vec::new();
    let error = response
        .body_mut()
        .read_to_end(&mut body)
        .expect_err("short body must fail");
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(body, b"abc");
    assert!(!response.body().is_complete());
    server.join().unwrap();
}

#[test]
fn truncated_chunked_body_reports_unexpected_eof() {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return;
        };
        read_head(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
    });
    let request = Request::builder()
        .uri(format!("http://127.0.0.1:{}/truncated-chunked", address.port()))
        .body(Vec::new())
        .unwrap();
    let mut response = Client::new()
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("headers arrive");
    let mut body = Vec::new();
    let error = response
        .body_mut()
        .read_to_end(&mut body)
        .expect_err("truncated chunked body must fail");
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(body, b"hello");
    assert!(!response.body().is_complete());
    server.join().unwrap();
}

#[test]
fn dropping_a_streaming_response_closes_the_connection() {
    let (seen_eof, wait_eof) = std::sync::mpsc::channel();
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return;
        };
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial")
            .unwrap();
        stream.flush().unwrap();
        let mut sink = [0_u8; 64];
        let closed = loop {
            match stream.read(&mut sink) {
                Ok(0) => break true,
                Ok(_) => continue,
                Err(_) => break false,
            }
        };
        seen_eof.send(closed).unwrap();
    });
    let request = Request::builder()
        .uri(format!("http://127.0.0.1:{}/stream", address.port()))
        .body(Vec::new())
        .unwrap();
    let mut response = Client::new()
        .request_with_timeout(request, Some(Duration::from_secs(3)))
        .expect("headers arrive");
    let mut first = [0_u8; 7];
    response.body_mut().read_exact(&mut first).unwrap();
    assert_eq!(&first, b"partial");
    drop(response);
    assert!(wait_eof.recv_timeout(Duration::from_secs(3)).unwrap(), "server saw the socket close");
    server.join().unwrap();
}

#[test]
fn connect_tunnel_returns_bytes_after_the_response_head_then_relays_both_ways() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return (Vec::new(), Vec::new());
        };
        let head = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\ngreeting")
            .unwrap();
        stream.flush().unwrap();
        let mut ping = [0_u8; 4];
        stream.read_exact(&mut ping).unwrap();
        stream.write_all(b"pong\r\n").unwrap();
        stream.flush().unwrap();
        (head, ping.to_vec())
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .build();
    let mut tunnel = client
        .connect_tunnel(
            &Proxy::http("127.0.0.1", address.port()),
            "origin.example",
            9418,
            Some(Duration::from_secs(3)),
        )
        .expect("tunnel opens");
    let mut greeting = [0_u8; 8];
    tunnel.read_exact(&mut greeting).expect("leftover bytes read");
    assert_eq!(&greeting, b"greeting");
    tunnel.write_all(b"ping").expect("tunnel write");
    tunnel.flush().expect("tunnel flush");
    let mut pong = [0_u8; 6];
    tunnel.read_exact(&mut pong).expect("tunnel read");
    assert_eq!(&pong, b"pong\r\n");
    let (head, ping) = proxy.join().expect("proxy joins");
    let text = String::from_utf8_lossy(&head);
    assert!(
        text.starts_with("CONNECT origin.example:9418 HTTP/1.1\r\n"),
        "CONNECT head was {text:?}"
    );
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("host: origin.example:9418"));
    assert!(!lower.contains("proxy-authorization"));
    assert_eq!(ping, b"ping");
}

#[test]
fn connect_tunnel_rejects_a_proxy_refusal_with_its_response() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nX-Proxy: refused\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
        head
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .build();
    let error = match client.connect_tunnel(
        &Proxy::http("127.0.0.1", address.port()),
        "origin.example",
        443,
        Some(Duration::from_secs(3)),
    ) {
        Ok(_) => panic!("a 403 CONNECT response must fail"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), ErrorKind::Proxy);
    let response: &ProxyResponse = error.proxy_response().expect("proxy response is kept");
    assert_eq!(response.status, 403);
    assert_eq!(
        response.headers.get("x-proxy").map(|value| value.as_bytes()),
        Some(&b"refused"[..])
    );
    let _ = proxy.join();
}

#[test]
fn connect_tunnel_rejects_an_invalid_target_authority_before_connecting() {
    let listener = sync_server::bind();
    let address = listener.local_addr().expect("listener address");
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .build();
    for host in [
        "",
        "origin.example\r\nProxy-Authorization: Basic Zm9yZ2Vk",
        "user@origin.example",
        "origin.example/path",
    ] {
        let error = match client.connect_tunnel(
            &Proxy::http("127.0.0.1", address.port()),
            host,
            443,
            Some(Duration::from_secs(3)),
        ) {
            Ok(_) => panic!("host {host:?} must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::InvalidTarget, "host {host:?}");
    }
    listener.set_nonblocking(true).unwrap();
    assert!(
        listener.accept().is_err(),
        "no proxy connection may open for an invalid target"
    );
}

#[test]
fn connect_tunnel_timeout_bounds_the_connect_exchange() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        // Never answer the CONNECT; wait for the client to give up.
        let mut sink = [0_u8; 16];
        while stream.read(&mut sink).unwrap_or(0) > 0 {}
        head
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .build();
    let error = match client.connect_tunnel(
        &Proxy::http("127.0.0.1", address.port()),
        "origin.example",
        443,
        Some(Duration::from_millis(100)),
    ) {
        Ok(_) => panic!("silent proxy must time out"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), ErrorKind::Timeout);
    let head = proxy.join().expect("proxy joins");
    assert!(String::from_utf8_lossy(&head).starts_with("CONNECT origin.example:443 "));
}

#[test]
fn tunnel_shutdown_from_another_thread_wakes_a_blocked_read() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        let mut sink = [0_u8; 16];
        while stream.read(&mut sink).unwrap_or(0) > 0 {}
        head
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .build();
    let mut tunnel = client
        .connect_tunnel(
            &Proxy::http("127.0.0.1", address.port()),
            "origin.example",
            443,
            Some(Duration::from_secs(3)),
        )
        .expect("tunnel opens");
    let shutdown = tunnel.shutdown_handle().expect("shutdown handle clones");
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            shutdown.shutdown().expect("shutdown interrupts the read");
        });
        let mut byte = [0_u8; 1];
        match tunnel.read(&mut byte) {
            Ok(0) => {}
            Ok(count) => panic!("shutdown wake read {count} bytes"),
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ),
                "unexpected read error {error:?}"
            ),
        }
    });
    assert!(started.elapsed() < Duration::from_secs(2));
    let head = proxy.join().expect("proxy joins");
    assert!(String::from_utf8_lossy(&head).starts_with("CONNECT origin.example:443 "));
}

#[test]
fn connect_tunnel_rejects_a_zero_timeout() {
    let client = Client::new();
    let error = match client.connect_tunnel(
        &Proxy::http("127.0.0.1", 1),
        "origin.example",
        443,
        Some(Duration::ZERO),
    ) {
        Ok(_) => panic!("zero timeout must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), ErrorKind::InvalidTimeout);
}

#[test]
fn connect_tunnel_times_out_waiting_for_a_silent_origin_and_closes_cleanly() {
    let (address, proxy) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return Vec::new();
        };
        let head = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        let mut sink = [0_u8; 16];
        while stream.read(&mut sink).unwrap_or(0) > 0 {}
        head
    });
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .unwrap()
        .build();
    let mut tunnel = client
        .connect_tunnel(
            &Proxy::http("127.0.0.1", address.port()),
            "origin.example",
            443,
            Some(Duration::from_secs(3)),
        )
        .expect("tunnel opens");
    tunnel
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut byte = [0_u8; 1];
    let error = tunnel.read(&mut byte).expect_err("silent origin times out");
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "unexpected read error {error:?}"
    );
    let shutdown = tunnel.shutdown_handle().expect("shutdown handle clones");
    shutdown.shutdown().expect("shutdown interrupts the proxy side");
    drop(tunnel);
    let head = proxy.join().expect("proxy joins");
    assert!(String::from_utf8_lossy(&head).starts_with("CONNECT origin.example:443 "));
}

#[test]
fn response_head_extension_preserves_the_received_status_line() {
    let (address, server) = serve_once(
        b"HTTP/1.1 500 Intentional Breakage\r\nContent-Length: 2\r\nX-Note: kept\r\n\r\nno",
    );
    let request = Request::builder()
        .uri(format!("http://{address}/repo/info/refs"))
        .body(Vec::new())
        .unwrap();
    let mut response = Client::new().request(request).expect("request succeeds");
    assert_eq!(response.status(), http::StatusCode::INTERNAL_SERVER_ERROR);
    let head = ResponseHead::from_response(&response).expect("response carries its received head");
    assert_eq!(head.status_line(), b"HTTP/1.1 500 Intentional Breakage");
    assert_eq!(head.reason_phrase(), Some(b"Intentional Breakage".as_slice()));
    assert_eq!(
        head.as_bytes(),
        b"HTTP/1.1 500 Intentional Breakage\r\nContent-Length: 2\r\nX-Note: kept\r\n\r\n"
    );
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"no");
    server.join().expect("server joins");
}

#[test]
fn response_head_extension_reports_a_status_line_without_a_reason_phrase() {
    let (address, server) = serve_once(b"HTTP/1.1 200\r\nContent-Length: 0\r\n\r\n");
    let request = Request::builder()
        .uri(format!("http://{address}/"))
        .body(Vec::new())
        .unwrap();
    let response = Client::new().request(request).expect("request succeeds");
    let head = ResponseHead::from_response(&response).expect("received head");
    assert_eq!(head.status_line(), b"HTTP/1.1 200");
    assert_eq!(head.reason_phrase(), None);
    assert_eq!(head.as_bytes(), b"HTTP/1.1 200\r\nContent-Length: 0\r\n\r\n");
    server.join().expect("server joins");
}

#[test]
fn response_head_extension_describes_only_the_final_response() {
    let (address, server) = serve_once(
        b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 418 Short And Stout\nContent-Length: 0\n\n",
    );
    let request = Request::builder()
        .uri(format!("http://{address}/"))
        .body(Vec::new())
        .unwrap();
    let response = Client::new().request(request).expect("request succeeds");
    assert_eq!(response.status(), http::StatusCode::IM_A_TEAPOT);
    let head = ResponseHead::from_response(&response).expect("received head");
    assert_eq!(head.status_line(), b"HTTP/1.1 418 Short And Stout");
    assert_eq!(head.reason_phrase(), Some(b"Short And Stout".as_slice()));
    assert_eq!(
        head.as_bytes(),
        b"HTTP/1.1 418 Short And Stout\nContent-Length: 0\n\n"
    );
    server.join().expect("server joins");
}

#[test]
fn response_head_extension_keeps_folded_lines_as_received() {
    let wire = b"HTTP/1.1 401 Unauthorized\nWWW-Authenticate: Digest\n realm=\"git\",\n\tnonce=\"abc\"\nContent-Length: 0\n\n";
    let (address, server) = serve_once(wire);
    let request = Request::builder()
        .uri(format!("http://{address}/"))
        .body(Vec::new())
        .unwrap();
    let response = Client::new().request(request).expect("request succeeds");
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()["www-authenticate"],
        "Digest realm=\"git\", nonce=\"abc\""
    );
    let head = ResponseHead::from_response(&response).expect("received head");
    assert_eq!(head.status_line(), b"HTTP/1.1 401 Unauthorized");
    assert_eq!(head.reason_phrase(), Some(b"Unauthorized".as_slice()));
    assert_eq!(head.as_bytes(), wire);
    server.join().expect("server joins");
}
