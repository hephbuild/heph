use crate::engine::provider::{Annotations, TargetSpec};
use serde::{Serialize, Serializer};
use std::ops::Deref;
use std::sync::Arc;

/// Engine-owned wrapper around `provider::TargetSpec`. The provider trait yields
/// a `TargetSpec` it built itself; the engine stamps additional bookkeeping it
/// alone controls (the producing provider's name, used to skip that provider
/// when resolving the spec's query inputs), and keeps the target's annotations
/// beside the spec.
///
/// `Deref` to `TargetSpec` so existing callsites that read `spec.driver`,
/// `spec.config`, `spec.addr`, etc. keep working unchanged.
pub struct EngineTargetSpec {
    pub spec: Arc<TargetSpec>,
    /// Name of the provider that returned `spec` from `Provider::get`. Empty if
    /// the spec was constructed without going through a registered provider
    /// (e.g. some test scaffolding).
    pub provider: String,
    /// The annotations `Provider::get` returned beside the spec
    /// (`GetResponse::annotations`). Never in `spec`: a driver's `ParseRequest`
    /// carries the `TargetSpec` alone, so no annotation reaches a def hash, an
    /// input hash or a cache key (I1).
    pub annotations: Annotations,
}

impl EngineTargetSpec {
    /// A spec no registered provider produced, with these annotations beside
    /// it: what the matchers read in tests and scaffolding.
    pub fn unregistered(spec: TargetSpec, annotations: Annotations) -> Self {
        Self {
            spec: Arc::new(spec),
            provider: String::new(),
            annotations,
        }
    }
}

impl Deref for EngineTargetSpec {
    type Target = TargetSpec;

    fn deref(&self) -> &Self::Target {
        &self.spec
    }
}

// Hand-roll Serialize: `Arc<TargetSpec>` doesn't serialize without serde's `rc`
// feature, so flatten the inner spec's fields and append `provider` and
// `annotations` (always present, `{}` when there are none).
impl Serialize for EngineTargetSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("EngineTargetSpec", 3)?;
        st.serialize_field("spec", &*self.spec)?;
        st.serialize_field("provider", &self.provider)?;
        st.serialize_field("annotations", &self.annotations)?;
        st.end()
    }
}
