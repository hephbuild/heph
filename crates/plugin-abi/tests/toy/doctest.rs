// The toy protocol for a doctest, which includes this file (so no `//!` here): see
// `src/ability_refusals_tests.rs`.

#[allow(warnings)]
#[path = "."]
mod toy {
    #[path = "generated/codec.rs"]
    mod checks;
    #[path = "generated/features.rs"]
    pub mod features;
    #[path = "generated/ops.rs"]
    pub mod ops;
    #[path = "generated/pb.rs"]
    pub mod pb;
    #[path = "generated/reshapes.rs"]
    pub mod reshapes;
    #[path = "revs/mod.rs"]
    mod revs;
    #[path = "session.rs"]
    pub mod session;
    #[path = "generated/wire.rs"]
    pub mod wire;
}
#[allow(unused_imports)]
use plugin_abi::ability::With;
#[allow(unused_imports)]
use toy::{
    ops::{driver, hook, runner},
    pb,
    session::{Cx, Refs},
};
