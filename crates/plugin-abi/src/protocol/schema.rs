//! What a [`session`](crate::session) has to know of heph's own protocol.

use super::{features, ops, pb};
use crate::convert::diag::errors::write_from_heph;
use crate::feature::Feature;
use crate::link::{PortFns, Shares};
use crate::op::Op as _;
use crate::session::cancel::{Reason, StopMessage};
use crate::session::{Protocol, Schema, cancel, error};
use pb::CancelReason;

/// heph's protocol with plugins, for [`connect`](crate::session::connect) and
/// [`accept`](crate::session::accept).
#[derive(Debug)]
pub enum PluginProtocol {}

impl Protocol for PluginProtocol {
    const SCHEMA: &'static Schema = &Schema {
        features: features::ALL,
        create: ops::plugin::op::Create::ID,
        // No feature has a C function. The first function added to `PortFns` stops this from
        // compiling, so that whoever adds it says here which feature needs it.
        carries: |_, PortFns {}| true,
        crosses,
        write_error: error::write::<pb::Error>,
        write_heph_error: write_from_heph,
        read_error: error::read::<pb::Error>,
        write_stop: cancel::write::<pb::Cancel>,
        read_stop: cancel::read::<pb::Cancel>,
    };
}

/// What each `link` feature needs the two sides to share.
fn crosses(feature: &Feature, Shares { files, process }: Shares) -> bool {
    match feature.name {
        // Each hands over a path of heph's.
        "artifact.local_path" | "driver.network_check" | "plugin.assets" | "run.ca_bundle" => files,
        // The process that the plugin starts gets the descriptors of heph's own.
        "run.attached" => process,
        // A `link` feature without a line here is off everywhere, and the test below fails.
        _ => false,
    }
}

impl StopMessage for pb::Cancel {
    fn new(reason: Reason) -> Self {
        let reason = match reason {
            Reason::Request => CancelReason::CANCEL_REASON_REQUEST,
            Reason::Timeout => CancelReason::CANCEL_REASON_TIMEOUT,
            Reason::Shutdown => CancelReason::CANCEL_REASON_SHUTDOWN,
        };
        Self {
            reason: Some(reason.into()),
            ..Default::default()
        }
    }

    fn reason(&self) -> Option<Reason> {
        match self.reason?.as_known()? {
            CancelReason::CANCEL_REASON_UNSPECIFIED => None,
            CancelReason::CANCEL_REASON_REQUEST => Some(Reason::Request),
            CancelReason::CANCEL_REASON_TIMEOUT => Some(Reason::Timeout),
            CancelReason::CANCEL_REASON_SHUTDOWN => Some(Reason::Shutdown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature::Class;
    use buffa::Message as _;

    const SCHEMA: &Schema = PluginProtocol::SCHEMA;

    /// Each `link` feature has its line in `crosses`, with what it needs. Within one process every
    /// feature crosses.
    #[test]
    fn every_link_feature_says_what_it_needs() {
        let on = |files, process| {
            let link = features::ALL.iter().filter(|f| f.class == Class::Link);
            let on = link.filter(|f| (SCHEMA.crosses)(f, Shares { files, process }));
            on.map(|f| f.name).collect::<Vec<_>>()
        };
        let all = [
            "artifact.local_path",
            "driver.network_check",
            "plugin.assets",
            "run.attached",
            "run.ca_bundle",
        ];
        assert_eq!(on(true, true), all);
        assert_eq!(on(true, false), [all[0], all[1], all[2], all[4]]);
        assert_eq!(on(false, true), [all[3]]);
        assert_eq!(on(false, false), [""; 0]);
        let known = features::ALL.iter().filter(|f| f.class == Class::Link);
        assert_eq!(known.count(), all.len());
    }

    #[test]
    fn every_reason_to_stop_arrives() {
        for reason in [Reason::Request, Reason::Timeout, Reason::Shutdown] {
            assert_eq!((SCHEMA.read_stop)(&(SCHEMA.write_stop)(reason)), reason);
        }
        // One of a later number, and none at all.
        let later = pb::Cancel {
            reason: Some(buffa::EnumValue::Unknown(9)),
            ..Default::default()
        };
        assert_eq!((SCHEMA.read_stop)(&later.encode_to_vec()), Reason::Request);
        assert_eq!((SCHEMA.read_stop)(&[]), Reason::Request);
    }
}
