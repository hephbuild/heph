use crate::engine::provider::TargetSpec;
use serde::{Serialize, Serializer};
use std::ops::Deref;
use std::sync::Arc;

/// Engine-owned wrapper around `provider::TargetSpec`. The provider trait yields
/// a `TargetSpec` it built itself; the engine stamps additional bookkeeping it
/// alone controls (currently the producing provider's name, used to skip that
/// provider when resolving the spec's query inputs).
///
/// `Deref` to `TargetSpec` so existing callsites that read `spec.driver`,
/// `spec.config`, `spec.addr`, etc. keep working unchanged.
pub struct EngineTargetSpec {
    /// Private so nothing can put a `retry` back into the spec a driver gets
    /// (engine-retry I1): only [`new`](Self::new) builds it, after moving
    /// the retry out. Read through [`spec`](Self::spec) or `Deref`.
    spec: Arc<TargetSpec>,
    /// The provider's `GetResponse::meta`, memoized beside the spec and never
    /// handed to a driver (I1). Not serialized: the spec dump stays what a
    /// driver sees.
    pub meta: Option<Arc<hplugin::provider::TargetMeta>>,
    /// The target's own retry policy (`TargetSpec::retry`), moved out of the
    /// provider's spec before it is shared, so `spec.retry` is always `None`
    /// and no driver's `parse` sees it (engine-retry I1). A move, not a
    /// clone: the spec is still owned when it is taken. `spec.retry` on an
    /// `EngineTargetSpec` reads this field, not the deref'd one.
    pub retry: Option<hplugin::provider::RetrySpec>,
    /// Name of the provider that returned `spec` from `Provider::get`. Empty if
    /// the spec was constructed without going through a registered provider
    /// (e.g. some test scaffolding).
    pub provider: String,
}

impl EngineTargetSpec {
    /// Wrap a provider's owned spec, moving its `retry` out beside it (I1).
    ///
    /// Refuses a `retry` that fails [`RetrySpec::check`], whoever declared
    /// it: a provider's own checks are not trusted to have run (an
    /// in-process provider or plugin function need not call it).
    ///
    /// [`RetrySpec::check`]: hplugin::provider::RetrySpec::check
    pub fn new(
        mut spec: TargetSpec,
        meta: Option<Arc<hplugin::provider::TargetMeta>>,
        provider: String,
    ) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let retry = spec.retry.take();
        if let Some(r) = &retry {
            r.check().with_context(|| {
                format!(
                    "{}: the target's own `retry` is invalid",
                    spec.addr.format()
                )
            })?;
        }
        Ok(Self {
            spec: Arc::new(spec),
            meta,
            retry,
            provider,
        })
    }

    /// The spec a driver gets: its `retry` is always `None` (I1).
    pub fn spec(&self) -> &Arc<TargetSpec> {
        &self.spec
    }
}

impl Deref for EngineTargetSpec {
    type Target = TargetSpec;

    fn deref(&self) -> &Self::Target {
        &self.spec
    }
}

/// The inner spec's fields with `retry` put back where `TargetSpec` would
/// have serialized it, last and only when present, so the dump is the one
/// the target's declaration gives.
#[derive(Serialize)]
struct SpecFields<'a> {
    #[serde(flatten)]
    spec: &'a TargetSpec,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry: Option<&'a hplugin::provider::RetrySpec>,
}

// Hand-roll Serialize: `Arc<TargetSpec>` doesn't serialize without serde's `rc`
// feature, so flatten the inner spec's fields and append `provider`.
impl Serialize for EngineTargetSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("EngineTargetSpec", 2)?;
        st.serialize_field(
            "spec",
            &SpecFields {
                spec: &self.spec,
                retry: self.retry.as_ref(),
            },
        )?;
        st.serialize_field("provider", &self.provider)?;
        st.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::provider::RetrySpec;

    fn spec_with(retry: RetrySpec) -> TargetSpec {
        TargetSpec {
            addr: hmodel::htaddr::parse_addr("//p:t").expect("addr"),
            retry: Some(retry),
            ..TargetSpec::default()
        }
    }

    /// A valid `retry` moves out of the spec a driver gets (I1).
    #[test]
    fn new_moves_a_valid_retry_out() {
        let s = EngineTargetSpec::new(spec_with(RetrySpec::retries(3)), None, "p".into())
            .expect("valid");
        assert_eq!(s.retry, Some(RetrySpec::retries(3)));
        assert_eq!(s.spec().retry, None, "the driver's spec has none");
    }

    /// An invalid `retry` fails the target, naming it and the target as
    /// the source, whatever provider skipped the check.
    #[test]
    fn new_refuses_an_invalid_retry_naming_the_target() {
        let Err(e) = EngineTargetSpec::new(
            spec_with(RetrySpec::retries(RetrySpec::MAX_RETRIES + 1)),
            None,
            "p".into(),
        ) else {
            panic!("an invalid retry was accepted");
        };
        let msg = format!("{e:#}");
        assert!(msg.contains("//p:t"), "{msg}");
        assert!(msg.contains("the target's own `retry`"), "{msg}");
        assert!(msg.contains("at most 100"), "{msg}");
    }
}
