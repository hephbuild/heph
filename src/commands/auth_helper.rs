//! `heph __auth-helper` — one hidden subcommand that speaks whichever
//! credential-helper protocol the presenter it names speaks.
//!
//! A tool that supports a *credential helper* asks for a credential whenever it
//! needs one, instead of being handed a snapshot at spawn. That is the only
//! presentation that survives an expiry mid-run, and it is why it is the preferred
//! one: a three-hour `terraform apply` under a one-hour token simply works.
//!
//! Each protocol is a **third-party grammar heph must produce byte-exactly**, and
//! a wrong field name is a silent failure inside somebody else's SDK. The grammars
//! are presenters, each with a pinned conformance test in its plugin; the answer
//! is rendered by the main heph process that ran the target, which holds the
//! material (D6). This process is a thin client: it forwards the calling tool's
//! operation and stdin to the run's helper socket and passes the answer through
//! to stdout, byte for byte. It loads no engine, no plugin and no workspace, and
//! holds no material. Every operation is forwarded, writes included: whether an
//! operation writes, and what a write is answered with, is the presenter's call.
//!
//! # Why it is parsed before the argument parser
//!
//! Its argv and its stdin belong to the *calling tool*, which appends its own
//! operation word and may write a request on stdin — none of which is heph's
//! CLI grammar. Parsing it as flags would misread the caller's own protocol.

use anyhow::Context as _;
use std::io::Write as _;
use std::path::PathBuf;

/// A parsed `__auth-helper` invocation.
pub struct Invocation {
    /// The presenter component that answers, e.g. `fixture.helper`.
    pub presenter: String,
    /// `--socket`: the run's helper socket.
    pub socket: Option<PathBuf>,
    /// `--token`: which of that run's credentials this helper asks for.
    pub token: Option<String>,
    /// `--pin`: what an older heph wrote. Recognized only to be refused.
    pub pin: Option<PathBuf>,
    /// Whatever operation word the calling tool appended, if any.
    pub operation: Option<String>,
}

/// Recognize `heph __auth-helper <presenter> --socket <path> --token <t> [op]`.
///
/// A pure prefix match on `args_os`, like the exec-runner subcommands: nothing
/// here may pull in logging, a runtime, clap or the TUI, because this process is
/// a callback inside somebody else's tool and must stay small and predictable.
/// Whether the flags make sense is [`run`]'s to say, on stderr.
pub fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Option<Invocation> {
    let mut it = args.into_iter().skip(1);
    if it.next()?.to_str()? != crate::engine::credential::AUTH_HELPER_SUBCOMMAND {
        return None;
    }
    let presenter = it.next()?.to_str()?.to_string();
    let mut inv = Invocation {
        presenter,
        socket: None,
        token: None,
        pin: None,
        operation: None,
    };
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--socket") => inv.socket = it.next().map(PathBuf::from),
            Some("--token") => inv.token = it.next().and_then(|t| t.into_string().ok()),
            Some("--pin") => inv.pin = it.next().map(PathBuf::from),
            Some(other) if !other.starts_with("--") => inv.operation = Some(other.to_string()),
            _ => {}
        }
    }
    Some(inv)
}

/// Answer the calling tool, then exit.
///
/// Never returns: a helper process does one thing.
pub fn run(inv: Invocation) -> ! {
    let written = answer(&inv, std::io::stdin().lock()).and_then(|out| {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&out)
            .and_then(|()| stdout.flush())
            .context("write the answer to the calling tool's stdout")
    });
    let code = match written {
        Ok(()) => 0,
        Err(e) => {
            // stderr, always: stdout is the protocol. A calling tool reads
            // stdout as a document, so a diagnostic there is a parse error
            // inside the calling tool rather than a message anyone sees.
            eprintln!("heph auth helper ({}): {e:#}", inv.presenter);
            1
        }
    };
    std::process::exit(code)
}

/// The socket and token to ask, or why this invocation names none. Never an
/// empty success: a calling tool reads an empty stdout as "no credential".
fn target(inv: &Invocation) -> anyhow::Result<(&std::path::Path, &str)> {
    match (&inv.socket, &inv.pin) {
        (Some(_), Some(_)) => anyhow::bail!("--pin and --socket are mutually exclusive"),
        (None, Some(_)) => anyhow::bail!(
            "--pin is no longer answered: this heph serves credential helpers through the run's \
             --socket, and the config naming a pin was written by an older heph. Run the target \
             again"
        ),
        (None, None) => anyhow::bail!(
            "missing --socket: a credential helper is only ever invoked from a config heph wrote \
             for a running target"
        ),
        (Some(socket), None) => {
            let token = inv
                .token
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing --token beside --socket"))?;
            Ok((socket, token))
        }
    }
}

fn answer(inv: &Invocation, stdin: impl std::io::Read) -> anyhow::Result<Vec<u8>> {
    let (socket, token) = target(inv)?;
    // Every operation goes to the presenter, writes included: which words of
    // its protocol write, and that a write changes nothing, is the presenter's
    // to say, not this client's.
    crate::engine::credential_socket::ask(
        socket,
        token,
        &inv.presenter,
        inv.operation.as_deref(),
        stdin,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(argv: &[&str]) -> Invocation {
        parse(argv.iter().map(std::ffi::OsString::from)).expect("parsed")
    }

    #[test]
    fn the_helper_is_recognized_before_the_argument_parser() {
        let inv = parsed(&[
            "heph",
            "__auth-helper",
            "fixture",
            "--socket",
            "/tmp/heph-501/cred-1-0.sock",
            "--token",
            "abc",
        ]);
        assert_eq!(inv.presenter, "fixture");
        assert_eq!(
            inv.socket.as_deref(),
            Some(std::path::Path::new("/tmp/heph-501/cred-1-0.sock"))
        );
        assert_eq!(inv.token.as_deref(), Some("abc"));
        assert_eq!(inv.operation, None);
        // An ordinary command is not one.
        assert!(
            parse(
                ["heph", "run", "//a:b"]
                    .into_iter()
                    .map(std::ffi::OsString::from)
            )
            .is_none()
        );
    }

    #[test]
    fn a_trailing_operation_from_the_calling_tool_is_captured() {
        let inv = parsed(&[
            "heph",
            "__auth-helper",
            "fixture.helper",
            "--socket",
            "/s",
            "--token",
            "t",
            "get",
        ]);
        assert_eq!(inv.operation.as_deref(), Some("get"));
    }

    /// D26: `--pin` and `--socket` together, `--pin` alone (an older heph's
    /// config) and neither are each refused with a message, never answered
    /// with an empty success.
    #[test]
    fn pin_and_socket_are_mutually_exclusive() {
        let both = parsed(&[
            "heph",
            "__auth-helper",
            "fixture.helper",
            "--socket",
            "/s",
            "--token",
            "t",
            "--pin",
            "/p",
            "get",
        ]);
        let err = answer(&both, std::io::empty()).expect_err("both refused");
        assert!(format!("{err:#}").contains("mutually exclusive"), "{err:#}");

        let pin = parsed(&[
            "heph",
            "__auth-helper",
            "fixture.helper",
            "--pin",
            "/p",
            "get",
        ]);
        let err = answer(&pin, std::io::empty()).expect_err("a pin refused");
        assert!(format!("{err:#}").contains("--socket"), "{err:#}");

        let neither = parsed(&["heph", "__auth-helper", "fixture.helper", "get"]);
        let err = answer(&neither, std::io::empty()).expect_err("neither refused");
        assert!(format!("{err:#}").contains("missing --socket"), "{err:#}");

        let no_token = parsed(&[
            "heph",
            "__auth-helper",
            "fixture.helper",
            "--socket",
            "/s",
            "get",
        ]);
        let err = answer(&no_token, std::io::empty()).expect_err("no token refused");
        assert!(format!("{err:#}").contains("--token"), "{err:#}");
    }

    /// G12: the client decides nothing about an operation. A write word goes to
    /// the socket like any other, so the presenter is the one that answers it;
    /// a bogus socket proves the client tried to reach it rather than answering
    /// on its own.
    #[test]
    fn a_write_operation_is_forwarded_to_the_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("gone.sock");
        for op in ["store", "erase"] {
            let inv = parsed(&[
                "heph",
                "__auth-helper",
                "fixture.helper",
                "--socket",
                &socket.to_string_lossy(),
                "--token",
                "t",
                op,
            ]);
            let err = answer(&inv, &b"protocol=https\nhost=h\n\n"[..]).expect_err("forwarded");
            assert!(format!("{err:#}").contains("has finished"), "{op}: {err:#}");
        }
    }

    /// D26: a helper whose run has ended fails on stderr, naming why, with
    /// nothing on stdout.
    #[test]
    fn a_helper_whose_socket_closed_fails_loudly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inv = parsed(&[
            "heph",
            "__auth-helper",
            "fixture.helper",
            "--socket",
            &dir.path().join("gone.sock").to_string_lossy(),
            "--token",
            "t",
            "get",
        ]);
        let err = answer(&inv, std::io::empty()).expect_err("no socket");
        assert!(format!("{err:#}").contains("has finished"), "{err:#}");
    }
}
