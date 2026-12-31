//! Cache backends (`backend.proto`): what one says about itself, opening a
//! cache, the ops on it, and why one of them failed.
//!
//! An op's three ends stay three types: the object, `None` for an object that
//! isn't there, and an error. [`BackendFailure::kind_of`] says which failure it
//! is, so a refused credential is never taken for a store that can't be reached.
//!
//! No error of this file holds a cache's URI, an option's value or a
//! variable's: they may have a password in them.

use super::diag::errors::error_from_heph;
use super::{each, missing, not_empty, required, required_msg};
use crate::feature::Features;
use crate::limits::CACHE_KEY_PART_MAX_BYTES;
use crate::protocol::pb;
use crate::session::error::{Blank, from_message, to_message};
use anyhow::{Context as _, bail};
use buffa::EnumValue;
use hplugin::cache_backend::{
    BackendDecl, BackendFailure, FailureKind, HostRewrite, HttpsHost, OpenRequest,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---- What a backend says about itself ----

/// `env_namespace` stays behind: heph hands a backend the whole environment,
/// and nothing in it reads the name.
pub fn backend_decl_to_pb(d: &BackendDecl) -> pb::BackendDecl {
    take_apart!(let BackendDecl {
        schemes,
        accepts,
        env_namespace: _,
        kind_label,
        https_hosts,
    } = d);
    pb::BackendDecl {
        schemes: schemes.clone(),
        accepts: accepts.clone(),
        kind_label: Some(kind_label.clone()),
        https_hosts: https_hosts.iter().map(https_host_to_pb).collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

/// As the backend said it. Its schemes, hosts and patterns are checked where
/// heph registers it, with those of every other backend.
pub fn backend_decl_from_pb(d: pb::BackendDecl) -> anyhow::Result<BackendDecl> {
    let pb::BackendDecl {
        schemes,
        accepts,
        kind_label,
        https_hosts,
        __buffa_unknown_fields: _,
    } = d;
    Ok(made!(BackendDecl::new(
        schemes,
        kind_label: not_empty(kind_label, "BackendDecl.kind_label")?,
    ) {
        accepts,
        env_namespace: String::new(),
        https_hosts: each(https_hosts, "BackendDecl.https_hosts", https_host_from_pb)?,
    }))
}

fn https_host_to_pb(h: &HttpsHost) -> pb::HttpsHost {
    take_apart!(let HttpsHost { suffix, rewrites } = h);
    pb::HttpsHost {
        suffix: Some(suffix.clone()),
        rewrites: rewrites.iter().map(host_rewrite_to_pb).collect(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn https_host_from_pb(h: pb::HttpsHost) -> anyhow::Result<HttpsHost> {
    let pb::HttpsHost {
        suffix,
        rewrites,
        __buffa_unknown_fields: _,
    } = h;
    Ok(made!(HttpsHost::new(
        suffix: required(suffix, "HttpsHost.suffix")?,
        rewrites: each(rewrites, "HttpsHost.rewrites", host_rewrite_from_pb)?,
    )))
}

fn host_rewrite_to_pb(r: &HostRewrite) -> pb::HostRewrite {
    take_apart!(let HostRewrite { host, uri, options } = r);
    pb::HostRewrite {
        host: Some(host.clone()),
        uri: Some(uri.clone()),
        options: options.clone(),
        __buffa_unknown_fields: Default::default(),
    }
}

fn host_rewrite_from_pb(r: pb::HostRewrite) -> anyhow::Result<HostRewrite> {
    let pb::HostRewrite {
        host,
        uri,
        options,
        __buffa_unknown_fields: _,
    } = r;
    Ok(made!(HostRewrite::new(
        host: required(host, "HostRewrite.host")?,
        uri: required(uri, "HostRewrite.uri")?,
    ) {
        options,
    }))
}

// ---- Opening a cache ----

/// `cx` is the number of the context that the backend asks for its material.
pub fn open_to_pb(cx: u32, r: OpenRequest) -> pb::BackendOpenRequest {
    take_apart!(let OpenRequest {
        uri,
        concurrency,
        options,
        cache_env_prefix,
        env,
        credentialed,
    } = r);
    // A process can have a variable twice. `getenv` finds the first one.
    let mut by_name = BTreeMap::new();
    for (name, value) in env {
        by_name.entry(name).or_insert(value);
    }
    pb::BackendOpenRequest {
        cx: Some(cx),
        uri: Some(uri),
        // heph's own budget takes a cache's 0 for the least there can be.
        concurrency: Some(u32::try_from(concurrency).unwrap_or(u32::MAX).max(1)),
        options,
        cache_env_prefix: Some(cache_env_prefix),
        env: by_name,
        credentialed: Some(credentialed),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The context's number, and the cache to open.
pub fn open_from_pb(r: pb::BackendOpenRequest) -> anyhow::Result<(u32, OpenRequest)> {
    let pb::BackendOpenRequest {
        cx,
        uri,
        concurrency,
        options,
        cache_env_prefix,
        env,
        credentialed,
        __buffa_unknown_fields: _,
    } = r;
    let concurrency = required(concurrency, "BackendOpenRequest.concurrency")?;
    if concurrency == 0 {
        bail!("BackendOpenRequest.concurrency is 0, and it is at least 1");
    }
    let request = made!(OpenRequest::new(
        uri: required(uri, "BackendOpenRequest.uri")?,
        concurrency: usize::try_from(concurrency).context("BackendOpenRequest.concurrency")?,
    ) {
        options,
        cache_env_prefix: required(cache_env_prefix, "BackendOpenRequest.cache_env_prefix")?,
        env: env.into_iter().collect(),
        credentialed: required(credentialed, "BackendOpenRequest.credentialed")?,
    });
    Ok((required(cx, "BackendOpenRequest.cx")?, request))
}

/// What a plugin answers: the number of the opened cache and its remedy, or why there is none.
pub fn open_reply_to_pb(
    out: anyhow::Result<(u32, Option<String>)>,
    features: &Features,
) -> pb::BackendOpenReply {
    use pb::backend_open_reply::Outcome;
    let outcome = match out {
        Ok((instance, remedy)) => Outcome::from(pb::BackendOpened {
            instance: Some(instance),
            remedy,
            __buffa_unknown_fields: Default::default(),
        }),
        Err(e) => failure_to_pb(&e, features).into(),
    };
    pb::BackendOpenReply {
        outcome: Some(outcome),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The remedy is as the plugin wrote it: whoever shows it makes it fit to be shown.
pub fn open_reply_from_pb(
    r: pb::BackendOpenReply,
    from: From<'_>,
) -> anyhow::Result<(u32, Option<String>)> {
    use pb::backend_open_reply::Outcome;
    let pb::BackendOpenReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "BackendOpenReply.outcome")? {
        Outcome::Opened(opened) => {
            let pb::BackendOpened {
                instance,
                remedy,
                __buffa_unknown_fields: _,
            } = *opened;
            Ok((required(instance, "BackendOpened.instance")?, remedy))
        }
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

// ---- Failures ----

/// What becomes of a failure in a plugin's answer.
#[derive(Clone, Copy)]
pub struct From<'a> {
    pub features: &'a Features,
    /// Puts the plugin's own error through [`failed_call`](super::diag::errors::failed_call), as that of
    /// any other call that failed. Whoever made the call knows whose it is, and whether heph stopped it.
    pub failed: &'a (dyn Fn(anyhow::Error) -> anyhow::Error + Send + Sync),
}

impl std::fmt::Debug for From<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("From")
            .field("features", self.features)
            .finish_non_exhaustive()
    }
}

impl From<'_> {
    fn failure(self, f: pb::BackendFailure) -> anyhow::Error {
        failure_from_pb(f, |error| (self.failed)(from_message(error, self.features)))
    }
}

/// `error`, which a plugin answers heph with.
fn failure_to_pb(error: &anyhow::Error, features: &Features) -> pb::BackendFailure {
    failure_as(error, to_message(error, features))
}

fn failure_as(error: &anyhow::Error, message: pb::Error) -> pb::BackendFailure {
    let kind = match BackendFailure::kind_of(error) {
        FailureKind::Other => pb::FailureKind::Other,
        FailureKind::Auth => pb::FailureKind::Auth,
        FailureKind::Skip => pb::FailureKind::Skip,
        #[cfg(not(feature = "in-tree"))]
        _ => pb::FailureKind::Other,
    };
    pb::BackendFailure {
        kind: Some(kind.into()),
        error: message.into(),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The result is an error whatever is in the message. So a fault of the message
/// is added around the error that it holds, and never replaces it.
fn failure_from_pb(
    f: pb::BackendFailure,
    read: impl FnOnce(pb::Error) -> anyhow::Error,
) -> anyhow::Error {
    let pb::BackendFailure {
        kind,
        error,
        __buffa_unknown_fields: _,
    } = f;
    let error = match required_msg(error, "BackendFailure.error") {
        Ok(error) => read(error),
        Err(missing) => missing,
    };
    match kind {
        Some(EnumValue::Known(pb::FailureKind::FAILURE_KIND_OTHER)) => error,
        Some(EnumValue::Known(pb::FailureKind::FAILURE_KIND_AUTH)) => BackendFailure::auth(error),
        Some(EnumValue::Known(pb::FailureKind::FAILURE_KIND_SKIP)) => BackendFailure::skip(error),
        None | Some(EnumValue::Known(pb::FailureKind::FAILURE_KIND_UNSPECIFIED)) => {
            error.context(missing("BackendFailure.kind"))
        }
        Some(EnumValue::Unknown(n)) => error.context(format!(
            "BackendFailure.kind has the value {n}, which is unknown"
        )),
    }
}

// ---- The material ----

/// heph's answer to [`BackendContext::material`](hplugin::cache_backend::BackendContext::material).
/// `blank` is that of [`error_from_heph`].
pub fn material_reply_to_pb(
    out: anyhow::Result<pb::Material>,
    features: &Features,
    blank: Option<Blank<'_>>,
) -> pb::MaterialReply {
    use pb::material_reply::Outcome;
    pb::MaterialReply {
        outcome: Some(match out {
            Ok(material) => material.into(),
            Err(e) => Outcome::from(failure_as(&e, error_from_heph(&e, features, blank))),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `features` are the connection's. What fails here goes back to heph as the
/// failure of the op it was for.
pub fn material_reply_from_pb(
    r: pb::MaterialReply,
    features: &Features,
) -> anyhow::Result<pb::Material> {
    use pb::material_reply::Outcome;
    let pb::MaterialReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "MaterialReply.outcome")? {
        Outcome::Material(material) => Ok(*material),
        // A frame goes around the failure. A store's library that gets this as a
        // `Box<dyn Error>` loses the type of the outermost link, and the kind
        // must still be found.
        Outcome::Failure(f) => Err(failure_from_pb(*f, |error| from_message(error, features))
            .context("the host's answer to material")),
    }
}

// ---- Keys and files ----

/// The rule for a key at the top of `backend.proto`. A store of files makes
/// paths of them, so both sides hold to it.
fn check_key(key: &str, field: &'static str) -> anyhow::Result<()> {
    let of_a_part = |b: u8| b.is_ascii_alphanumeric() || b"._-@=,".contains(&b);
    let is_part = |part: &str| {
        (1..=CACHE_KEY_PART_MAX_BYTES).contains(&part.len())
            && !matches!(part, "." | "..")
            && part.bytes().all(of_a_part)
    };
    if !key.split('/').all(is_part) {
        bail!("{field} is {key:?}, which is no key of an object");
    }
    Ok(())
}

fn key_to_pb(key: &str, field: &'static str) -> anyhow::Result<Option<String>> {
    check_key(key, field)?;
    Ok(Some(key.to_owned()))
}

fn key_from_pb(key: Option<String>, field: &'static str) -> anyhow::Result<String> {
    let key = required(key, field)?;
    check_key(&key, field)?;
    Ok(key)
}

fn file_to_pb(file: &Path, field: &'static str) -> anyhow::Result<Option<String>> {
    let path = file
        .to_str()
        .with_context(|| format!("{field} is {}, which is not UTF-8", file.display()))?;
    check_file(file, field)?;
    Ok(Some(path.to_owned()))
}

fn file_from_pb(file: Option<String>, field: &'static str) -> anyhow::Result<PathBuf> {
    let file = PathBuf::from(required(file, field)?);
    check_file(&file, field)?;
    Ok(file)
}

fn check_file(file: &Path, field: &'static str) -> anyhow::Result<()> {
    if !file.is_absolute() {
        bail!("{field} is {}, which is not absolute", file.display());
    }
    Ok(())
}

// ---- `get_to_file` and `put_from_file` ----

pub fn get_to_file_to_pb(key: &str, dest: &Path) -> anyhow::Result<pb::GetToFileRequest> {
    Ok(pb::GetToFileRequest {
        key: key_to_pb(key, "GetToFileRequest.key")?,
        dest: file_to_pb(dest, "GetToFileRequest.dest")?,
        __buffa_unknown_fields: Default::default(),
    })
}

/// The key, and the file to write to.
pub fn get_to_file_from_pb(r: pb::GetToFileRequest) -> anyhow::Result<(String, PathBuf)> {
    let pb::GetToFileRequest {
        key,
        dest,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        key_from_pb(key, "GetToFileRequest.key")?,
        file_from_pb(dest, "GetToFileRequest.dest")?,
    ))
}

pub fn get_to_file_reply_to_pb(
    out: anyhow::Result<Option<u64>>,
    features: &Features,
) -> pb::GetToFileReply {
    use pb::get_to_file_reply::{Outcome, Written};
    let outcome = match out {
        Ok(Some(size)) => Outcome::from(Written {
            size: Some(size),
            __buffa_unknown_fields: Default::default(),
        }),
        Ok(None) => pb::NoObject::default().into(),
        Err(e) => failure_to_pb(&e, features).into(),
    };
    pb::GetToFileReply {
        outcome: Some(outcome),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn get_to_file_reply_from_pb(
    r: pb::GetToFileReply,
    from: From<'_>,
) -> anyhow::Result<Option<u64>> {
    use pb::get_to_file_reply::{Outcome, Written};
    let pb::GetToFileReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "GetToFileReply.outcome")? {
        Outcome::Written(written) => {
            let Written {
                size,
                __buffa_unknown_fields: _,
            } = *written;
            required(size, "GetToFileReply.Written.size").map(Some)
        }
        Outcome::NoObject(_) => Ok(None),
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

pub fn put_from_file_to_pb(key: &str, src: &Path) -> anyhow::Result<pb::PutFromFileRequest> {
    Ok(pb::PutFromFileRequest {
        key: key_to_pb(key, "PutFromFileRequest.key")?,
        src: file_to_pb(src, "PutFromFileRequest.src")?,
        __buffa_unknown_fields: Default::default(),
    })
}

/// The key, and the file to read.
pub fn put_from_file_from_pb(r: pb::PutFromFileRequest) -> anyhow::Result<(String, PathBuf)> {
    let pb::PutFromFileRequest {
        key,
        src,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        key_from_pb(key, "PutFromFileRequest.key")?,
        file_from_pb(src, "PutFromFileRequest.src")?,
    ))
}

pub fn put_from_file_reply_to_pb(
    out: anyhow::Result<()>,
    features: &Features,
) -> pb::PutFromFileReply {
    use pb::put_from_file_reply::{Outcome, Stored};
    pb::PutFromFileReply {
        outcome: Some(match out {
            Ok(()) => Outcome::from(Stored::default()),
            Err(e) => failure_to_pb(&e, features).into(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn put_from_file_reply_from_pb(r: pb::PutFromFileReply, from: From<'_>) -> anyhow::Result<()> {
    use pb::put_from_file_reply::Outcome;
    let pb::PutFromFileReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "PutFromFileReply.outcome")? {
        Outcome::Stored(_) => Ok(()),
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

// ---- `read_small` and `write_small` ----

pub fn read_small_to_pb(key: &str) -> anyhow::Result<pb::ReadSmallRequest> {
    Ok(pb::ReadSmallRequest {
        key: key_to_pb(key, "ReadSmallRequest.key")?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn read_small_from_pb(r: pb::ReadSmallRequest) -> anyhow::Result<String> {
    let pb::ReadSmallRequest {
        key,
        __buffa_unknown_fields: _,
    } = r;
    key_from_pb(key, "ReadSmallRequest.key")
}

pub fn read_small_reply_to_pb(
    out: anyhow::Result<Option<Vec<u8>>>,
    features: &Features,
) -> pb::ReadSmallReply {
    use pb::read_small_reply::{Object, Outcome};
    let outcome = match out {
        Ok(Some(content)) => Outcome::from(Object {
            content: Some(content),
            __buffa_unknown_fields: Default::default(),
        }),
        Ok(None) => pb::NoObject::default().into(),
        Err(e) => failure_to_pb(&e, features).into(),
    };
    pb::ReadSmallReply {
        outcome: Some(outcome),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn read_small_reply_from_pb(
    r: pb::ReadSmallReply,
    from: From<'_>,
) -> anyhow::Result<Option<Vec<u8>>> {
    use pb::read_small_reply::{Object, Outcome};
    let pb::ReadSmallReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "ReadSmallReply.outcome")? {
        Outcome::Object(object) => {
            let Object {
                content,
                __buffa_unknown_fields: _,
            } = *object;
            required(content, "ReadSmallReply.Object.content").map(Some)
        }
        Outcome::NoObject(_) => Ok(None),
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

pub fn write_small_to_pb(key: &str, content: &[u8]) -> anyhow::Result<pb::WriteSmallRequest> {
    Ok(pb::WriteSmallRequest {
        key: key_to_pb(key, "WriteSmallRequest.key")?,
        content: Some(content.to_vec()),
        __buffa_unknown_fields: Default::default(),
    })
}

/// The key, and the object to store.
pub fn write_small_from_pb(r: pb::WriteSmallRequest) -> anyhow::Result<(String, Vec<u8>)> {
    let pb::WriteSmallRequest {
        key,
        content,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        key_from_pb(key, "WriteSmallRequest.key")?,
        required(content, "WriteSmallRequest.content")?,
    ))
}

pub fn write_small_reply_to_pb(
    out: anyhow::Result<()>,
    features: &Features,
) -> pb::WriteSmallReply {
    use pb::write_small_reply::{Outcome, Stored};
    pb::WriteSmallReply {
        outcome: Some(match out {
            Ok(()) => Outcome::from(Stored::default()),
            Err(e) => failure_to_pb(&e, features).into(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn write_small_reply_from_pb(r: pb::WriteSmallReply, from: From<'_>) -> anyhow::Result<()> {
    use pb::write_small_reply::Outcome;
    let pb::WriteSmallReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "WriteSmallReply.outcome")? {
        Outcome::Stored(_) => Ok(()),
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

// ---- `exists` and `list_names` ----

pub fn exists_to_pb(key: &str) -> anyhow::Result<pb::ExistsRequest> {
    Ok(pb::ExistsRequest {
        key: key_to_pb(key, "ExistsRequest.key")?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn exists_from_pb(r: pb::ExistsRequest) -> anyhow::Result<String> {
    let pb::ExistsRequest {
        key,
        __buffa_unknown_fields: _,
    } = r;
    key_from_pb(key, "ExistsRequest.key")
}

pub fn exists_reply_to_pb(out: anyhow::Result<bool>, features: &Features) -> pb::ExistsReply {
    use pb::exists_reply::{Object, Outcome};
    pb::ExistsReply {
        outcome: Some(match out {
            Ok(true) => Outcome::from(Object::default()),
            Ok(false) => pb::NoObject::default().into(),
            Err(e) => failure_to_pb(&e, features).into(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn exists_reply_from_pb(r: pb::ExistsReply, from: From<'_>) -> anyhow::Result<bool> {
    use pb::exists_reply::Outcome;
    let pb::ExistsReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "ExistsReply.outcome")? {
        Outcome::Object(_) => Ok(true),
        Outcome::NoObject(_) => Ok(false),
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

const PREFIX: &str = "ListNamesRequest.prefix";

/// The one `/` that a prefix may end with means nothing.
fn check_prefix(prefix: &str) -> anyhow::Result<()> {
    check_key(prefix.strip_suffix('/').unwrap_or(prefix), PREFIX)
}

pub fn list_names_to_pb(prefix: &str) -> anyhow::Result<pb::ListNamesRequest> {
    check_prefix(prefix)?;
    Ok(pb::ListNamesRequest {
        prefix: Some(prefix.to_owned()),
        __buffa_unknown_fields: Default::default(),
    })
}

/// The prefix as heph wrote it, with its `/` if it had one.
pub fn list_names_from_pb(r: pb::ListNamesRequest) -> anyhow::Result<String> {
    let pb::ListNamesRequest {
        prefix,
        __buffa_unknown_fields: _,
    } = r;
    let prefix = required(prefix, PREFIX)?;
    check_prefix(&prefix)?;
    Ok(prefix)
}

pub fn list_names_reply_to_pb(
    out: anyhow::Result<Vec<String>>,
    features: &Features,
) -> pb::ListNamesReply {
    use pb::list_names_reply::{Names, Outcome};
    pb::ListNamesReply {
        outcome: Some(match out {
            Ok(names) => Outcome::from(Names {
                names,
                __buffa_unknown_fields: Default::default(),
            }),
            Err(e) => failure_to_pb(&e, features).into(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The names as the store has them, even a name that heph gives to no object.
/// Others can write to the store, and one such name must not fail the listing.
pub fn list_names_reply_from_pb(
    r: pb::ListNamesReply,
    from: From<'_>,
) -> anyhow::Result<Vec<String>> {
    use pb::list_names_reply::{Names, Outcome};
    let pb::ListNamesReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    match required(outcome, "ListNamesReply.outcome")? {
        Outcome::Names(names) => {
            let Names {
                names,
                __buffa_unknown_fields: _,
            } = *names;
            Ok(names)
        }
        Outcome::Failure(f) => Err(from.failure(*f)),
    }
}

#[cfg(test)]
mod tests;
