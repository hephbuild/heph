//! The serde-JSON requests a cache backend's calls cross the plugin seam in,
//! shared by host and guest so the two ends cannot drift apart. Every
//! per-cache request names the instance `open` returned.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// `open`'s answer: the instance the later calls name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenReply {
    pub id: u64,
    pub remedy: Option<String>,
}

/// An instance, for `close`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRequest {
    pub id: u64,
}

/// One object: `read_small`, `exists`, and `write_small`'s header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRequest {
    pub id: u64,
    pub key: String,
}

/// One object and a host file: `get_to_file`'s destination,
/// `put_from_file`'s source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRequest {
    pub id: u64,
    pub key: String,
    pub path: PathBuf,
}

/// `list_names`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixRequest {
    pub id: u64,
    pub prefix: String,
}
