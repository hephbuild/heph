//! The serde-JSON requests a cache backend's calls cross the plugin seam in,
//! shared by host and guest so the two ends cannot drift apart. Every
//! per-cache request names the instance `open` returned.
//!
//! Every struct reads a missing field as its default, and serde ignores an
//! unknown one, so a field added in a patch release decodes at both ends.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// `open`'s answer: the instance the later calls name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenReply {
    pub id: u64,
    /// [`Opened::remedy`](super::Opened::remedy) across the seam: not set by
    /// this tree's backends, kept so the wire shape does not change.
    pub remedy: Option<String>,
}

/// An instance, for `close`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceRequest {
    pub id: u64,
}

/// One object: `read_small`, `exists`, and `write_small`'s header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyRequest {
    pub id: u64,
    pub key: String,
}

/// One object and a host file: `get_to_file`'s destination,
/// `put_from_file`'s source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileRequest {
    pub id: u64,
    pub key: String,
    pub path: PathBuf,
}

/// `list_names`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefixRequest {
    pub id: u64,
    pub prefix: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_backend::{BackendDecl, OpenRequest};
    use serde::de::DeserializeOwned;

    /// `json` decodes, and to `want`.
    fn reads<T: DeserializeOwned + PartialEq + std::fmt::Debug>(json: &str, want: T) {
        let got: T = serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        assert_eq!(got, want, "{json}");
    }

    /// An end on an older patch sends fewer fields, a newer one more: both
    /// decode, a missing field as its default.
    #[test]
    fn a_missing_or_unknown_field_still_decodes() {
        reads(
            r#"{"id":3}"#,
            OpenReply {
                id: 3,
                remedy: None,
            },
        );
        reads(r#"{"id":3,"later":1}"#, InstanceRequest { id: 3 });
        reads(
            r#"{"key":"k"}"#,
            KeyRequest {
                id: 0,
                key: "k".into(),
            },
        );
        reads(
            r#"{"id":1,"key":"k"}"#,
            FileRequest {
                id: 1,
                key: "k".into(),
                path: PathBuf::new(),
            },
        );
        reads(
            r#"{"id":1}"#,
            PrefixRequest {
                id: 1,
                prefix: String::new(),
            },
        );
        reads(
            r#"{"schemes":["blob"]}"#,
            BackendDecl {
                schemes: vec!["blob".into()],
                ..BackendDecl::default()
            },
        );
        reads(
            r#"{"uri":"blob://b","concurrency":4}"#,
            OpenRequest {
                uri: "blob://b".into(),
                concurrency: 4,
                ..OpenRequest::default()
            },
        );
        reads(
            r#"{"uri":"blob://b","options":{"endpoint":"https://e"}}"#,
            OpenRequest {
                uri: "blob://b".into(),
                options: [("endpoint".into(), "https://e".into())].into(),
                ..OpenRequest::default()
            },
        );
        reads(
            r#"{"schemes":["blob"],"https_hosts":[{"suffix":"store.example",
                "rewrites":[{"host":"*","uri":"blob://{first}","later":1}]}]}"#,
            BackendDecl {
                schemes: vec!["blob".into()],
                https_hosts: vec![crate::cache_backend::HttpsHost {
                    suffix: "store.example".into(),
                    rewrites: vec![crate::cache_backend::HostRewrite {
                        host: "*".into(),
                        uri: "blob://{first}".into(),
                        ..Default::default()
                    }],
                }],
                ..BackendDecl::default()
            },
        );
    }
}
