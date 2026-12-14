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
    pub spec: Arc<TargetSpec>,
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
    pub fn new(
        mut spec: TargetSpec,
        meta: Option<Arc<hplugin::provider::TargetMeta>>,
        provider: String,
    ) -> Self {
        let retry = spec.retry.take();
        Self {
            spec: Arc::new(spec),
            meta,
            retry,
            provider,
        }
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
