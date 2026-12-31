//! Plugin option parsing: the small, engine-free part of config handling that
//! every provider/driver factory uses to read its `options:` map. The types
//! live in the `config` crate (`hconfig`). They are re-exported here so that
//! plugin authors can use
//! `hplugin::config::{Options, decode_opt, deny_unknown}`.

pub use hconfig::{Options, decode_opt, deny_unknown};
