//! What rustc says to the developer who forgets a converter, as `compile_fail` doctests on the toy
//! protocol. Before each one is a doctest that compiles. The two differ only by the forgotten
//! converter.
//!
//! ```no_run
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! use plugin_abi::reshape::{Hop, Refuse};
//! use toy::{reshapes::Reshape0005, wire};
//! struct Mine;
//! impl Reshape0005 for Mine {
//!     fn up_def(&self, _: &mut wire::Def, _: &mut Hop<'_>) -> Result<(), Refuse> {
//!         Ok(())
//!     }
//!     fn down_def(&self, _: &mut wire::Def, _: &mut Hop<'_>) -> Result<(), Refuse> {
//!         Ok(())
//!     }
//! }
//! ```
//!
//! # `down_def` is forgotten
//!
//! ```text
//! error[E0046]: not all trait items implemented, missing: `down_def`
//! ```
//!
//! ```compile_fail,E0046
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! use plugin_abi::reshape::{Hop, Refuse};
//! use toy::{reshapes::Reshape0005, wire};
//! struct Mine;
//! impl Reshape0005 for Mine {
//!     fn up_def(&self, _: &mut wire::Def, _: &mut Hop<'_>) -> Result<(), Refuse> {
//!         Ok(())
//!     }
//! }
//! ```
//!
//! # An op is removed
//!
//! The schema needs nothing beside `until`, so the generator lets it pass. Only number 13 of the
//! toy changes nothing else.
//!
//! ```no_run
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! use plugin_abi::reshape::{Hop, Refuse};
//! use toy::{reshapes::Reshape0013, wire};
//! struct Mine;
//! impl Reshape0013 for Mine {
//!     fn inbound_heph_banner(
//!         &self,
//!         _: wire::BannerRequest,
//!         _: &mut Hop<'_>,
//!     ) -> Result<wire::BannerReply, Refuse> {
//!         Err(Refuse::malformed("nobody asks"))
//!     }
//! }
//! ```
//!
//! # An op is removed, and nothing answers the peers that still call it
//!
//! ```text
//! error[E0046]: not all trait items implemented, missing: `inbound_heph_banner`
//! ```
//!
//! ```compile_fail,E0046
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! use toy::reshapes::Reshape0013;
//! struct Mine;
//! impl Reshape0013 for Mine {}
//! ```
