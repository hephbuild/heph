//! The FUSE mode that the managed-driver bridge follows. The type and the YAML
//! parsing (`fuse: { enabled: true | false | auto }`) are in the `config` crate
//! (`hconfig`).

pub use hconfig::FuseMode;
