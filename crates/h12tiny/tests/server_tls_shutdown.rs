#![cfg(all(feature = "server", feature = "http1", feature = "tls"))]

mod support;

use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};
use std::time::Duration;

use async_net::{TcpListener, TcpStream};
use futures_channel::oneshot;
use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
use futures_rustls::{TlsAcceptor, TlsConnector};
use futures_util::future::{self, Either};
use h12tiny::runtime::BoxExecutor;
use h12tiny::server::conn::auto;
use http::Response;
use hyper::service::service_fn;
use support::{FullBody, SmolExecutor, fixture_client_config, fixture_server_config};

type ServerTls = futures_rustls::server::TlsStream<TcpStream>;
type ClientTls = futures_rustls::client::TlsStream<TcpStream>;

async fn bounded<F: Future>(future: F) -> F::Output {
    match future::select(Box::pin(future), async_io::Timer::after(Duration::from_secs(2))).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => panic!("connection operation did not complete"),
    }
}

async fn tls_pair(alpn: Option<&[u8]>) -> (ServerTls, ClientTls) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let protocols = alpn.into_iter().map(<[u8]>::to_vec).collect::<Vec<_>>();
    let mut server_config = fixture_server_config();
    server_config.alpn_protocols = protocols.clone();
    let mut client_config = fixture_client_config();
    client_config.alpn_protocols = protocols;
    let server = async move {
        let (stream, _) = listener.accept().await.unwrap();
        TlsAcceptor::from(Arc::new(server_config)).accept(stream).await.unwrap()
    };
    let client = async move {
        let stream = TcpStream::connect(address).await.unwrap();
        TlsConnector::from(Arc::new(client_config))
            .connect(rustls::pki_types::ServerName::try_from("localhost").unwrap(), stream)
            .await.unwrap()
    };
    bounded(future::join(server, client)).await
}

#[test]
fn tls_setup_deadline_releases_a_silent_handshake_and_keeps_an_established_stream() {
    smol::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (error_tx, error_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = smol::spawn(async move {
            let error_tx = Mutex::new(Some(error_tx));
            let mut config = fixture_server_config();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            h12tiny::server::serve_tls(
                listener,
                TlsAcceptor::from(Arc::new(config)),
                service_fn(|_| async {
                    async_io::Timer::after(Duration::from_millis(200)).await;
                    Ok::<_, Infallible>(Response::new(FullBody::from_static(b"ok")))
                }),
                BoxExecutor::new(SmolExecutor),
            )
            .setup_timeout(Duration::from_millis(50))
            .unwrap()
            .max_connections(1)
            .on_connection_error(move |error| {
                if let Some(error_tx) = error_tx.lock().unwrap().take() {
                    let _ = error_tx.send(error);
                }
            })
            .shutdown_on(shutdown_rx)
            .await
            .unwrap();
        });

        let silent = TcpStream::connect(address).await.unwrap();
        let error = match future::select(
            Box::pin(error_rx),
            Box::pin(async_io::Timer::after(Duration::from_secs(2))),
        )
        .await
        {
            Either::Left((result, _)) => result.expect("setup error was dropped"),
            Either::Right(_) => panic!("silent TLS handshake was not timed out"),
        };
        let timed_out = error
            .downcast_ref::<std::io::Error>()
            .expect("setup timeout is an IO error");
        assert_eq!(timed_out.kind(), std::io::ErrorKind::TimedOut);
        drop(silent);

        let stream = TcpStream::connect(address).await.unwrap();
        let mut peer = TlsConnector::from(Arc::new(fixture_client_config()))
            .connect(
                rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                stream,
            )
            .await
            .unwrap();
        peer.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        peer.flush().await.unwrap();
        let mut response = [0_u8; 128];
        let read = match future::select(
            Box::pin(peer.read(&mut response)),
            Box::pin(async_io::Timer::after(Duration::from_secs(2))),
        )
        .await
        {
            Either::Left((result, _)) => result.unwrap(),
            Either::Right(_) => panic!("established TLS stream ended with the setup deadline"),
        };
        assert!(response[..read].windows(2).any(|window| window == b"ok"), "response: {:?}", &response[..read]);

        drop(peer);
        shutdown_tx.send(()).unwrap();
        server.await;
    });
}

#[test]
fn cleartext_silent_connection_releases_slot_after_setup_timeout() {
    smol::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (error_tx, error_rx) = oneshot::channel();
        let rejected = Arc::new(AtomicUsize::new(0));
        let hook = rejected.clone();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = smol::spawn(async move {
            let error_tx = Mutex::new(Some(error_tx));
            h12tiny::server::serve(
                listener,
                service_fn(|_| async {
                    Ok::<_, Infallible>(Response::new(FullBody::from_static(b"ok")))
                }),
                BoxExecutor::new(SmolExecutor),
            )
            .setup_timeout(Duration::from_millis(50))
            .unwrap()
            .max_connections(1)
            .on_connection_rejected(move || {
                hook.fetch_add(1, Ordering::SeqCst);
            })
            .on_connection_error(move |error| {
                if let Some(tx) = error_tx.lock().unwrap().take() {
                    let _ = tx.send(error);
                }
            })
            .shutdown_on(shutdown_rx)
            .await
            .unwrap();
        });

        let silent = TcpStream::connect(address).await.unwrap();
        let error = bounded(error_rx).await.expect("silent connection setup error");
        let timed_out = error
            .downcast_ref::<std::io::Error>()
            .expect("setup timeout is an IO error");
        assert_eq!(timed_out.kind(), std::io::ErrorKind::TimedOut);
        drop(silent);

        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let mut response = Vec::new();
        bounded(client.read_to_end(&mut response)).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert_eq!(rejected.load(Ordering::SeqCst), 0);

        shutdown_tx.send(()).unwrap();
        bounded(server).await;
    });
}

#[test]
fn tls_builder_serves_http11_and_missing_alpn() {
    smol::block_on(async {
        for protocol in [Some(b"http/1.1".as_slice()), None] {
            let (tls, mut peer) = tls_pair(protocol).await;
            let connection = auto::Builder::new(BoxExecutor::new(SmolExecutor))
                .http1_only()
                .serve_tls_connection(tls, service_fn(|_| async {
                    Ok::<_, Infallible>(Response::new(FullBody::from_static(b"served")))
                }))
                .unwrap();
            let server = smol::spawn(connection);
            peer.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
            peer.flush().await.unwrap();
            let mut response = Vec::new();
            bounded(peer.read_to_end(&mut response)).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200"));
            assert!(response.windows(6).any(|window| window == b"served"));
            bounded(server).await.unwrap();
        }
    });
}

#[test]
fn tls_builder_refuses_h2_alpn() {
    smol::block_on(async {
        let (tls, _peer) = tls_pair(Some(b"h2")).await;
        let result = auto::Builder::new(BoxExecutor::new(SmolExecutor))
            .http1_only()
            .serve_tls_connection(tls, service_fn(|_| async {
                Ok::<_, Infallible>(Response::new(FullBody::empty()))
            }));
        let error = match result { Err(error) => error, Ok(_) => panic!("h2 ALPN was served") };
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::Unsupported);
    });
}


