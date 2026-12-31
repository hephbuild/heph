#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! A remote cache served by a loaded backend plugin: the shipped `heph` loads
//! the shipped `aws` cdylib with `dlopen`, and the plugin serves an `s3://`
//! cache against a loopback S3 this file runs.
//!
//! `crates/e2e` drives backends registered in-process, which never cross the
//! plugin protocol. Only here do these cross it: a blob's path, the future of a
//! cancelled transfer, the host's stall watchdog around a transfer it does not
//! run itself, and the type of a failure.

mod common;

use common::{BASE_CONFIG, Dist, Workspace, describe};
use sha2::Digest as _;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The bucket every request addresses.
const BUCKET: &str = "bucket";

/// Objects at least this long are the blobs a stalling fake holds back, and
/// the most of one it sends before it stops. Manifests and logs are far
/// smaller and are always served.
const STALL_FROM: usize = 1 << 20;

/// The big target's output. It is over the part size of a multipart upload, so
/// its upload is a multipart one.
const BIG_LEN: usize = 12 << 20;

/// How the fake answers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// As S3 would.
    #[default]
    Serve,
    /// As S3 would, except that a GET of a blob sends its headers and its
    /// first [`STALL_FROM`] bytes (the first time; nothing after that) and
    /// then nothing more, holding the connection open.
    Stall,
    /// Every request refused with S3's 403 `InvalidAccessKeyId`.
    Deny,
}

#[derive(Default)]
struct State {
    mode: Mode,
    objects: BTreeMap<String, Vec<u8>>,
    uploads: HashMap<String, (String, BTreeMap<u32, Vec<u8>>)>,
    next_upload: u64,
    /// Multipart uploads completed.
    multipart: usize,
    /// `METHOD target` of every request, in arrival order.
    requests: Vec<String>,
    /// Every request's `Authorization` header (empty when it had none).
    authorizations: Vec<String>,
    /// Blob GETs held open.
    stalled: usize,
    /// Bytes of held blobs sent before the stall.
    sent_before_stall: usize,
}

/// A loopback S3: path-style requests to one bucket, enough of the API for
/// what object_store's S3 client sends a cache (GET, HEAD, PUT, a multipart
/// upload, ListObjectsV2). It checks no signature. One thread per connection,
/// one request per connection (every response says `connection: close`).
struct FakeS3 {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl FakeS3 {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake S3");
        let port = listener.local_addr().expect("local addr").port();
        let state = Arc::new(Mutex::new(State::default()));
        let served = Arc::clone(&state);
        std::thread::spawn(move || {
            for sock in listener.incoming().flatten() {
                let state = Arc::clone(&served);
                std::thread::spawn(move || serve(sock, &state));
            }
        });
        Self { port, state }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake s3 state")
    }

    fn set_mode(&self, mode: Mode) {
        self.state().mode = mode;
    }

    /// The `caches:` section naming this fake, `extra` appended to the cache.
    fn caches(&self, extra: &str) -> String {
        format!(
            "caches:\n  remote:\n    uri: s3://{BUCKET}/heph\n    endpoint: http://127.0.0.1:{}\n    \
             region: us-east-1\n    read: true\n{extra}",
            self.port
        )
    }

    /// A cache that reads and writes, signed with [`Shared::workspace`]'s
    /// `//auth:cache`: a cache that writes needs a credential.
    fn signed(&self) -> String {
        self.caches("    write: true\n    credential: //auth:cache\n")
    }

    /// A cache that only reads, naming no credential: its requests go out
    /// unsigned.
    fn read_only(&self) -> String {
        self.caches("    write: false\n")
    }

    fn requests(&self) -> Vec<String> {
        self.state().requests.clone()
    }

    /// What the fake holds and was asked, for an assertion message.
    fn report(&self) -> String {
        s3_report(&self.state())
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

enum Reply {
    Full(&'static str, Vec<(&'static str, String)>, Vec<u8>),
    /// Headers announcing `len` bytes, then `head`, then nothing.
    Stall {
        len: usize,
        head: Vec<u8>,
    },
}

fn serve(mut sock: TcpStream, state: &Mutex<State>) {
    let Some(req) = read_request(&mut sock) else {
        return;
    };
    match handle(&req, state) {
        Reply::Full(status, headers, body) => {
            let mut head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
            for (k, v) in &headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            if !headers.iter().any(|(k, _)| *k == "content-length") {
                head.push_str(&format!("content-length: {}\r\n", body.len()));
            }
            head.push_str("\r\n");
            // The client may have hung up. That is not a failure of the fake.
            let _closed = sock.write_all(head.as_bytes());
            if req.method != "HEAD" {
                let _closed = sock.write_all(&body);
            }
            let _closed = sock.flush();
        }
        Reply::Stall { len, head } => {
            let headers = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nlast-modified: {LAST_MODIFIED}\r\n\
                 etag: \"stalled-{len}\"\r\n\r\n"
            );
            let _closed = sock.write_all(headers.as_bytes());
            let _closed = sock.write_all(&head);
            let _closed = sock.flush();
            state.lock().expect("fake s3 state").sent_before_stall += head.len();
            // Held, never answered further, for longer than any test here.
            std::thread::sleep(Duration::from_secs(600));
        }
    }
}

fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = sock.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    };
    let head = String::from_utf8(buf.get(..head_end)?.to_vec()).ok()?;
    let mut body = buf.get(head_end + 4..)?.to_vec();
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
    while body.len() < len {
        let n = sock.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(chunk.get(..n)?);
    }
    body.truncate(len);
    Some(Request {
        method,
        target,
        headers,
        body,
    })
}

/// `s` with its `%XX` escapes decoded.
fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex: String = bytes.by_ref().take(2).map(char::from).collect();
            out.push(u8::from_str_radix(&hex, 16).expect("a percent escape"));
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).expect("a UTF-8 request target")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const LAST_MODIFIED: &str = "Thu, 01 Jan 2026 00:00:00 GMT";

fn xml(status: &'static str, body: String) -> Reply {
    Reply::Full(
        status,
        vec![("content-type", "application/xml".to_owned())],
        body.into_bytes(),
    )
}

fn not_found() -> Reply {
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

fn handle(req: &Request, state: &Mutex<State>) -> Reply {
    let mut st = state.lock().expect("fake s3 state");
    st.requests.push(format!("{} {}", req.method, req.target));
    st.authorizations
        .push(req.header("authorization").unwrap_or_default().to_owned());
    if st.mode == Mode::Deny {
        return xml(
            "403 Forbidden",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InvalidAccessKeyId</Code>\
             <Message>The AWS Access Key Id you provided does not exist in our records.\
             </Message></Error>"
                .to_owned(),
        );
    }
    let (path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
    let query: HashMap<String, String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    let path = percent_decode(path.trim_start_matches('/'));
    let (bucket, key) = path.split_once('/').unwrap_or((&path, ""));
    if bucket != BUCKET {
        return xml(
            "404 Not Found",
            "<Error><Code>NoSuchBucket</Code></Error>".to_owned(),
        );
    }
    match (req.method.as_str(), key.is_empty()) {
        ("GET", true) => list(&st, query.get("prefix").map_or("", String::as_str)),
        ("GET", false) if st.mode == Mode::Stall => match st.objects.get(key) {
            Some(data) if data.len() >= STALL_FROM => {
                let len = data.len();
                let head = if st.stalled == 0 {
                    data.get(..STALL_FROM).unwrap_or_default().to_vec()
                } else {
                    Vec::new()
                };
                st.stalled += 1;
                Reply::Stall { len, head }
            }
            Some(data) => object(data, true),
            None => not_found(),
        },
        ("GET" | "HEAD", false) => match st.objects.get(key) {
            Some(data) => object(data, req.method == "GET"),
            None => not_found(),
        },
        ("PUT", false) => match (query.get("uploadId"), query.get("partNumber")) {
            (Some(upload), Some(part)) => {
                let part: u32 = part.parse().expect("part number");
                let Some((_, parts)) = st.uploads.get_mut(upload) else {
                    return not_found();
                };
                parts.insert(part, req.body.clone());
                Reply::Full("200 OK", vec![("etag", etag(&req.body))], Vec::new())
            }
            _ => {
                let tag = etag(&req.body);
                st.objects.insert(key.to_owned(), req.body.clone());
                Reply::Full("200 OK", vec![("etag", tag)], Vec::new())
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
                     <Bucket>{BUCKET}</Bucket><Key>{}</Key><UploadId>{id}</UploadId>\
                     </InitiateMultipartUploadResult>",
                    xml_escape(key)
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
            st.multipart += 1;
            xml(
                "200 OK",
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUploadResult>\
                     <Bucket>{BUCKET}</Bucket><Key>{}</Key><ETag>{tag}</ETag>\
                     </CompleteMultipartUploadResult>",
                    xml_escape(key)
                ),
            )
        }
        ("DELETE", false) => {
            match query.get("uploadId") {
                Some(upload) => drop(st.uploads.remove(upload)),
                None => drop(st.objects.remove(key)),
            }
            Reply::Full("204 No Content", Vec::new(), Vec::new())
        }
        _ => xml(
            "400 Bad Request",
            "<Error><Code>NotImplemented</Code></Error>".to_owned(),
        ),
    }
}

fn object(data: &[u8], with_body: bool) -> Reply {
    Reply::Full(
        "200 OK",
        vec![
            ("content-length", data.len().to_string()),
            ("last-modified", LAST_MODIFIED.to_owned()),
            ("etag", etag(data)),
        ],
        if with_body { data.to_vec() } else { Vec::new() },
    )
}

fn list(st: &State, prefix: &str) -> Reply {
    let contents: String = st
        .objects
        .iter()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, v)| {
            format!(
                "<Contents><Key>{}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified>\
                 <ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
                xml_escape(k),
                etag(v),
                v.len()
            )
        })
        .collect();
    xml(
        "200 OK",
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult>\
             <Name>{BUCKET}</Name><Prefix>{}</Prefix><MaxKeys>1000</MaxKeys>\
             <IsTruncated>false</IsTruncated>{contents}</ListBucketResult>",
            xml_escape(prefix)
        ),
    )
}

/// What every workspace of a test shares, so that each one's targets have the
/// same definitions, and so the same cache keys: the big output's bytes, the
/// files the targets count their runs in, and the `aws` plugin's manifest.
struct Shared {
    dir: tempfile::TempDir,
    /// The hex sha256 of the big output.
    big_sum: String,
}

impl Shared {
    fn new() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        // Incompressible, so the blob stays over the multipart threshold
        // whatever the artifact's encoding.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let big: Vec<u8> = (0..BIG_LEN)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes().first().copied().unwrap_or_default()
            })
            .collect();
        std::fs::write(dir.path().join("big.bin"), &big)?;
        Ok(Self {
            dir,
            big_sum: hex::encode(sha2::Sha256::digest(&big)),
        })
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// How many times target `name` ran, across every workspace.
    fn built(&self, name: &str) -> usize {
        std::fs::read_to_string(self.path().join(format!("{name}-built")))
            .map_or(0, |s| s.lines().count())
    }

    /// A workspace with the `aws` plugin, `caches` and the fixture's targets:
    /// `big` (a 12 MiB output), `empty` (a 0-byte output),
    /// and `check`, never cached, which verifies both; and `//auth:cache`, a
    /// credential yielding a key pair whose id is [`KEY_ID`].
    fn workspace(&self, dist: &Dist, caches: &str) -> anyhow::Result<Workspace> {
        let ws = Workspace::new()?;
        ws.config(&format!(
            "{BASE_CONFIG}{}{caches}",
            dist.plugin_entry(self.path(), "aws")?
        ))?;
        ws.write(
            "auth/BUILD",
            &format!(
                r#"
target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "printf '{{\"access_key_id\":\"{KEY_ID}\",\"secret_access_key\":\"s\"}}'"],
           fields = {{"access_key_id": "access_key_id", "secret_access_key": "secret_access_key"}},
       )],
       present = {{"env": {{"K": "${{access_key_id}}"}}}})
"#
            ),
        )?;
        ws.write(
            "p/BUILD",
            &format!(
                r#"
target(name = "big", driver = "bash", out = "big.bin",
       run = "echo x >> '{shared}/big-built'; cp '{shared}/big.bin' $OUT")
target(name = "empty", driver = "bash", out = "empty",
       run = "echo x >> '{shared}/empty-built'; : > $OUT")
target(name = "check", driver = "bash", cache = False, out = [],
       deps = {{"big": ":big", "empty": ":empty"}},
       run = "s=$(sha256sum < $SRC_BIG); [ \"${{s%% *}}\" = '{sum}' ] && [ ! -s $SRC_EMPTY ]")
"#,
                shared = self.path().display(),
                sum = self.big_sum,
            ),
        )?;
        Ok(ws)
    }
}

/// An ambient AWS identity in the command's environment. The plugin ignores
/// it: a cache that names no credential sends unsigned requests, and one that
/// names one signs with its credential alone, which
/// `a_dlopened_backend_round_trips` checks.
fn with_ambient_keys(mut cmd: std::process::Command) -> std::process::Command {
    cmd.env("AWS_ACCESS_KEY_ID", "AKIDAMBIENTBINE2E")
        .env("AWS_SECRET_ACCESS_KEY", "heph-e2e");
    cmd
}

fn run(ws: &Workspace, dist: &Dist, args: &[&str]) -> anyhow::Result<std::process::Output> {
    let child = with_ambient_keys(ws.cmd(dist, args))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    common::wait_output(child, common::RUN_DEADLINE)
}

/// Every download temp (`*.blob`) under `root`.
fn temps(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => dirs.push(path),
                Ok(_) if path.extension().is_some_and(|e| e == "blob") => found.push(path),
                _ => {}
            }
        }
    }
    found
}

/// Populate the fake from one workspace: `check` builds `big` and `empty`,
/// whose outputs are uploaded, signed.
fn populate(shared: &Shared, dist: &Dist, s3: &FakeS3) -> anyhow::Result<()> {
    let ws = shared.workspace(dist, &s3.signed())?;
    let out = run(&ws, dist, &["run", "//p:check"])?;
    assert!(out.status.success(), "{}\n{}", describe(&out), s3.report());
    assert_eq!((shared.built("big"), shared.built("empty")), (1, 1));
    Ok(())
}

/// The loaded `aws` cdylib writes a multipart blob and the archive of a 0-byte
/// output, and answers an existence probe. It lists both and reads them back
/// into a workspace that never built them. A transfer cancelled mid-blob leaves
/// no download temp behind.
///
/// No heph command writes a 0-byte *object* (a blob is an archive, a
/// manifest is never empty), so only the plugin's own test,
/// `the_backend_round_trips_across_the_seam`, covers that case.
#[test]
fn a_dlopened_backend_round_trips() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let s3 = FakeS3::start();
    let shared = Shared::new()?;

    // Write: a blob over the part size goes up in parts.
    populate(&shared, &dist, &s3)?;
    {
        let st = s3.state();
        assert!(st.multipart >= 1, "no multipart upload\n{}", s3_report(&st));
        assert!(
            st.objects.values().any(|v| v.len() >= BIG_LEN),
            "the big blob is not stored whole\n{}",
            s3_report(&st)
        );
        // The writing cache signs with its credential, never with the AWS
        // identity the environment carries.
        assert!(
            st.authorizations
                .iter()
                .all(|a| a.contains(&format!("Credential={KEY_ID}/"))),
            "a credentialed cache signed with another key: {:?}",
            st.authorizations
        );
    }
    let signed = s3.state().authorizations.len();

    // Exists: the latency probe is a HEAD. The reading cache names no
    // credential (a cache that only reads needs none).
    let ws = shared.workspace(&dist, &s3.read_only())?;
    let out = run(&ws, &dist, &["tool", "cache", "measure-latency"])?;
    assert!(out.status.success(), "{}\n{}", describe(&out), s3.report());
    assert!(
        s3.requests().iter().any(|r| r.starts_with("HEAD ")),
        "the probe never reached the store\n{}",
        s3.report()
    );

    // Read and list: a fresh workspace gets both outputs from the remote, and
    // `check` verifies their bytes.
    let out = run(&ws, &dist, &["run", "//p:check"])?;
    assert!(out.status.success(), "{}\n{}", describe(&out), s3.report());
    assert_eq!(
        (shared.built("big"), shared.built("empty")),
        (1, 1),
        "an output was rebuilt, not read from the remote\n{}",
        s3.report()
    );
    assert!(
        s3.requests().iter().any(|r| r.contains("list-type=2")),
        "no listing\n{}",
        s3.report()
    );
    // The cache names no credential: its requests are unsigned, though the
    // environment carries an AWS identity.
    {
        let st = s3.state();
        let unsigned = st.authorizations.get(signed..).unwrap_or_default();
        assert!(
            !unsigned.is_empty() && unsigned.iter().all(String::is_empty),
            "an uncredentialed cache signed: {unsigned:?}"
        );
    }

    // Cancel mid-transfer: the big blob's download stalls after its first
    // bytes have landed in the temp; a Ctrl-C then ends the run, and the temp
    // goes with it.
    s3.set_mode(Mode::Stall);
    let ws = shared.workspace(&dist, &s3.read_only())?;
    let child = with_ambient_keys(ws.cmd(&dist, &["run", "//p:check"]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    common::wait_until(
        "the big blob's first bytes to reach the download temp",
        Duration::from_secs(120),
        || {
            s3.state().sent_before_stall > 0
                && temps(ws.root())
                    .iter()
                    .any(|t| std::fs::metadata(t).is_ok_and(|m| m.len() > 0))
        },
    );
    common::signal(i32::try_from(child.id())?, libc::SIGINT);
    let out = common::wait_output(child, Duration::from_secs(30))?;
    assert_eq!(out.status.code(), Some(130), "a cancel\n{}", describe(&out));
    assert_eq!(
        temps(ws.root()),
        Vec::<PathBuf>::new(),
        "a cancelled download left its temp\n{}",
        describe(&out)
    );
    Ok(())
}

fn s3_report(st: &State) -> String {
    let sizes: Vec<(&String, usize)> = st.objects.iter().map(|(k, v)| (k, v.len())).collect();
    format!(
        "objects: {sizes:?}\nmultipart: {}\nrequests: {:#?}",
        st.multipart, st.requests
    )
}

/// The host fails a download whose file stops growing, also when the plugin
/// runs the transfer. A blob that stops arriving is then a miss within the
/// bound, the target is built here instead, and the temp is gone. Without the
/// bound, the plugin's own client would retry the stalled read for up to half
/// an hour.
#[test]
fn inactivity_bound_survives_the_seam() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let s3 = FakeS3::start();
    let shared = Shared::new()?;
    populate(&shared, &dist, &s3)?;

    s3.set_mode(Mode::Stall);
    let ws = shared.workspace(&dist, &s3.read_only())?;
    let started = Instant::now();
    let out = run(&ws, &dist, &["run", "//p:check"])?;
    let took = started.elapsed();
    assert!(out.status.success(), "{}\n{}", describe(&out), s3.report());
    assert!(
        s3.state().stalled >= 1,
        "the blob was never asked for\n{}",
        s3.report()
    );
    assert_eq!(
        shared.built("big"),
        2,
        "the stalled blob must be built here instead\n{}",
        describe(&out)
    );
    // The bound is a minute without growth, polled every 5s; the rest is
    // slack for a loaded runner, far under the client's own retry budget.
    assert!(
        took < Duration::from_secs(180),
        "the stalled download held the run for {took:?}\n{}",
        describe(&out)
    );
    assert_eq!(
        temps(ws.root()),
        Vec::<PathBuf>::new(),
        "{}",
        describe(&out)
    );
    Ok(())
}

/// The key id the credential yields, which the fake sees in each signature.
const KEY_ID: &str = "AKIDHEPHBINE2E";

/// A 403 from the store reaches heph typed as a refused credential. heph
/// disables the cache for the run and names the credential's sign-in command (a
/// generic failure names none). It sends nothing more to the cache, so the
/// build's output is not uploaded, and the build goes on without it. The
/// request was signed with the credential's material, which heph gave to the
/// plugin.
#[test]
fn an_auth_failure_crosses_typed_and_disables_with_the_remedy() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let s3 = FakeS3::start();
    s3.set_mode(Mode::Deny);
    let shared = Shared::new()?;
    let ws = shared.workspace(&dist, &s3.signed())?;
    let out = ws.run(&dist, &["run", "//p:empty"])?;
    assert!(out.status.success(), "{}\n{}", describe(&out), s3.report());
    assert_eq!(shared.built("empty"), 1, "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("heph auth login //auth:cache"),
        "the warning must name the credential's sign-in\n{}\n{}",
        describe(&out),
        s3.report()
    );
    let st = s3.state();
    assert!(!st.requests.is_empty(), "{}", s3_report(&st));
    assert!(
        !st.requests.iter().any(|r| r.starts_with("PUT ")),
        "a disabled cache was written to\n{}",
        s3_report(&st)
    );
    assert!(
        st.authorizations
            .iter()
            .all(|a| a.contains(&format!("Credential={KEY_ID}/"))),
        "every request is signed with the credential's key: {:?}",
        st.authorizations
    );
    Ok(())
}

/// An `s3://` cache in a workspace that does not load the `aws` plugin
/// stops only the commands that use a cache. `--help`, `heph version` and
/// `heph tool config-schema` build no engine; `heph query` and `heph auth status`
/// build one that leaves the cache out with a warning. `heph run`, which
/// would use it, refuses to start and prints the plugin entry to add.
#[test]
fn a_missing_backend_plugin_does_not_block_commands_that_use_no_cache() -> anyhow::Result<()> {
    let dist = Dist::locate();
    let ws = Workspace::new()?;
    ws.config(&format!(
        "{BASE_CONFIG}caches:\n  remote:\n    uri: s3://{BUCKET}/heph\n    read: true\n    write: true\n"
    ))?;
    ws.write(
        "p/BUILD",
        r#"target(name = "t", driver = "bash", out = "t", run = ": > $OUT")"#,
    )?;

    for args in [
        &["--help"][..],
        &["version"],
        &["tool", "config-schema"],
        &["auth", "status"],
    ] {
        let out = run(&ws, &dist, args)?;
        assert!(out.status.success(), "heph {args:?}\n{}", describe(&out));
    }

    let out = run(&ws, &dist, &["query", "//p:t"])?;
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("//p:t"),
        "{}",
        describe(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("remote cache `remote` (s3://) skipped"),
        "the cache is left out silently\n{}",
        describe(&out)
    );

    let out = run(&ws, &dist, &["run", "//p:t"])?;
    assert!(!out.status.success(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("plugins:"),
        "the refusal names no plugin entry\n{}",
        describe(&out)
    );
    Ok(())
}

/// For each shipped cloud plugin, `heph validate` passes with the plugin's entry
/// in `plugins:`, and without it is refused with an error that names the scheme.
/// It is a strict command that makes no remote call. It passes only if the
/// loaded cdylib exports its backend and the host registers the scheme it
/// declares. The store opens at the first remote call, so a cache that only
/// reads needs no credential and no network here.
///
/// The same cache is refused when it writes and has no `credential:`. That
/// happens only if the host also received the material kinds the backend takes.
#[test]
fn each_cloud_plugin_serves_its_scheme_to_a_strict_command() -> anyhow::Result<()> {
    let dist = Dist::locate();
    for (plugin, uri) in [
        ("aws", format!("s3://{BUCKET}/heph")),
        ("gcp", "gs://bucket/heph".to_owned()),
        ("azure", "az://container/heph".to_owned()),
    ] {
        let scheme = uri.split_once("://").map_or("", |(s, _)| s);
        // Read-only: a cache that writes needs a credential (below).
        let caches =
            format!("caches:\n  remote:\n    uri: {uri}\n    read: true\n    write: false\n");

        let ws = Workspace::new()?;
        ws.write(
            "p/BUILD",
            r#"target(name = "t", driver = "bash", out = "t", run = ": > $OUT")"#,
        )?;

        let entry = dist.plugin_entry(ws.root(), plugin)?;
        ws.config(&format!("{BASE_CONFIG}{entry}{caches}"))?;
        let out = run(&ws, &dist, &["validate"])?;
        assert!(
            out.status.success(),
            "{plugin}: validate with the plugin\n{}",
            describe(&out)
        );

        // The same cache, writing with no `credential:`, is refused, and the
        // error names the material kinds the backend takes.
        ws.config(&format!(
            "{BASE_CONFIG}{entry}caches:\n  remote:\n    uri: {uri}\n    read: true\n"
        ))?;
        let out = run(&ws, &dist, &["validate"])?;
        assert!(
            !out.status.success(),
            "{plugin}: an unsigned writing cache\n{}",
            describe(&out)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("has `write: true` but no `credential:`")
                && stderr.contains("material as `credential:`"),
            "{plugin}: the refusal is not the unsigned write's\n{}",
            describe(&out)
        );

        ws.config(&format!("{BASE_CONFIG}{caches}"))?;
        let out = run(&ws, &dist, &["validate"])?;
        assert!(
            !out.status.success(),
            "{plugin}: validate without the plugin\n{}",
            describe(&out)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("`{scheme}://`"))
                && stderr.contains("no configured plugin provides"),
            "{plugin}: the refusal is not the missing plugin's\n{}",
            describe(&out)
        );
    }
    Ok(())
}
