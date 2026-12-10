//! `heph __auth-helper` — one hidden subcommand wearing five protocol hats.
//!
//! A tool that supports a *credential helper* asks for a credential whenever it
//! needs one, instead of being handed a snapshot at spawn. That is the only
//! presentation that survives an expiry mid-run, and it is why it is the preferred
//! one: a three-hour `terraform apply` under a one-hour token simply works.
//!
//! Each hat is a **third-party grammar heph must produce byte-exactly**, and a
//! wrong field name is a silent failure inside somebody else's SDK. The grammars
//! are the auth plugin's presenters (`hbuiltins::plugincredential::presenters`),
//! each with a pinned conformance test there; this command only finds the
//! presenter the dialect names and hands it the request.
//!
//! # Why it is parsed before the argument parser
//!
//! Its argv and its stdin belong to the *calling tool*. Docker appends `get`,
//! git appends `get`/`store`/`erase`, and both write a request on stdin — none of
//! which is heph's CLI grammar. Parsing it as flags would misread the caller's
//! own protocol.

use anyhow::Context as _;
use std::io::Write as _;

/// A parsed `__auth-helper` invocation.
pub struct Invocation {
    pub dialect: String,
    /// The pin the host wrote beside the presented files. It carries the material,
    /// the workspace, and which source the host chose.
    pub pin: std::path::PathBuf,
    /// Whatever the calling tool appended — `get`, `store`, `erase`.
    pub operation: Option<String>,
}

/// Recognize `heph __auth-helper <dialect> --pin <path> [op]`.
///
/// A pure prefix match on `args_os`, like the exec-runner subcommands: nothing
/// here may pull in logging, a runtime, clap or the TUI, because this process is
/// a callback inside somebody else's tool and must stay small and predictable.
pub fn parse(args: impl IntoIterator<Item = std::ffi::OsString>) -> Option<Invocation> {
    let mut it = args.into_iter().skip(1);
    if it.next()?.to_str()? != crate::engine::credential::AUTH_HELPER_SUBCOMMAND {
        return None;
    }
    let dialect = it.next()?.to_str()?.to_string();
    let mut pin = None;
    let mut operation = None;
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--pin") => pin = it.next().map(std::path::PathBuf::from),
            Some(other) if !other.starts_with("--") => operation = Some(other.to_string()),
            _ => {}
        }
    }
    Some(Invocation {
        dialect,
        pin: pin?,
        operation,
    })
}

/// Answer the calling tool, then exit.
///
/// Never returns: a helper process does one thing.
pub fn run(inv: Invocation) -> ! {
    let written = answer(&inv).and_then(|out| {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&out)
            .and_then(|()| stdout.flush())
            .context("write the answer to the calling tool's stdout")
    });
    let code = match written {
        Ok(()) => 0,
        Err(e) => {
            // stderr, always: stdout is the protocol. Every one of these dialects
            // reads stdout as a document, so a diagnostic there is a parse error
            // inside the calling tool rather than a message anyone sees.
            eprintln!("heph auth helper ({}): {e:#}", inv.dialect);
            1
        }
    };
    std::process::exit(code)
}

fn answer(inv: &Invocation) -> anyhow::Result<Vec<u8>> {
    // `store` and `erase` are the write half of the Docker and git protocols.
    // heph's credential store is not a place a tool may write to — the material
    // comes from a declared chain, and accepting a write would let a tool
    // silently substitute an identity — so they succeed and do nothing, which is
    // what the protocols specify for a read-only helper.
    if matches!(inv.operation.as_deref(), Some("store" | "erase")) {
        return Ok(Vec::new());
    }

    let mut pin = read_pin(inv)?;
    // Temporary, removed by the socket slice: config only under the pin's own dialect, so
    // bin-e2e `auth_helper_bytes_unchanged` (docker asked with a git pin) keeps its bytes.
    let config = pin
        .config
        .take()
        .filter(|_| pin.dialect.as_deref() == Some(inv.dialect.as_str()));
    let material = material_for(pin)?;

    let (decl, presenter) = hbuiltins::plugincredential::presenters::presenter(&inv.dialect)
        .map(|p| (p.declaration(), p))
        .filter(|(decl, _)| decl.responds)
        .ok_or_else(|| anyhow::anyhow!("unknown credential helper dialect {:?}", inv.dialect))?;
    let stdin = if decl.reads_request {
        hplugin::credential::read_request(std::io::stdin().lock())?
    } else {
        String::new()
    };
    let req = hplugin::credential::RespondRequest {
        operation: inv.operation.clone(),
        stdin,
        material,
        config,
    };
    hplugin::credential::guarded(&format!("auth.{}", inv.dialect), || presenter.respond(&req))
}

/// The pin the host wrote beside the presented files.
fn read_pin(inv: &Invocation) -> anyhow::Result<crate::engine::credential::HelperPin> {
    let raw = std::fs::read(&inv.pin).with_context(|| {
        format!(
            "read the credential pin at {} — a helper is only ever invoked from a config heph \
             wrote, and that file lives inside the run's sandbox, so this usually means the run \
             has already finished",
            inv.pin.display()
        )
    })?;
    serde_json::from_slice(&raw).context("parse the credential pin")
}

/// The material to answer with.
///
/// **The common path reads the pin and stops.** No engine, no workspace parse, no
/// probe, and — critically — no dependence on this process's environment, which
/// is the target's sandbox rather than the host's. A tool re-invokes its helper
/// on every refresh, every fetch, every registry operation; each of those has to
/// be a file read.
///
/// Only when the pinned material has actually lapsed does this reach for the
/// engine, and then it re-acquires from **the source the host chose** and no
/// other — see `Engine::refresh_credential_source`.
fn material_for(
    pin: crate::engine::credential::HelperPin,
) -> anyhow::Result<crate::engine::Material> {
    let acquired_at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(pin.acquired_at);
    if pin
        .material
        .usable_at(std::time::SystemTime::now(), acquired_at)
    {
        return Ok(pin.material);
    }

    // The sandbox has its own cwd, so the workspace is named by the pin.
    std::env::set_current_dir(&pin.root)
        .with_context(|| format!("enter workspace {}", pin.root.display()))?;
    crate::commands::bootstrap::block_on(refresh(&pin))?
}

async fn refresh(
    pin: &crate::engine::credential::HelperPin,
) -> anyhow::Result<crate::engine::Material> {
    // A helper runs before any command line is parsed (`main` dispatches it
    // first), so it has no `-j`/`--resource` to give the engine, and runs no
    // target, so a bad `HEPH_RESOURCE_<NAME>` is ignored rather than fatal.
    let (engine, _shutdown) = crate::commands::bootstrap::new_helper_engine()?;
    let rs = engine.new_state();
    let addr = hmodel::htaddr::parse_addr(&pin.addr)?;
    engine
        .refresh_credential_source(&rs, &addr, pin.source_index)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_is_recognized_before_the_argument_parser() {
        let inv = parse(
            [
                "heph",
                "__auth-helper",
                "aws",
                "--pin",
                "/s/.heph/auth/a/pin.json",
            ]
            .into_iter()
            .map(std::ffi::OsString::from),
        )
        .expect("parsed");
        assert_eq!(inv.dialect, "aws");
        assert_eq!(inv.pin, std::path::Path::new("/s/.heph/auth/a/pin.json"));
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
        let inv = parse(
            ["heph", "__auth-helper", "docker", "--pin", "/p", "get"]
                .into_iter()
                .map(std::ffi::OsString::from),
        )
        .expect("parsed");
        assert_eq!(inv.operation.as_deref(), Some("get"));
    }

    /// A tool asking heph to *write* a credential must not be able to substitute
    /// an identity. Both protocols specify a no-op for a read-only helper.
    #[test]
    fn store_and_erase_succeed_and_change_nothing() {
        for op in ["store", "erase"] {
            let inv = Invocation {
                dialect: "git".to_string(),
                pin: std::path::PathBuf::from("/nonexistent"),
                operation: Some(op.to_string()),
            };
            // Returns before touching the pin, which is why a bogus path is
            // harmless here.
            assert!(answer(&inv).expect("no-op").is_empty());
        }
    }
}
