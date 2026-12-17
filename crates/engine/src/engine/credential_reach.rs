//! What a credential's sources reach, read from its declaration alone.
//!
//! A credential's def declares no inputs: what it needs is in its `sources`,
//! acquired only when a consumer runs. `heph inspect deps` of a credential,
//! its explorer and `heph inspect revdeps` show that reach instead, from this
//! one walk. It builds nothing, acquires nothing and consults no host, so a
//! source that would not apply here is listed all the same. Nothing of it
//! reaches a hash: it is read for display only.

use std::sync::Arc;

use hbuiltins::plugincredential::{DRIVER_NAME, parse_declaration};
use hmodel::htaddr::Addr;
use hplugin::driver::TargetAddr;
use hplugin::provider::TargetSpec;

use crate::engine::Engine;
use crate::engine::request_state::RequestState;

/// How a credential's source reaches a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReachKind {
    /// A credential the source needs to run (its own `credentials`).
    Needs,
    /// The credential the source delegates to (a target source whose target
    /// is a credential).
    Delegate,
    /// The target the source runs for its material (a target source whose
    /// target is not a credential, or does not resolve).
    Producer,
    /// A tool the source's command comes from.
    Tool,
    /// The runner the source's command runs under.
    Runner,
}

/// One target a credential's source reaches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reached {
    /// The reference as the source declares it, relative to the credential's
    /// package.
    pub r#ref: TargetAddr,
    /// The source's position in the credential's `sources`, counted from 1.
    pub source: usize,
    pub kind: ReachKind,
}

/// Whether `spec` declares a credential.
pub fn is_credential_spec(spec: &TargetSpec) -> bool {
    spec.driver == DRIVER_NAME
}

/// What the sources of the credential `addr` (declared by `spec`) reach, in
/// chain order: for each source, the credentials it needs, the target it
/// names (the credential
/// it delegates to, or the producer it runs), its tools and its runner. Each
/// `(ref, source, kind)` once. An address that does not parse is left out:
/// acquiring reports it.
///
/// The one engine call is the `get_spec` of a target source's target, to
/// tell a delegate from a producer; it builds nothing.
pub async fn reached(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
    spec: &TargetSpec,
) -> anyhow::Result<Vec<Reached>> {
    let def = parse_declaration(spec)?;
    let parse = |raw: &str| TargetAddr::parse(raw, &addr.package).ok();
    let mut out = Vec::new();
    let mut push = |r#ref: TargetAddr, source: usize, kind: ReachKind| {
        let r = Reached {
            r#ref,
            source,
            kind,
        };
        // A chain is a handful of sources: a scan beats a set.
        if !out.contains(&r) {
            out.push(r);
        }
    };
    for (i, src) in def.sources.iter().enumerate() {
        let n = i + 1;
        for r in src.credentials.iter().filter_map(|raw| parse(raw)) {
            push(r, n, ReachKind::Needs);
        }
        if let Some(r) = src.target().and_then(parse) {
            let delegates = matches!(
                Arc::clone(engine).get_spec(Arc::clone(rs), &r.r#ref).await,
                Ok(s) if is_credential_spec(&s.spec)
            );
            let kind = if delegates {
                ReachKind::Delegate
            } else {
                ReachKind::Producer
            };
            push(r, n, kind);
        }
        for r in src.tools().iter().filter_map(|raw| parse(raw)) {
            push(r, n, ReachKind::Tool);
        }
        if let Some(r) = src.runner().and_then(parse) {
            push(r, n, ReachKind::Runner);
        }
    }
    Ok(out)
}
