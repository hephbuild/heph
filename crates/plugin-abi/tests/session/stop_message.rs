//! What the toy's `Stop` says to a session.

use super::pb;
use plugin_abi::session::cancel::{Reason, StopMessage};

/// The toy knows only the first reason. The others use the numbers that heph's protocol has for
/// them, as if they came from a side that is newer than the toy's schema.
impl StopMessage for pb::Stop {
    fn new(reason: Reason) -> Self {
        let why = match reason {
            Reason::Request => pb::Why::WHY_ASKED.into(),
            Reason::Timeout => buffa::EnumValue::Unknown(2),
            Reason::Shutdown => buffa::EnumValue::Unknown(3),
        };
        Self {
            why: Some(why),
            ..Default::default()
        }
    }

    fn reason(&self) -> Option<Reason> {
        match self.why?.to_i32() {
            1 => Some(Reason::Request),
            2 => Some(Reason::Timeout),
            3 => Some(Reason::Shutdown),
            _ => None,
        }
    }
}
