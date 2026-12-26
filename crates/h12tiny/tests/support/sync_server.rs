#![allow(dead_code)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct Server<T> {
    address: SocketAddr,
    handle: Option<JoinHandle<T>>,
    stop: Arc<AtomicBool>,
}

impl<T> Server<T> {
    pub fn join(mut self) -> thread::Result<T> {
        let handle = self.handle.take().expect("server already joined");
        handle.join()
    }
}

impl<T> Drop for Server<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").expect("listener binds")
}

pub fn spawn<T, F>(listener: TcpListener, serve: F) -> (SocketAddr, Server<T>)
where
    T: Send + 'static,
    F: FnOnce(TcpListener, Arc<AtomicBool>) -> T + Send + 'static,
{
    let address = listener.local_addr().expect("listener address");
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = thread::spawn(move || serve(listener, thread_stop));
    (
        address,
        Server {
            address,
            handle: Some(handle),
            stop,
        },
    )
}

pub fn accept(listener: &TcpListener, stop: &AtomicBool) -> Option<TcpStream> {
    loop {
        let (stream, _) = listener.accept().ok()?;
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        return Some(stream);
    }
}
