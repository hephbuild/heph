// heph finds out by itself what is wanted.

use super::super::{reshapes::Reshape0015, wire};
use plugin_abi::reshape::{Hop, Refuse};

pub struct R0015;

impl Reshape0015 for R0015 {
    /// No runner that has this number lists the ability, so only a peer that did not look asks.
    fn inbound_runner_pause(
        &self,
        _: wire::PauseRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::PauseReply, Refuse> {
        Err(Refuse::malformed("a run is not paused any more"))
    }

    /// Advice is taken as it always was.
    fn inbound_executor_advise(
        &self,
        m: wire::AdviseRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::AdviseReply, Refuse> {
        if m.targets.iter().any(String::is_empty) {
            return Err(Refuse::malformed("a target without a name"));
        }
        let taken = u32::try_from(m.targets.len()).ok();
        Ok(wire::AdviseReply {
            taken: Some(taken.ok_or_else(|| Refuse::malformed("too many targets"))?),
            ..Default::default()
        })
    }
}
