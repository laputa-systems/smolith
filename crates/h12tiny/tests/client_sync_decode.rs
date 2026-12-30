#![cfg(all(feature = "client-sync", feature = "decode"))]

use std::io::{Read, Write};
use std::time::Duration;

use h12tiny::client_sync::{Client, ErrorKind, ResponseHead};
use http::Request;

#[path = "support/sync_server.rs"]
mod sync_server;

const DATA: &[u8] = b"hello gzip world\nhello gzip world\nhello gzip world\nhello gzip world\n";
const GZIP: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9,
    0x57, 0x48, 0xaf, 0xca, 0x2c, 0x50, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0xe1, 0xca, 0x20, 0x5d,
    0x00, 0x00, 0x85, 0x8f, 0xfc, 0xca, 0x44, 0x00, 0x00, 0x00,
];
const DEFLATE: &[u8] = &[
    0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0x48, 0xaf, 0xca, 0x2c, 0x50, 0x28, 0xcf,
    0x2f, 0xca, 0x49, 0xe1, 0xca, 0x20, 0x5d, 0x00, 0x00, 0x68, 0xa1, 0x19, 0x01,
];

fn read_head(stream: &mut std::net::TcpStream) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let count = stream.read(&mut byte).unwrap();
        assert_ne!(count, 0);
        head.push(byte[0]);
    }
    head
}

fn serve_response(response: Vec<u8>) -> (u16, sync_server::Server<()>) {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return;
        };
        read_head(&mut stream);
        stream.write_all(&response).unwrap();
        stream.flush().unwrap();
    });
    (address.port(), server)
}

fn get(port: u16, client: &Client) -> Result<http::Response<h12tiny::client_sync::ResponseBody>, h12tiny::client_sync::Error> {
    let request = Request::builder()
        .uri(format!("http://127.0.0.1:{port}/encoded"))
        .body(Vec::new())
        .unwrap();
    client.request_with_timeout(request, Some(Duration::from_secs(3)))
}

fn fixed_response(encoding: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn chunked_response(encoding: &str, body: &[u8], chunk_size: usize) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: {encoding}\r\nTransfer-Encoding: chunked\r\n\r\n"
    )
    .into_bytes();
    for chunk in body.chunks(chunk_size) {
        response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        response.extend_from_slice(chunk);
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b"0\r\n\r\n");
    response
}

#[test]
fn gzip_and_deflate_bodies_decode_across_fixed_and_chunked_framing() {
    let client = Client::builder().decode_content(true).build();
    for (encoding, compressed, chunked) in [
        ("gzip", GZIP, false),
        ("x-gzip", GZIP, true),
        ("deflate", DEFLATE, false),
        ("deflate", DEFLATE, true),
    ] {
        let response = if chunked {
            chunked_response(encoding, compressed, 5)
        } else {
            fixed_response(encoding, compressed)
        };
        let (port, server) = serve_response(response);
        let mut response = get(port, &client).expect("encoded response succeeds");
        assert_eq!(response.status(), 200);
        assert!(response.headers().get("content-encoding").is_none());
        assert!(response.headers().get("content-length").is_none());
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).unwrap();
        assert_eq!(body, DATA, "encoding {encoding} chunked {chunked}");
        assert!(response.body().is_complete());
        server.join().unwrap();
    }
}

#[test]
fn decoding_is_off_by_default_and_identity_stays_raw() {
    let (port, server) = serve_response(fixed_response("gzip", GZIP));
    let mut response = get(port, &Client::new()).expect("raw response succeeds");
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, GZIP);
    server.join().unwrap();

    let (port, server) = serve_response(fixed_response("identity", DATA));
    let mut response = get(port, &Client::builder().decode_content(true).build()).unwrap();
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, DATA);
    server.join().unwrap();
}

#[test]
fn decoded_response_keeps_the_received_head_with_its_encoding_header() {
    let (port, server) = serve_response(fixed_response("gzip", GZIP));
    let response = get(port, &Client::builder().decode_content(true).build())
        .expect("encoded response succeeds");
    assert!(response.headers().get("content-encoding").is_none());
    let head = ResponseHead::from_response(&response).expect("received head");
    assert_eq!(head.status_line(), b"HTTP/1.1 200 OK");
    assert_eq!(head.reason_phrase(), Some(b"OK".as_slice()));
    let expected = format!(
        "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
        GZIP.len()
    );
    assert_eq!(head.as_bytes(), expected.as_bytes());
    drop(response);
    server.join().unwrap();
}

#[test]
fn truncated_compressed_stream_fails_instead_of_completing() {
    let truncated = &GZIP[..GZIP.len() - 4];
    let (port, server) = serve_response(fixed_response("gzip", truncated));
    let client = Client::builder().decode_content(true).build();
    let mut response = get(port, &client).expect("headers succeed");
    let mut body = Vec::new();
    let error = response
        .body_mut()
        .read_to_end(&mut body)
        .expect_err("truncated gzip must not complete");
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    assert!(!response.body().is_complete());
    server.join().unwrap();
}

#[test]
fn corrupt_compressed_stream_and_trailing_data_fail() {
    let client = Client::builder().decode_content(true).build();
    let (port, server) = serve_response(fixed_response("gzip", &[0, 0, 0, 0]));
    let mut response = get(port, &client).expect("headers succeed");
    let mut body = Vec::new();
    let error = response
        .body_mut()
        .read_to_end(&mut body)
        .expect_err("corrupt gzip must fail");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(!response.body().is_complete());
    let second = response
        .body_mut()
        .read(&mut [0_u8; 4])
        .expect_err("a failed decoder stays failed");
    assert_eq!(second.kind(), std::io::ErrorKind::InvalidData);
    server.join().unwrap();

    let mut trailing = GZIP.to_vec();
    trailing.extend_from_slice(b"junk");
    let (port, server) = serve_response(fixed_response("gzip", &trailing));
    let mut response = get(port, &client).expect("headers succeed");
    let mut body = Vec::new();
    let error = response
        .body_mut()
        .read_to_end(&mut body)
        .expect_err("trailing bytes after the stream must fail");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    server.join().unwrap();
}

#[test]
fn decoded_body_releases_a_keep_alive_connection_only_after_stream_end() {
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return String::new();
        };
        read_head(&mut stream);
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            GZIP.len()
        )
        .into_bytes();
        response.extend_from_slice(GZIP);
        stream.write_all(&response).unwrap();
        stream.flush().unwrap();
        let second = read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecond")
            .unwrap();
        stream.flush().unwrap();
        String::from_utf8_lossy(&second).into_owned()
    });
    let port = address.port();
    let client = Client::builder()
        .keep_alive(Duration::from_secs(3))
        .unwrap()
        .decode_content(true)
        .build();
    let mut first = get(port, &client).expect("decoded response succeeds");
    let mut body = Vec::new();
    first.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, DATA);
    assert!(first.body().is_complete());
    drop(first);
    let mut second = get(port, &client).expect("reused connection succeeds");
    let mut body = Vec::new();
    second.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"second");
    let second_head = server.join().unwrap();
    assert!(second_head.starts_with("GET /encoded HTTP/1.1\r\n"), "{second_head:?}");
}

#[test]
fn read_timeout_does_not_poison_the_compressed_body_decoder() {
    let (release, wait_release) = std::sync::mpsc::channel::<()>();
    let split = 8;
    let (address, server) = sync_server::spawn(sync_server::bind(), move |listener, stop| {
        let Some(mut stream) = sync_server::accept(&listener, &stop) else {
            return;
        };
        read_head(&mut stream);
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            GZIP.len()
        )
        .into_bytes();
        response.extend_from_slice(&GZIP[..split]);
        stream.write_all(&response).unwrap();
        stream.flush().unwrap();
        if wait_release.recv().is_ok() {
            stream.write_all(&GZIP[split..]).unwrap();
            stream.flush().unwrap();
        }
    });
    let port = address.port();
    let client = Client::builder().decode_content(true).build();
    let mut response = get(port, &client).expect("headers arrive");
    response
        .body_mut()
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut body = Vec::new();
    let error = response
        .body_mut()
        .read_to_end(&mut body)
        .expect_err("partial compressed body times out");
    assert!(
        matches!(
            error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ),
        "{error:?}"
    );
    assert!(!response.body().is_complete());
    release.send(()).unwrap();
    response.body_mut().set_read_timeout(None).unwrap();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, DATA);
    assert!(response.body().is_complete());
    server.join().unwrap();
}

#[test]
fn multiple_content_encodings_fail_when_decoding_is_enabled() {
    let (port, server) = serve_response(fixed_response("gzip, deflate", GZIP));
    let client = Client::builder().decode_content(true).build();
    let error = get(port, &client).expect_err("multiple encodings must fail");
    assert_eq!(error.kind(), ErrorKind::UnsupportedContentEncoding);
    server.join().unwrap();
}

#[test]
fn unsupported_content_encoding_fails_when_decoding_is_enabled() {
    let (port, server) = serve_response(fixed_response("br", b"compressed"));
    let client = Client::builder().decode_content(true).build();
    let error = get(port, &client).expect_err("unknown encoding must fail");
    assert_eq!(error.kind(), ErrorKind::UnsupportedContentEncoding);
    server.join().unwrap();

    let (port, server) = serve_response(fixed_response("br", b"compressed"));
    let mut response = get(port, &Client::new()).expect("raw default accepts any encoding");
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"compressed");
    server.join().unwrap();
}
