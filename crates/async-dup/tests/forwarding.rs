use async_dup::{Arc as Shared, Mutex};
use smol::prelude::*;
use smol::Async;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc as StdArc;
use std::task::{Context, Poll};

async fn echo_server(
    listener: Async<TcpListener>,
    bytes: usize,
    echoed: smol::channel::Sender<Vec<u8>>,
) {
    let (mut stream, _) = listener.accept().await.expect("server accepts");
    let mut buf = vec![0u8; bytes];
    stream.read_exact(&mut buf).await.expect("server reads");
    stream.write_all(&buf).await.expect("server writes");
    stream.flush().await.expect("server flushes");
    echoed.send(buf).await.expect("server reports");
}

#[test]
fn arc_forwards_reads_and_writes_across_cloned_handles() {
    smol::block_on(async {
        let listener = Async::<TcpListener>::bind(([127, 0, 0, 1], 0)).expect("bind");
        let address = listener.get_ref().local_addr().expect("address");
        let (echoed_tx, echoed_rx) = smol::channel::bounded(1);
        let server = smol::spawn(echo_server(listener, 4, echoed_tx));

        let stream = Async::<TcpStream>::connect(address)
            .await
            .expect("connect");
        let shared = Shared::new(stream);
        let writer = shared.clone();
        let reader = shared.clone();

        let writer_task = smol::spawn(async move {
            let mut writer = writer;
            writer.write_all(b"ping").await.expect("write");
            writer.flush().await.expect("flush");
        });
        let reader_task = smol::spawn(async move {
            let mut reader = reader;
            let mut buf = [0u8; 4];
            reader.read_exact(&mut buf).await.expect("read");
            buf
        });

        writer_task.await;
        assert_eq!(&reader_task.await, b"ping");
        assert_eq!(&echoed_rx.recv().await.expect("echo"), b"ping");
        server.await;
    });
}

#[test]
fn mutex_forwards_shared_reads_and_writes() {
    smol::block_on(async {
        let listener = Async::<TcpListener>::bind(([127, 0, 0, 1], 0)).expect("bind");
        let address = listener.get_ref().local_addr().expect("address");
        let (echoed_tx, echoed_rx) = smol::channel::bounded(1);
        let server = smol::spawn(echo_server(listener, 4, echoed_tx));

        let stream = Async::<TcpStream>::connect(address)
            .await
            .expect("connect");
        let shared = Mutex::new(stream);
        {
            let mut writer = &shared;
            writer.write_all(b"lock").await.expect("write");
            writer.flush().await.expect("flush");
        }
        let mut response = [0u8; 4];
        {
            let mut reader = &shared;
            reader.read_exact(&mut response).await.expect("read");
        }
        assert_eq!(&response, b"lock");
        assert_eq!(&echoed_rx.recv().await.expect("echo"), b"lock");
        server.await;
    });
}

struct ExclusiveWriter {
    stream: Async<TcpStream>,
    writing: StdArc<AtomicBool>,
}

impl AsyncWrite for ExclusiveWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        assert!(
            !self.writing.swap(true, Ordering::SeqCst),
            "two writers entered poll_write concurrently"
        );
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.writing.store(false, Ordering::SeqCst);
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn mutex_excludes_concurrent_writers_on_one_stream() {
    smol::block_on(async {
        let listener = Async::<TcpListener>::bind(([127, 0, 0, 1], 0)).expect("bind");
        let address = listener.get_ref().local_addr().expect("address");
        let (echoed_tx, echoed_rx) = smol::channel::bounded(1);
        let server = smol::spawn(echo_server(listener, 2, echoed_tx));

        let stream = Async::<TcpStream>::connect(address)
            .await
            .expect("connect");
        let shared = StdArc::new(Mutex::new(ExclusiveWriter {
            stream,
            writing: StdArc::new(AtomicBool::new(false)),
        }));
        let first = {
            let shared = StdArc::clone(&shared);
            smol::spawn(async move {
                let mut writer = &*shared;
                writer.write_all(b"a").await.expect("first write");
                writer.flush().await.expect("first flush");
            })
        };
        let second = {
            let shared = StdArc::clone(&shared);
            smol::spawn(async move {
                let mut writer = &*shared;
                writer.write_all(b"b").await.expect("second write");
                writer.flush().await.expect("second flush");
            })
        };
        first.await;
        second.await;

        let mut response = [0u8; 2];
        {
            let mut guard = shared.lock();
            let reader = &mut guard.stream;
            reader.read_exact(&mut response).await.expect("read");
        }
        response.sort_unstable();
        assert_eq!(&response, b"ab");
        let mut echoed = echoed_rx.recv().await.expect("echo");
        echoed.sort_unstable();
        assert_eq!(&echoed, b"ab");
        server.await;
    });
}
