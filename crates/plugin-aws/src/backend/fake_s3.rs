//! A loopback S3 for the backend's round trips: path-style requests to one
//! bucket, enough of the API for what object_store's S3 client sends a cache
//! (GET, HEAD, PUT, a multipart upload, ListObjectsV2). It checks no
//! signature; it records each request's `Authorization` and
//! `X-Amz-Security-Token` headers so a test can see which identity signed it,
//! and a private bucket ([`FakeS3::set_private`]) refuses an unsigned
//! request.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// The bucket every request addresses.
pub(super) const BUCKET: &str = "bucket";

#[derive(Default)]
struct State {
    objects: BTreeMap<String, Vec<u8>>,
    uploads: HashMap<String, (String, BTreeMap<u32, Vec<u8>>)>,
    next_upload: u64,
    /// `METHOD target` of every request, in arrival order.
    requests: Vec<String>,
    /// Every request's `Authorization` header (empty when it had none).
    authorizations: Vec<String>,
    /// Every request's `X-Amz-Security-Token` header (empty when it had
    /// none).
    tokens: Vec<String>,
    /// A private bucket: a request with no `Authorization` header and no
    /// presigned `X-Amz-Signature` is answered 403, as S3 answers an
    /// anonymous one.
    private: bool,
}

/// A running fake. The server lives as long as the test's runtime.
#[derive(Clone)]
pub(super) struct FakeS3 {
    pub(super) endpoint: String,
    state: Arc<Mutex<State>>,
}

impl FakeS3 {
    pub(super) async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(Mutex::new(State::default()));
        let served = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(serve(sock, Arc::clone(&served)));
            }
        });
        Self {
            endpoint: format!("http://{addr}"),
            state,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake s3 state")
    }

    /// The stored object at `key` (bucket-relative).
    pub(super) fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.state().objects.get(key).cloned()
    }

    /// Store `data` at `key` (bucket-relative), as an earlier upload would.
    pub(super) fn put_object(&self, key: &str, data: &[u8]) {
        self.state().objects.insert(key.to_owned(), data.to_vec());
    }

    pub(super) fn requests(&self) -> Vec<String> {
        self.state().requests.clone()
    }

    pub(super) fn authorizations(&self) -> Vec<String> {
        self.state().authorizations.clone()
    }

    pub(super) fn security_tokens(&self) -> Vec<String> {
        self.state().tokens.clone()
    }

    /// Make the bucket private: an unsigned request is refused.
    pub(super) fn set_private(&self) {
        self.state().private = true;
    }
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One request per connection: every response says `connection: close`.
async fn serve(mut sock: TcpStream, state: Arc<Mutex<State>>) {
    let Some(req) = read_request(&mut sock).await else {
        return;
    };
    let (status, headers, body) = handle(&req, &state);
    let mut head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
    for (k, v) in &headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !headers.iter().any(|(k, _)| *k == "content-length") {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let _closed = sock.write_all(head.as_bytes()).await;
    if req.method != "HEAD" {
        let _closed = sock.write_all(&body).await;
    }
    let _closed = sock.shutdown().await;
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    };
    let head = String::from_utf8(buf.get(..head_end)?.to_vec()).ok()?;
    let mut rest = buf.get(head_end + 4..)?.to_vec();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    while rest.len() < len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        rest.extend_from_slice(chunk.get(..n)?);
    }
    rest.truncate(len);
    Some(Request {
        method,
        target,
        headers,
        body: rest,
    })
}

type Response = (&'static str, Vec<(&'static str, String)>, Vec<u8>);

const LAST_MODIFIED: &str = "Thu, 01 Jan 2026 00:00:00 GMT";

fn xml(status: &'static str, body: String) -> Response {
    (
        status,
        vec![("content-type", "application/xml".to_owned())],
        body.into_bytes(),
    )
}

fn not_found() -> Response {
    xml(
        "404 Not Found",
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>NoSuchKey</Code>\
         <Message>The specified key does not exist.</Message></Error>"
            .to_owned(),
    )
}

fn etag(data: &[u8]) -> String {
    format!(
        "\"{:x}-{}\"",
        data.iter().map(|b| u64::from(*b)).sum::<u64>(),
        data.len()
    )
}

fn handle(req: &Request, state: &Mutex<State>) -> Response {
    let mut st = state.lock().expect("fake s3 state");
    st.requests.push(format!("{} {}", req.method, req.target));
    let authorization = req.header("authorization").unwrap_or_default();
    st.authorizations.push(authorization.to_owned());
    st.tokens.push(
        req.header("x-amz-security-token")
            .unwrap_or_default()
            .to_owned(),
    );
    let url = url::Url::parse(&format!("http://fake{}", req.target)).expect("request target");
    let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if st.private && authorization.is_empty() && !query.contains_key("X-Amz-Signature") {
        return xml(
            "403 Forbidden",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>AccessDenied</Code>\
             <Message>Access Denied</Message></Error>"
                .to_owned(),
        );
    }
    let path = url.path().trim_start_matches('/');
    let (bucket, key) = path.split_once('/').unwrap_or((path, ""));
    if bucket != BUCKET {
        return xml(
            "404 Not Found",
            "<Error><Code>NoSuchBucket</Code></Error>".to_owned(),
        );
    }
    match (req.method.as_str(), key.is_empty()) {
        ("GET", true) => list(&st, query.get("prefix").map_or("", String::as_str)),
        ("GET" | "HEAD", false) => match st.objects.get(key) {
            Some(data) => (
                "200 OK",
                vec![
                    ("content-length", data.len().to_string()),
                    ("last-modified", LAST_MODIFIED.to_owned()),
                    ("etag", etag(data)),
                ],
                if req.method == "GET" {
                    data.clone()
                } else {
                    Vec::new()
                },
            ),
            None => not_found(),
        },
        ("PUT", false) => match (query.get("uploadId"), query.get("partNumber")) {
            (Some(upload), Some(part)) => {
                let part: u32 = part.parse().expect("part number");
                let Some((_, parts)) = st.uploads.get_mut(upload) else {
                    return not_found();
                };
                parts.insert(part, req.body.clone());
                ("200 OK", vec![("etag", etag(&req.body))], Vec::new())
            }
            _ => {
                let tag = etag(&req.body);
                st.objects.insert(key.to_owned(), req.body.clone());
                ("200 OK", vec![("etag", tag)], Vec::new())
            }
        },
        ("POST", false) if query.contains_key("uploads") => {
            st.next_upload += 1;
            let id = format!("upload-{}", st.next_upload);
            st.uploads
                .insert(id.clone(), (key.to_owned(), BTreeMap::new()));
            xml(
                "200 OK",
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><InitiateMultipartUploadResult>\
                     <Bucket>{BUCKET}</Bucket><Key>{key}</Key><UploadId>{id}</UploadId>\
                     </InitiateMultipartUploadResult>"
                ),
            )
        }
        ("POST", false) => {
            let Some((target, parts)) = query.get("uploadId").and_then(|u| st.uploads.remove(u))
            else {
                return not_found();
            };
            let data: Vec<u8> = parts.into_values().flatten().collect();
            let tag = etag(&data);
            st.objects.insert(target, data);
            xml(
                "200 OK",
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUploadResult>\
                     <Bucket>{BUCKET}</Bucket><Key>{key}</Key><ETag>{tag}</ETag>\
                     </CompleteMultipartUploadResult>"
                ),
            )
        }
        ("DELETE", false) => {
            match query.get("uploadId") {
                Some(upload) => drop(st.uploads.remove(upload)),
                None => drop(st.objects.remove(key)),
            }
            ("204 No Content", Vec::new(), Vec::new())
        }
        _ => xml(
            "400 Bad Request",
            "<Error><Code>NotImplemented</Code></Error>".to_owned(),
        ),
    }
}

fn list(st: &State, prefix: &str) -> Response {
    let contents: String = st
        .objects
        .iter()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, v)| {
            format!(
                "<Contents><Key>{k}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified>\
                 <ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                etag(v),
                v.len()
            )
        })
        .collect();
    xml(
        "200 OK",
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult>\
             <Name>{BUCKET}</Name><Prefix>{prefix}</Prefix><MaxKeys>1000</MaxKeys>\
             <IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
        ),
    )
}
