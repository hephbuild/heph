use crate::engine::provider::TargetSpec;
use serde::{Serialize, Serializer};
use std::ops::Deref;
use std::sync::Arc;

/// A provider's `TargetSpec`, with what only the engine records about it: the
/// spec's `meta`, and the name of the provider that returned it. The engine
/// skips that provider when it resolves the spec's query inputs.
///
/// Derefs to `TargetSpec`, so a caller reads `spec.driver` or `spec.addr`
/// directly.
pub struct EngineTargetSpec {
    pub spec: Arc<TargetSpec>,
    /// The provider's `GetResponse::meta`, memoized beside the spec and never
    /// handed to a driver. Not serialized: the spec dump shows what a driver
    /// sees.
    pub meta: Option<Arc<hplugin::provider::TargetMeta>>,
    /// Name of the provider that returned `spec` from `Provider::get`. Empty if
    /// the spec was constructed without going through a registered provider
    /// (e.g. some test scaffolding).
    pub provider: String,
}

impl Deref for EngineTargetSpec {
    type Target = TargetSpec;

    fn deref(&self) -> &Self::Target {
        &self.spec
    }
}

// Hand-roll Serialize: `Arc<TargetSpec>` doesn't serialize without serde's `rc`
// feature, so flatten the inner spec's fields and append `provider`.
impl Serialize for EngineTargetSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("EngineTargetSpec", 2)?;
        st.serialize_field("spec", &*self.spec)?;
        st.serialize_field("provider", &self.provider)?;
        st.end()
    }
}
