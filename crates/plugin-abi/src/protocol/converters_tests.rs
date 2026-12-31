//! What each converter does is recorded in `src/revs/rNNNN.vectors`, and never changes once its
//! number is merged. `docs/PLUGIN_PROTOCOL.md` has the steps for a new one.

use super::{features, revs};
use crate::vectors::record::{Converter, UPDATE, hold};
use std::path::Path;

/// Each converter with its examples: `(4, revs::r0004::examples)`.
const CONVERTERS: &[Converter] = &[(2, revs::r0002::examples)];

/// Writes the files with `HEPH_VECTORS_UPDATE=1`.
#[test]
fn each_does_what_is_recorded() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/revs");
    let update = std::env::var_os(UPDATE).is_some();
    hold(&dir, features::ALL, CONVERTERS, update).unwrap_or_else(|wrong| panic!("{wrong}"));
}
