//! Byte encoding for a `prepare` call crossing the plugin ABI.
//!
//! A plugin cdylib links its **own** copy of this crate, so its runner registry
//! is empty however many hosts the host binary installed — statics are not
//! shared across a dylib boundary. The plugin is therefore handed a handle back
//! to the host's registry at load time (`heph_plugin_set_runner_host`), and a
//! `prepare` from a plugin driver travels over it.
//!
//! Why bytes rather than a stabby struct: the payload is mostly `OsString`, and
//! the whole point of `SpecRewrite` holding `OsString` is that a program name,
//! an argument or an environment value may not be UTF-8. A struct of
//! `SVec<SVec<u8>>` would say the same thing with more ABI surface to freeze, so
//! the ABI method is one `SVec<u8>` in, one out, and the shape lives here where
//! both sides of the seam can see it.
//!
//! Both sides link *different copies* of this module. That is sound because the
//! format is frozen alongside `ABI_SEMVER`: a plugin built against a different
//! ABI is rejected at load, before anything is encoded.
//!
//! Unix-only, like the rest of the crate — the supported targets are three unix
//! triples, and `OsStrExt` is how an `OsString` becomes bytes without a lossy
//! round-trip through `String`.

use crate::client::{ClientEndpoint, ClientRoute};
use crate::{PrepareOutcome, SpecRewrite};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

/// A `prepare` as it crosses the seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareRequest {
    pub request_id: String,
    /// The runner target's address, formatted (`//pkg:name`).
    pub addr: String,
    pub rewrite: SpecRewrite,
    /// The target runs on a terminal — `registry::RunnerCtx::tty`.
    pub tty: bool,
}

/// The reply. An error crosses as a protobuf-encoded `plugin.v1.Error`, the
/// shape every error crosses the plugin seam in; to this crate it is opaque
/// bytes, which the receiver decodes as it decodes any wire error (its
/// typed error as itself, its frames one for one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareReply {
    Ok {
        rewrite: SpecRewrite,
        supplies_environment: bool,
    },
    Err(Vec<u8>),
}

/// One `prepare` on a **plugin-exported runner**, crossing the seam the other
/// way: the host asks the plugin, where [`PrepareRequest`] has the plugin ask
/// the host.
///
/// It carries what `registry::RunnerCtx` carries, minus the cancellation token
/// — a cdylib runs in this process, so dropping the returned future is what
/// stops the work, and a second cancellation path would be one more thing to
/// keep in sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerRequest {
    /// The runner target's address, for diagnostics.
    pub addr: String,
    /// The environment digest the runner target declared. A runner keyed on
    /// this is what makes a pool entry survive across execs and re-key when the
    /// environment moves.
    pub fingerprint: String,
    /// The runner-specific half of `runner.json`, still unparsed — the plugin
    /// owns its own config shape, exactly as it would in-process.
    pub config_json: String,
    pub rewrite: SpecRewrite,
    /// The target runs on a terminal — `registry::RunnerCtx::tty`.
    pub tty: bool,
}

/// The reply. `supplies_environment` is not here: it is a separate sync ABI
/// method, constant per runner rather than per exec. An error crosses as an
/// encoded `plugin.v1.Error`, as [`PrepareReply::Err`]'s does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerReply {
    Ok(SpecRewrite),
    Err(Vec<u8>),
}

impl RunnerRequest {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        put(&mut out, self.addr.as_bytes());
        put(&mut out, self.fingerprint.as_bytes());
        put(&mut out, self.config_json.as_bytes());
        put_rewrite(&mut out, &self.rewrite);
        out.push(u8::from(self.tty));
        out
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<Self> {
        let mut r = Reader::new(buf);
        Ok(Self {
            addr: r.string()?,
            fingerprint: r.string()?,
            config_json: r.string()?,
            rewrite: read_rewrite(&mut r)?,
            tty: r.bool()?,
        })
    }
}

/// One `route_to_client` on a plugin-exported runner: the runner's context,
/// as [`RunnerRequest`] carries it, and the endpoint. The answer crosses as an
/// encoded [`ClientRoute`] ([`encode_route`]/[`decode_route`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRequest {
    pub addr: String,
    pub fingerprint: String,
    pub config_json: String,
    pub endpoint: ClientEndpoint,
}

/// The endpoint kinds as they cross: a tag byte, then its fields. A tag the
/// reader does not know is an error, which each side turns into
/// [`ClientRoute::Unreachable`]: an endpoint or an answer one side cannot
/// read never reads as reachable.
const ENDPOINT_LOOPBACK: u8 = 1;
const ENDPOINT_HELPER_SOCKET: u8 = 2;
const ROUTE_UNREACHABLE: u8 = 0;
const ROUTE_DIRECT: u8 = 1;

impl RouteRequest {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        put(&mut out, self.addr.as_bytes());
        put(&mut out, self.fingerprint.as_bytes());
        put(&mut out, self.config_json.as_bytes());
        match &self.endpoint {
            ClientEndpoint::Loopback(addr) => {
                out.push(ENDPOINT_LOOPBACK);
                put(&mut out, addr.to_string().as_bytes());
            }
            ClientEndpoint::HelperSocket { path, command } => {
                out.push(ENDPOINT_HELPER_SOCKET);
                put(&mut out, path.as_os_str().as_bytes());
                put(&mut out, command.as_os_str().as_bytes());
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<Self> {
        let mut r = Reader::new(buf);
        let addr = r.string()?;
        let fingerprint = r.string()?;
        let config_json = r.string()?;
        let endpoint = match r.take(1)?.first().copied() {
            Some(ENDPOINT_LOOPBACK) => {
                let s = r.string()?;
                ClientEndpoint::Loopback(
                    s.parse()
                        .map_err(|e| anyhow::anyhow!("endpoint address {s:?}: {e}"))?,
                )
            }
            Some(ENDPOINT_HELPER_SOCKET) => ClientEndpoint::HelperSocket {
                path: r.path()?,
                command: r.path()?,
            },
            other => anyhow::bail!("unknown client endpoint kind {other:?}"),
        };
        Ok(Self {
            addr,
            fingerprint,
            config_json,
            endpoint,
        })
    }
}

/// A [`ClientRoute`] as it crosses.
#[must_use]
pub fn encode_route(route: &ClientRoute) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    match route {
        ClientRoute::Direct => out.push(ROUTE_DIRECT),
        ClientRoute::Unreachable { reason } => {
            out.push(ROUTE_UNREACHABLE);
            put(&mut out, reason.as_bytes());
        }
    }
    out
}

/// [`encode_route`]'s bytes back. An unknown tag is an error: the caller
/// reads it as unreachable.
pub fn decode_route(buf: &[u8]) -> anyhow::Result<ClientRoute> {
    let mut r = Reader::new(buf);
    match r.take(1)?.first().copied() {
        Some(ROUTE_DIRECT) => Ok(ClientRoute::Direct),
        Some(ROUTE_UNREACHABLE) => Ok(ClientRoute::Unreachable {
            reason: r.string()?,
        }),
        other => anyhow::bail!("unknown client route kind {other:?}"),
    }
}

impl RunnerReply {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        match self {
            Self::Ok(rewrite) => {
                out.push(1);
                put_rewrite(&mut out, rewrite);
            }
            Self::Err(error) => {
                out.push(0);
                put(&mut out, error);
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<Self> {
        let mut r = Reader::new(buf);
        if r.bool()? {
            Ok(Self::Ok(read_rewrite(&mut r)?))
        } else {
            Ok(Self::Err(r.bytes()?.to_vec()))
        }
    }
}

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    // Length-prefixed, so a value containing any byte — including NUL — round
    // trips. `u32` is ample: the largest field here is an argv entry, bounded by
    // `ARG_MAX` long before it reaches 4 GiB.
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_os(out: &mut Vec<u8>, s: &OsString) {
    put(out, s.as_bytes());
}

fn put_u32(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, at: 0 }
    }

    fn take(&mut self, n: usize) -> anyhow::Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .ok_or_else(|| anyhow::anyhow!("exec-runner wire: length overflow"))?;
        let slice = self
            .buf
            .get(self.at..end)
            .ok_or_else(|| anyhow::anyhow!("exec-runner wire: truncated frame"))?;
        self.at = end;
        Ok(slice)
    }

    fn u32(&mut self) -> anyhow::Result<usize> {
        let raw: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_e| anyhow::anyhow!("exec-runner wire: short length prefix"))?;
        Ok(u32::from_le_bytes(raw) as usize)
    }

    fn bytes(&mut self) -> anyhow::Result<&'a [u8]> {
        let n = self.u32()?;
        self.take(n)
    }

    fn os(&mut self) -> anyhow::Result<OsString> {
        Ok(OsString::from_vec(self.bytes()?.to_vec()))
    }

    fn string(&mut self) -> anyhow::Result<String> {
        String::from_utf8(self.bytes()?.to_vec())
            .map_err(|e| anyhow::anyhow!("exec-runner wire: field is not utf8: {e}"))
    }

    fn path(&mut self) -> anyhow::Result<PathBuf> {
        Ok(PathBuf::from(self.os()?))
    }

    fn bool(&mut self) -> anyhow::Result<bool> {
        Ok(self.take(1)?.first().copied().unwrap_or(0) != 0)
    }
}

fn put_rewrite(out: &mut Vec<u8>, r: &SpecRewrite) {
    put(out, r.program.as_os_str().as_bytes());
    put_u32(out, r.args.len());
    for a in &r.args {
        put_os(out, a);
    }
    put_u32(out, r.env.len());
    for (k, v) in &r.env {
        put_os(out, k);
        put_os(out, v);
    }
    put(out, r.cwd.as_os_str().as_bytes());
}

fn read_rewrite(r: &mut Reader<'_>) -> anyhow::Result<SpecRewrite> {
    let program = r.path()?;
    let n = r.u32()?;
    let mut args = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        args.push(r.os()?);
    }
    let n = r.u32()?;
    let mut env = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let k = r.os()?;
        let v = r.os()?;
        env.push((k, v));
    }
    let cwd = r.path()?;
    Ok(SpecRewrite {
        program,
        args,
        env,
        cwd,
    })
}

impl PrepareRequest {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        put(&mut out, self.request_id.as_bytes());
        put(&mut out, self.addr.as_bytes());
        put_rewrite(&mut out, &self.rewrite);
        out.push(u8::from(self.tty));
        out
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<Self> {
        let mut r = Reader::new(buf);
        Ok(Self {
            request_id: r.string()?,
            addr: r.string()?,
            rewrite: read_rewrite(&mut r)?,
            tty: r.bool()?,
        })
    }
}

impl PrepareReply {
    #[must_use]
    pub fn ok(outcome: PrepareOutcome) -> Self {
        Self::Ok {
            rewrite: outcome.rewrite,
            supplies_environment: outcome.supplies_environment,
        }
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        match self {
            Self::Ok {
                rewrite,
                supplies_environment,
            } => {
                out.push(1);
                put_rewrite(&mut out, rewrite);
                out.push(u8::from(*supplies_environment));
            }
            Self::Err(error) => {
                out.push(0);
                put(&mut out, error);
            }
        }
        out
    }

    pub fn decode(buf: &[u8]) -> anyhow::Result<Self> {
        let mut r = Reader::new(buf);
        if r.bool()? {
            let rewrite = read_rewrite(&mut r)?;
            let supplies_environment = r.bool()?;
            Ok(Self::Ok {
                rewrite,
                supplies_environment,
            })
        } else {
            Ok(Self::Err(r.bytes()?.to_vec()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite() -> SpecRewrite {
        SpecRewrite {
            program: PathBuf::from("/usr/bin/env"),
            args: vec![OsString::from("a"), OsString::from("b c")],
            env: vec![(OsString::from("K"), OsString::from("v"))],
            cwd: PathBuf::from("/tmp/x"),
        }
    }

    #[test]
    fn a_request_round_trips() {
        let req = PrepareRequest {
            request_id: "req-1".to_string(),
            addr: "//tools/devenv:runner".to_string(),
            rewrite: rewrite(),
            tty: false,
        };
        assert_eq!(PrepareRequest::decode(&req.encode()).expect("decode"), req);
    }

    /// The terminal flag crosses in both directions, set and clear — a runner
    /// on the far side decides `docker exec -t` on it, so a frame that lost it
    /// would quietly give a `--shell` no terminal.
    #[test]
    fn the_terminal_flag_crosses_both_seams() {
        for tty in [true, false] {
            let req = PrepareRequest {
                request_id: "req-1".to_string(),
                addr: "//svc:runner".to_string(),
                rewrite: rewrite(),
                tty,
            };
            assert_eq!(
                PrepareRequest::decode(&req.encode()).expect("decode").tty,
                tty
            );
            let req = RunnerRequest {
                addr: "//svc:runner".to_string(),
                fingerprint: "oci:sha256:abc".to_string(),
                config_json: "{}".to_string(),
                rewrite: rewrite(),
                tty,
            };
            assert_eq!(
                RunnerRequest::decode(&req.encode()).expect("decode").tty,
                tty
            );
        }
    }

    /// The reason the payload is bytes and not strings. A program name, an
    /// argument or an environment value may be any byte sequence, and a lossy
    /// round trip would corrupt it silently rather than fail.
    #[test]
    fn non_utf8_values_survive() {
        let bad = OsString::from_vec(vec![0x66, 0x80, 0x6f]);
        let req = PrepareRequest {
            request_id: "r".to_string(),
            addr: "//a:b".to_string(),
            rewrite: SpecRewrite {
                program: PathBuf::from(bad.clone()),
                args: vec![bad.clone()],
                env: vec![(OsString::from("K"), bad.clone())],
                cwd: PathBuf::from("/"),
            },
            tty: false,
        };
        let back = PrepareRequest::decode(&req.encode()).expect("decode");
        assert_eq!(back.rewrite.args[0], bad);
        assert_eq!(back.rewrite.env[0].1, bad);
        assert_eq!(back.rewrite.program, PathBuf::from(bad));
    }

    /// An empty value is a value, not a terminator — the length prefix is what
    /// makes that true.
    #[test]
    fn empty_values_are_preserved() {
        let req = PrepareRequest {
            request_id: String::new(),
            addr: String::new(),
            rewrite: SpecRewrite {
                program: PathBuf::new(),
                args: vec![OsString::new()],
                env: vec![(OsString::from("K"), OsString::new())],
                cwd: PathBuf::new(),
            },
            tty: false,
        };
        assert_eq!(PrepareRequest::decode(&req.encode()).expect("decode"), req);
    }

    #[test]
    fn a_reply_round_trips_both_ways() {
        let ok = PrepareReply::Ok {
            rewrite: rewrite(),
            supplies_environment: true,
        };
        assert_eq!(PrepareReply::decode(&ok.encode()).expect("decode"), ok);
        // The error is opaque bytes here, any of them, a NUL included.
        for error in [vec![], vec![8, 1], vec![0, 0xff, b'a', 0]] {
            let err = PrepareReply::Err(error);
            assert_eq!(PrepareReply::decode(&err.encode()).expect("decode"), err);
        }
    }

    #[test]
    fn a_runner_request_round_trips() {
        let req = RunnerRequest {
            addr: "//svc:container".to_string(),
            fingerprint: "oci:sha256:abc".to_string(),
            config_json: r#"{"image":"x@sha256:abc"}"#.to_string(),
            rewrite: rewrite(),
            tty: true,
        };
        assert_eq!(RunnerRequest::decode(&req.encode()).expect("decode"), req);
    }

    #[test]
    fn a_runner_reply_round_trips_both_ways() {
        let ok = RunnerReply::Ok(rewrite());
        assert_eq!(RunnerReply::decode(&ok.encode()).expect("decode"), ok);
        for error in [vec![], vec![8, 1], vec![0, 0xff, b'a', 0]] {
            let err = RunnerReply::Err(error);
            assert_eq!(RunnerReply::decode(&err.encode()).expect("decode"), err);
        }
    }

    /// Both endpoint kinds and both answers cross intact; a non-UTF-8 socket
    /// path included.
    #[test]
    fn a_route_question_and_answer_round_trip() {
        use std::os::unix::ffi::OsStringExt as _;
        for endpoint in [
            ClientEndpoint::Loopback("127.0.0.1:41234".parse().expect("addr")),
            ClientEndpoint::HelperSocket {
                path: PathBuf::from(OsString::from_vec(b"/run/h\xffeph/c.sock".to_vec())),
                command: PathBuf::from("/opt/heph/bin/heph"),
            },
        ] {
            let req = RouteRequest {
                addr: "//svc:runner".to_string(),
                fingerprint: "oci:sha256:abc".to_string(),
                config_json: r#"{"image":"x"}"#.to_string(),
                endpoint,
            };
            assert_eq!(RouteRequest::decode(&req.encode()).expect("decode"), req);
        }
        for route in [
            ClientRoute::Direct,
            ClientRoute::unreachable(""),
            ClientRoute::unreachable("the container has its own network"),
        ] {
            assert_eq!(decode_route(&encode_route(&route)).expect("decode"), route);
        }
    }

    /// An endpoint kind or an answer the reader does not know is an error
    /// (each side reads it as unreachable), and so is a truncated one: never
    /// a default that reads as reachable.
    #[test]
    fn an_unknown_or_truncated_route_frame_is_refused() {
        assert!(decode_route(&[7]).is_err(), "unknown answer");
        assert!(decode_route(&[]).is_err(), "empty answer");
        let unreachable = encode_route(&ClientRoute::unreachable("why"));
        assert!(
            decode_route(&unreachable[..unreachable.len() - 1]).is_err(),
            "truncated reason"
        );
        let mut req = RouteRequest {
            addr: "//r:r".to_string(),
            fingerprint: String::new(),
            config_json: String::new(),
            endpoint: ClientEndpoint::Loopback("127.0.0.1:1".parse().expect("addr")),
        }
        .encode();
        let tag = req.len() - (4 + "127.0.0.1:1".len()) - 1;
        req[tag] = 9;
        assert!(RouteRequest::decode(&req).is_err(), "unknown endpoint");
    }

    /// A truncated frame is an error, not a panic or a silently short value:
    /// this decodes bytes that crossed a dylib boundary.
    #[test]
    fn a_truncated_frame_is_refused() {
        let req = PrepareRequest {
            request_id: "req".to_string(),
            addr: "//a:b".to_string(),
            rewrite: rewrite(),
            tty: false,
        };
        let full = req.encode();
        for cut in [0, 1, 4, full.len() / 2, full.len() - 1] {
            assert!(
                PrepareRequest::decode(&full[..cut]).is_err(),
                "a {cut}-byte prefix must be refused"
            );
        }
    }

    /// An error reply cut short, or announcing more bytes than it holds, is
    /// refused, both ways, before anything is allocated.
    #[test]
    fn a_truncated_error_reply_is_refused() {
        let error = b"an encoded error".to_vec();
        let replies = [
            PrepareReply::Err(error.clone()).encode(),
            RunnerReply::Err(error).encode(),
        ];
        for full in &replies {
            for cut in [1, 4, full.len() / 2, full.len() - 1] {
                assert!(
                    PrepareReply::decode(&full[..cut]).is_err()
                        && RunnerReply::decode(&full[..cut]).is_err(),
                    "a {cut}-byte prefix must be refused"
                );
            }
        }
        // A length far over the bytes: an `Err` tag, then u32::MAX bytes
        // announced with nothing after.
        let mut lying = vec![0u8];
        lying.extend_from_slice(&u32::MAX.to_le_bytes());
        PrepareReply::decode(&lying).expect_err("refused");
        RunnerReply::decode(&lying).expect_err("refused");
    }
}
