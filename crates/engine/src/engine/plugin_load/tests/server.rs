//! A local HTTP/1.1 server for the loader tests: each path answers from its
//! list in order, the last answer repeating; an unrouted path gets a 404.
//! It records every request's path, and the most connections it held open at
//! once.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
pub(super) enum Resp {
    Body(Vec<u8>),
    Status(&'static str),
    /// A 302 to this path on the same server.
    Redirect(&'static str),
}

pub(super) struct Server {
    pub(super) base: String,
    shared: Arc<Shared>,
}

struct Shared {
    routes: Mutex<HashMap<String, VecDeque<Resp>>>,
    hits: Mutex<Vec<String>>,
    open: AtomicUsize,
    peak: AtomicUsize,
    down: AtomicBool,
    delay: Duration,
}

pub(super) fn serve(routes: Vec<(&str, Vec<Resp>)>) -> Server {
    serve_slow(routes, Duration::ZERO)
}

/// [`serve`], holding each answer back by `delay`.
pub(super) fn serve_slow(routes: Vec<(&str, Vec<Resp>)>, delay: Duration) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let shared = Arc::new(Shared {
        routes: Mutex::new(
            routes
                .into_iter()
                .map(|(path, answers)| (path.to_owned(), answers.into()))
                .collect(),
        ),
        hits: Mutex::default(),
        open: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        down: AtomicBool::new(false),
        delay,
    });
    let accepting = Arc::clone(&shared);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let shared = Arc::clone(&accepting);
            std::thread::spawn(move || answer(&shared, stream));
        }
    });
    Server { base, shared }
}

fn answer(shared: &Shared, mut s: TcpStream) {
    let open = shared.open.fetch_add(1, Ordering::SeqCst) + 1;
    shared.peak.fetch_max(open, Ordering::SeqCst);
    let mut req = Vec::new();
    let mut buf = [0u8; 4096];
    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => req.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&req);
    let path = head.split(' ').nth(1).unwrap_or("").to_owned();
    let resp = if shared.down.load(Ordering::SeqCst) {
        Resp::Status("503 Service Unavailable")
    } else {
        let mut routes = shared.routes.lock().expect("routes");
        match routes.get_mut(&path) {
            Some(q) if q.len() > 1 => q.pop_front().expect("answer"),
            Some(q) => q.front().cloned().expect("answer"),
            None => Resp::Status("404 Not Found"),
        }
    };
    // Recorded before answering, so a client that has its answer sees it.
    shared.hits.lock().expect("hits").push(path);
    std::thread::sleep(shared.delay);
    let _ = match resp {
        Resp::Body(body) => write!(
            s,
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .and_then(|()| s.write_all(&body)),
        Resp::Status(status) => write!(
            s,
            "HTTP/1.1 {status}\r\ncontent-length: 4\r\nconnection: close\r\n\r\nnope"
        ),
        Resp::Redirect(to) => write!(
            s,
            "HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        ),
    };
    shared.open.fetch_sub(1, Ordering::SeqCst);
}

impl Server {
    pub(super) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Requests for `path` so far.
    pub(super) fn hits(&self, path: &str) -> usize {
        self.shared
            .hits
            .lock()
            .expect("hits")
            .iter()
            .filter(|p| *p == path)
            .count()
    }

    /// Requests so far, any path.
    pub(super) fn total(&self) -> usize {
        self.shared.hits.lock().expect("hits").len()
    }

    /// The most requests answered at once.
    pub(super) fn peak(&self) -> usize {
        self.shared.peak.load(Ordering::SeqCst)
    }

    /// From now on every request gets a 503: the host is gone.
    pub(super) fn go_down(&self) {
        self.shared.down.store(true, Ordering::SeqCst);
    }
}
