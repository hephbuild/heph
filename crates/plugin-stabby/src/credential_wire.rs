//! The reply envelope of the credential seam (presenters, sources and the
//! source context, since ABI 0.25.0). Shared by host and guest, so the two
//! ends cannot drift apart.
//!
//! One tag byte, then the body: [`OK`] and the answer as serde-JSON, or
//! [`ERR`] and an encoded `plugin.v1.Error` (the shape every error crosses
//! the seam in, so a chain stays a chain). An empty or unknown-tag reply is
//! malformed, never read as success.

use stabby::vec::Vec as SVec;

/// The call answered; the body is its JSON.
pub const OK: u8 = 0;
/// The call failed; the body is an encoded `plugin.v1.Error`.
pub const ERR: u8 = 1;

/// `body` behind `tag`, as one seam reply.
pub fn reply(tag: u8, body: &[u8]) -> SVec<u8> {
    let mut out = SVec::with_capacity(body.len() + 1);
    out.push(tag);
    out.copy_extend(body);
    out
}

/// A decoded reply: the answer's JSON, or the encoded error.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Ok(&'a [u8]),
    Err(&'a [u8]),
}

/// Split `bytes` into its tag's reply. `None` for an empty reply or an
/// unknown tag: a peer from another ABI, which the version check should
/// have refused.
pub fn decode(bytes: &[u8]) -> Option<Reply<'_>> {
    match bytes.split_first() {
        Some((&OK, body)) => Some(Reply::Ok(body)),
        Some((&ERR, body)) => Some(Reply::Err(body)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_round_trips_and_garbage_is_not_success() {
        let ok = reply(OK, b"{\"a\":1}");
        assert_eq!(decode(&ok), Some(Reply::Ok(b"{\"a\":1}".as_slice())));
        let err = reply(ERR, b"\x08\x01");
        assert_eq!(decode(&err), Some(Reply::Err(b"\x08\x01".as_slice())));
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[7, 1, 2]), None);
    }
}
