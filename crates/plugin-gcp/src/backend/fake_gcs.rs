//! A GCS XML API on loopback, in memory: enough of it for object_store's GCS
//! client to get, head, put, list and multipart-upload objects. One request per
//! connection (`connection: close`), no signatures checked; the
//! `Authorization` header of each request is recorded, and a private bucket
//! ([`State::private`]) refuses a request without one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// What the server holds and saw.
#[derive(Debug, Default)]
pub(super) struct State {
    /// Object name (bucket excluded) to bytes.
    pub objects: BTreeMap<String, Vec<u8>>,
    /// Upload id to its parts, by part number.
    uploads: BTreeMap<String, BTreeMap<u32, Vec<u8>>>,
    /// Parts uploaded, over every multipart upload.
    pub parts: usize,
    /// Each request's `Authorization` header, empty when absent.
    pub auth: Vec<String>,
    /// Each request's method and target, as it was sent.
    pub targets: Vec<String>,
    /// A private bucket: a request with no `Authorization` header is
    /// answered 401, as GCS answers an anonymous one.
    pub private: bool,
    /// The status every request is answered with, when set. The body quotes
    /// the request's target.
    pub always: Option<&'static str>,
}

/// A running fake: its base URL, to set as the store's `base_url`.
pub(super) struct FakeGcs {
    pub base_url: String,
    pub state: Arc<Mutex<State>>,
}

impl FakeGcs {
    pub(super) async fn start(bucket: &'static str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let state = Arc::clone(&shared);
                tokio::spawn(async move { serve(sock, bucket, &state).await });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
        }
    }

    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake gcs state")
    }
}

/// One parsed request.
struct Request {
    method: String,
    target: String,
    path: String,
    query: BTreeMap<String, String>,
    auth: String,
    body: Vec<u8>,
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    };
    let head = String::from_utf8(buf.get(..head_end)?.to_vec()).ok()?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_owned();
    let target = start.next()?;
    let mut len = 0usize;
    let mut auth = String::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            len = value.trim().parse().ok()?;
        } else if name.eq_ignore_ascii_case("authorization") {
            value.trim().clone_into(&mut auth);
        }
    }
    let mut body = buf.get(head_end..)?.to_vec();
    while body.len() < len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(chunk.get(..n)?);
    }
    let url = url::Url::parse(&format!("http://fake{target}")).ok()?;
    Some(Request {
        method,
        target: target.to_owned(),
        path: url.path().to_owned(),
        query: url.query_pairs().into_owned().collect(),
        auth,
        body,
    })
}

/// The response to send: status line, extra headers, body.
type Response = (&'static str, Vec<(&'static str, String)>, Vec<u8>);

async fn serve(mut sock: TcpStream, bucket: &str, state: &Mutex<State>) {
    let Some(req) = read_request(&mut sock).await else {
        return;
    };
    let (status, headers, body) = respond(&req, bucket, state);
    let mut resp = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n",
        if req.method == "HEAD" {
            headers
                .iter()
                .find_map(|(k, v)| (*k == "x-size").then(|| v.clone()))
                .unwrap_or_else(|| "0".to_owned())
        } else {
            body.len().to_string()
        }
    );
    for (name, value) in headers.iter().filter(|(k, _)| *k != "x-size") {
        resp.push_str(&format!("{name}: {value}\r\n"));
    }
    resp.push_str("\r\n");
    let mut out = resp.into_bytes();
    if req.method != "HEAD" {
        out.extend_from_slice(&body);
    }
    let _closed = sock.write_all(&out).await;
    let _closed = sock.shutdown().await;
}

const LAST_MODIFIED: &str = "Thu, 01 Jan 2026 00:00:00 GMT";

fn object_headers(size: usize) -> Vec<(&'static str, String)> {
    vec![
        ("last-modified", LAST_MODIFIED.to_owned()),
        ("etag", "\"e\"".to_owned()),
        ("x-size", size.to_string()),
    ]
}

fn respond(req: &Request, bucket: &str, state: &Mutex<State>) -> Response {
    let mut st = state.lock().expect("fake gcs state");
    st.auth.push(req.auth.clone());
    st.targets.push(format!("{} {}", req.method, req.target));
    if let Some(status) = st.always {
        return (status, Vec::new(), req.target.clone().into_bytes());
    }
    if st.private && req.auth.is_empty() {
        let body = "<Error><Code>AccessDenied</Code><Message>Anonymous caller does not have \
                    storage.objects.get access.</Message></Error>";
        return ("401 Unauthorized", Vec::new(), body.as_bytes().to_vec());
    }
    let bucket_root = format!("/{bucket}");
    if req.path == bucket_root && req.method == "GET" {
        return list(&st, req.query.get("prefix").map_or("", String::as_str));
    }
    let Some(name) = req.path.strip_prefix(&format!("{bucket_root}/")) else {
        return ("404 Not Found", Vec::new(), Vec::new());
    };
    // The client percent-encodes the whole object name, `/` included.
    let name = percent_decode(name);
    let etag = vec![("etag", "\"e\"".to_owned())];
    match (req.method.as_str(), req.query.get("uploadId")) {
        ("GET" | "HEAD", None) => match st.objects.get(&name) {
            Some(bytes) => ("200 OK", object_headers(bytes.len()), bytes.clone()),
            None => ("404 Not Found", Vec::new(), Vec::new()),
        },
        ("PUT", None) => {
            st.objects.insert(name, req.body.clone());
            ("200 OK", etag, Vec::new())
        }
        ("POST", None) if req.query.contains_key("uploads") => {
            let id = format!("u{}", st.uploads.len());
            st.uploads.insert(id.clone(), BTreeMap::new());
            let xml = format!(
                "<InitiateMultipartUploadResult><UploadId>{id}</UploadId>\
                 </InitiateMultipartUploadResult>"
            );
            ("200 OK", Vec::new(), xml.into_bytes())
        }
        ("PUT", Some(id)) => {
            let part: u32 = req
                .query
                .get("partNumber")
                .and_then(|n| n.parse().ok())
                .unwrap_or_default();
            let id = id.clone();
            st.parts += 1;
            st.uploads
                .entry(id)
                .or_default()
                .insert(part, req.body.clone());
            ("200 OK", vec![("etag", format!("\"p{part}\""))], Vec::new())
        }
        ("POST", Some(id)) => {
            let parts = st.uploads.remove(id).unwrap_or_default();
            st.objects
                .insert(name, parts.into_values().flatten().collect());
            let xml = "<CompleteMultipartUploadResult><ETag>\"e\"</ETag>\
                       </CompleteMultipartUploadResult>";
            ("200 OK", Vec::new(), xml.as_bytes().to_vec())
        }
        ("DELETE", _) => {
            st.objects.remove(&name);
            ("204 No Content", Vec::new(), Vec::new())
        }
        _ => ("400 Bad Request", Vec::new(), Vec::new()),
    }
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        let decoded = (b == b'%')
            .then(|| {
                let hex = [bytes.next()?, bytes.next()?];
                u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()
            })
            .flatten();
        out.push(decoded.unwrap_or(b));
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `ListObjectsV2` without a delimiter: every object under `prefix`.
fn list(st: &State, prefix: &str) -> Response {
    let mut xml = String::from("<ListBucketResult>");
    for (name, bytes) in st.objects.range(prefix.to_owned()..) {
        if !name.starts_with(prefix) {
            break;
        }
        xml.push_str(&format!(
            "<Contents><Key>{name}</Key><Size>{}</Size>\
             <LastModified>2026-01-01T00:00:00.000Z</LastModified>\
             <ETag>\"e\"</ETag></Contents>",
            bytes.len()
        ));
    }
    xml.push_str("</ListBucketResult>");
    ("200 OK", Vec::new(), xml.into_bytes())
}
