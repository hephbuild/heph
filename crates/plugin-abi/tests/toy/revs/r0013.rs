// heph prints nothing first any more.

use super::super::{reshapes::Reshape0013, wire};
use plugin_abi::reshape::{Hop, Refuse};

pub struct R0013;

impl Reshape0013 for R0013 {
    fn inbound_heph_banner(
        &self,
        _: wire::BannerRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::BannerReply, Refuse> {
        Ok(wire::BannerReply {
            text: Some(String::new()),
            ..Default::default()
        })
    }
}
