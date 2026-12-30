// A driver says at once what it may want, and a hook is told at once what ended, not one target after
// the other.

use super::super::{reshapes::Reshape0014, wire};
use plugin_abi::reshape::{Hop, Refuse};

pub struct R0014;

impl Reshape0014 for R0014 {
    fn inbound_executor_hint(
        &self,
        m: wire::HintRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::AdviseRequest, Refuse> {
        Ok(wire::AdviseRequest {
            targets: m.target.into_iter().collect(),
            sample: m.sample,
            ..Default::default()
        })
    }

    fn inbound_executor_hint_reply(
        &self,
        m: wire::AdviseReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::HintReply, Refuse> {
        let taken = match m.taken {
            None => None,
            Some(0) => Some(false),
            Some(1) => Some(true),
            Some(_) => return Err(Refuse::malformed("more than one that is taken")),
        };
        Ok(wire::HintReply {
            taken,
            ..Default::default()
        })
    }

    fn outbound_executor_advise(
        &self,
        mut m: wire::AdviseRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::HintRequest, Refuse> {
        if m.targets.len() > 1 {
            return Err(Refuse::malformed("more than one target"));
        }
        Ok(wire::HintRequest {
            target: m.targets.pop(),
            sample: m.sample,
            ..Default::default()
        })
    }

    fn outbound_executor_advise_reply(
        &self,
        m: wire::HintReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::AdviseReply, Refuse> {
        Ok(wire::AdviseReply {
            taken: m.taken.map(u32::from),
            ..Default::default()
        })
    }

    /// A shell follows its terminal by itself.
    fn inbound_runner_resize(
        &self,
        m: wire::ResizeRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::ResizeReply, Refuse> {
        Ok(wire::ResizeReply {
            rows: m.rows,
            ..Default::default()
        })
    }

    fn inbound_hook_ended(
        &self,
        m: wire::EndedRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::SettledRequest, Refuse> {
        Ok(wire::SettledRequest {
            targets: m.target.into_iter().collect(),
            error: m.error,
            terminal: m.terminal,
            ..Default::default()
        })
    }

    fn inbound_hook_ended_reply(
        &self,
        mut m: wire::SettledReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::EndedReply, Refuse> {
        if m.notes.len() > 1 {
            return Err(Refuse::malformed("more than one note"));
        }
        Ok(wire::EndedReply {
            note: m.notes.pop(),
            ..Default::default()
        })
    }

    fn outbound_hook_settled(
        &self,
        mut m: wire::SettledRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::EndedRequest, Refuse> {
        if m.targets.len() > 1 {
            return Err(Refuse::malformed("more than one target"));
        }
        Ok(wire::EndedRequest {
            target: m.targets.pop(),
            error: m.error,
            terminal: m.terminal,
            ..Default::default()
        })
    }

    fn outbound_hook_settled_reply(
        &self,
        m: wire::EndedReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::SettledReply, Refuse> {
        Ok(wire::SettledReply {
            notes: m.note.into_iter().collect(),
            ..Default::default()
        })
    }
}
