//! What rustc says to the author who forgets half of an ability, as `compile_fail` doctests on the
//! toy protocol of `tests/toy`.
//!
//! The first one compiles. Each of the others differs from it only as its title says, so that a
//! `compile_fail` cannot pass for another reason. A doctest holds the error's code; the start of what
//! rustc 1.100 prints is beside it.
//!
//! # An ability is listed, and implemented
//!
//! ```no_run
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! struct Compile;
//! impl driver::Driver for Compile {
//!     type Abilities = With<driver::ability::Preflight>;
//!     async fn parse(&self, _: pb::ParseRequest, _: Refs, _: Cx) -> anyhow::Result<pb::ParseReply> {
//!         Ok(pb::ParseReply::default())
//!     }
//!     async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
//!         Ok(pb::EventsReply::default())
//!     }
//! }
//! impl driver::Preflight for Compile {
//!     async fn preflight(&self, _: pb::PreflightRequest, _: Cx) -> anyhow::Result<pb::PreflightReply> {
//!         Ok(pb::PreflightReply::default().with_done(true))
//!     }
//! }
//! ```
//!
//! # `unlisted`: it is implemented, and not listed
//!
//! ```text
//! error[E0277]: the ability `driver::ability::Preflight` is implemented, but `type Abilities` does not list it
//!    | impl driver::Preflight for Compile {
//!    |      ^^^^^^^^^^^^^^^^^ heph would never call this
//!    = note: list it in the `impl` of the component's main trait: `type Abilities = With<driver::ability::Preflight>;`
//! ```
//!
//! ```compile_fail,E0277
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! struct Compile;
//! impl driver::Driver for Compile {
//!     type Abilities = ();
//!     async fn parse(&self, _: pb::ParseRequest, _: Refs, _: Cx) -> anyhow::Result<pb::ParseReply> {
//!         Ok(pb::ParseReply::default())
//!     }
//!     async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
//!         Ok(pb::EventsReply::default())
//!     }
//! }
//! impl driver::Preflight for Compile {
//!     async fn preflight(&self, _: pb::PreflightRequest, _: Cx) -> anyhow::Result<pb::PreflightReply> {
//!         Ok(pb::PreflightReply::default().with_done(true))
//!     }
//! }
//! ```
//!
//! # `with_ability_needs_the_trait`: it is listed, and not implemented
//!
//! ```text
//! error[E0277]: `Compile` lists the ability `driver.preflight`, but does not implement it
//!    |     type Abilities = With<driver::ability::Preflight>;
//!    |                      ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ `driver::Preflight` is not implemented for it
//! ```
//!
//! ```compile_fail,E0277
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! struct Compile;
//! impl driver::Driver for Compile {
//!     type Abilities = With<driver::ability::Preflight>;
//!     async fn parse(&self, _: pb::ParseRequest, _: Refs, _: Cx) -> anyhow::Result<pb::ParseReply> {
//!         Ok(pb::ParseReply::default())
//!     }
//!     async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
//!         Ok(pb::EventsReply::default())
//!     }
//! }
//! ```
//!
//! # `foreign`: the list has what is no ability of a driver
//!
//! ```text
//! error[E0277]: `plugin_abi::ability::With<runner::ability::Routes>` is no list of abilities that a `driver` can have
//!    |     type Abilities = With<runner::ability::Routes>;
//!    |                      ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ no such list
//!    = note: it is `()` for none, or `With<…>` around the types in `driver::ability`
//! ```
//!
//! ```compile_fail,E0277
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! struct Compile;
//! impl driver::Driver for Compile {
//!     type Abilities = With<runner::ability::Routes>;
//!     async fn parse(&self, _: pb::ParseRequest, _: Refs, _: Cx) -> anyhow::Result<pb::ParseReply> {
//!         Ok(pb::ParseReply::default())
//!     }
//!     async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
//!         Ok(pb::EventsReply::default())
//!     }
//! }
//! ```
//!
//! # `forgotten`: there is no list
//!
//! ```text
//! error[E0046]: not all trait items implemented, missing: `Abilities`
//!    | impl driver::Driver for Compile {
//!    | ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ missing `Abilities` in implementation
//! ```
//!
//! ```compile_fail,E0046
//! # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/toy/doctest.rs"));
//! # fn main() {}
//! struct Compile;
//! impl driver::Driver for Compile {
//!     async fn parse(&self, _: pb::ParseRequest, _: Refs, _: Cx) -> anyhow::Result<pb::ParseReply> {
//!         Ok(pb::ParseReply::default())
//!     }
//!     async fn events(&self, _: pb::EventsRequest, _: Cx) -> anyhow::Result<pb::EventsReply> {
//!         Ok(pb::EventsReply::default())
//!     }
//! }
//! ```
