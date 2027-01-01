//! The client of a run's credential helper socket.
//!
//! The engine binds one socket for each run that presents a credential through
//! a helper that a tool starts. Its `credential_socket` module answers there.
//! That helper is `heph __auth-helper`, which calls [`ask`].
//!
//! A driver does not use the socket. It asks through
//! [`CredentialMount::helper`](hplugin::driver::CredentialMount::helper).
//!
//! A frame of the protocol is a big-endian `u32` length and that many bytes:
//!
//! 1. The client sends a [`Hello`] frame.
//! 2. The host replies [`NO_BODY`] or [`SEND_BODY`].
//! 3. After [`SEND_BODY`], the client sends the body as a second frame.
//! 4. The host sends [`ANSWER`] or [`FAILED`], then bytes until EOF.

use anyhow::Context as _;
use hplugin::credential::HELPER_STDIN_MAX;
use std::path::Path;

/// The client's first frame.
///
/// `Debug` omits the token, because the token is what admits a client to the
/// socket.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Hello {
    /// Names the credential.
    pub token: String,
    pub presenter: String,
    pub operation: Option<String>,
}

impl std::fmt::Debug for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hello")
            .field("presenter", &self.presenter)
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}

/// The host needs no request body.
pub const NO_BODY: u8 = b'N';
/// The host asks for the request body.
pub const SEND_BODY: u8 = b'B';
/// The answer follows until EOF. It is the stdout for the calling tool.
pub const ANSWER: u8 = b'O';
/// The message of a refusal or failure follows until EOF, for a person to read.
pub const FAILED: u8 = b'E';

/// Ask the socket and return the stdout for the calling tool.
///
/// It is synchronous and uses only std, because the helper is a short callback
/// process that must not start a runtime.
///
/// `stdin` is read only when the presenter asks for a body. At most one byte
/// more than [`HELPER_STDIN_MAX`] is read, so the host can tell that a body is
/// too large and refuse it.
pub fn ask(
    socket: &Path,
    token: &str,
    presenter: &str,
    operation: Option<&str>,
    stdin: impl std::io::Read,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;
    let closed = |_e: std::io::Error| {
        anyhow::anyhow!(
            "the credential helper socket {} closed without answering — its target ended",
            socket.display()
        )
    };
    let mut stream = std::os::unix::net::UnixStream::connect(socket).with_context(|| {
        format!(
            "reach the credential helper socket {} — it answers only while the target it was \
             given to runs, so this target has finished, was cancelled or timed out",
            socket.display()
        )
    })?;
    let hello = serde_json::to_vec(&Hello {
        token: token.to_string(),
        presenter: presenter.to_string(),
        operation: operation.map(str::to_string),
    })
    .context("encode the helper request")?;
    write_frame(&mut stream, &hello)?;
    let mut status = [0u8; 1];
    stream.read_exact(&mut status).map_err(closed)?;
    match status[0] {
        SEND_BODY => {
            let mut body = Vec::new();
            let limit = u64::try_from(HELPER_STDIN_MAX).unwrap_or(u64::MAX) + 1;
            stdin
                .take(limit)
                .read_to_end(&mut body)
                .context("read the calling tool's request from stdin")?;
            write_frame(&mut stream, &body)?;
            stream.read_exact(&mut status).map_err(closed)?;
        }
        NO_BODY => stream.read_exact(&mut status).map_err(closed)?,
        _ => {}
    }
    let mut rest = Vec::new();
    stream
        .read_to_end(&mut rest)
        .context("read the host's answer")?;
    match status[0] {
        ANSWER => Ok(rest),
        FAILED => anyhow::bail!("{}", String::from_utf8_lossy(&rest)),
        other => anyhow::bail!("the credential helper socket answered an unknown status {other}"),
    }
}

fn write_frame(stream: &mut std::os::unix::net::UnixStream, body: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let len = u32::try_from(body.len()).context("a helper request over 4 GiB")?;
    stream
        .write_all(&len.to_be_bytes())
        .and_then(|()| stream.write_all(body))
        .context("send the request to the credential helper socket")
}

#[cfg(test)]
mod tests {
    use super::Hello;

    #[test]
    fn debug_leaves_the_token_out() {
        let hello = Hello {
            token: "tok-0123456789".to_string(),
            presenter: "fixture.helper".to_string(),
            operation: None,
        };
        let shown = format!("{hello:?}");
        assert!(
            shown.contains("fixture.helper") && !shown.contains("tok-"),
            "{shown}"
        );
    }
}
