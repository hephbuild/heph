//! The byte framing of the cache backend seam (since ABI 0.26.0). Shared by
//! host and guest, so the two ends cannot drift apart.
//!
//! A reply is one tag byte, then the body:
//! - [`OK`]: the answer, serde-JSON for every call but `READ_SMALL`, whose
//!   body is [`small_reply`]'s: one present byte, then the object's raw bytes.
//! - [`ERR`]: a 4-byte little-endian failure kind ([`KIND_OTHER`],
//!   [`KIND_AUTH`], [`KIND_SKIP`]), then an encoded `plugin.v1.Error` (a chain stays a
//!   chain). Zero, an unknown kind, or a body too short to hold one all read
//!   as [`KIND_OTHER`]: a kind this end does not know is never taken for a
//!   refused credential.
//!
//! An empty or unknown-tag reply is malformed, never read as success.
//!
//! `WRITE_SMALL`'s request carries raw bytes too ([`write_small_request`]): a
//! 4-byte little-endian header length, the JSON header, then the bytes. No
//! base64: a manifest crosses at its own size.

use stabby::vec::Vec as SVec;

/// The call answered.
pub const OK: u8 = 0;
/// The call failed.
pub const ERR: u8 = 1;

/// A failure that is not a refused credential.
pub const KIND_OTHER: u32 = 0;
/// The store refused the credential.
pub const KIND_AUTH: u32 = 1;
/// The host's credential made the operation skip (`FailureKind::Skip`).
pub const KIND_SKIP: u32 = 2;

/// An answer, as one seam reply.
pub fn ok(body: &[u8]) -> SVec<u8> {
    let mut out = SVec::with_capacity(body.len() + 1);
    out.push(OK);
    out.copy_extend(body);
    out
}

/// A failure of `kind`, `error` an encoded `plugin.v1.Error`.
pub fn err(kind: u32, error: &[u8]) -> SVec<u8> {
    let mut out = SVec::with_capacity(error.len() + 5);
    out.push(ERR);
    out.copy_extend(&kind.to_le_bytes());
    out.copy_extend(error);
    out
}

/// A decoded reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Ok(&'a [u8]),
    Err { kind: u32, error: &'a [u8] },
}

/// Split `bytes` into its reply. `None` for an empty reply or an unknown
/// tag: a peer from another ABI, which the version check should have refused.
pub fn decode(bytes: &[u8]) -> Option<Reply<'_>> {
    match bytes.split_first() {
        Some((&OK, body)) => Some(Reply::Ok(body)),
        Some((&ERR, body)) => Some(match body.split_first_chunk::<4>() {
            Some((kind, error)) => Reply::Err {
                kind: match u32::from_le_bytes(*kind) {
                    k @ (KIND_AUTH | KIND_SKIP) => k,
                    _ => KIND_OTHER,
                },
                error,
            },
            None => Reply::Err {
                kind: KIND_OTHER,
                error: body,
            },
        }),
        _ => None,
    }
}

/// `READ_SMALL`'s answer body: absent, or present and its bytes.
pub fn small_reply(object: Option<&[u8]>) -> SVec<u8> {
    let bytes = object.unwrap_or_default();
    let mut out = SVec::with_capacity(bytes.len() + 2);
    out.push(OK);
    out.push(u8::from(object.is_some()));
    out.copy_extend(bytes);
    out
}

/// `READ_SMALL`'s answer from its body. `None` for a body that is neither.
pub fn decode_small(body: &[u8]) -> Option<Option<&[u8]>> {
    match body.split_first() {
        Some((0, [])) => Some(None),
        Some((1, bytes)) => Some(Some(bytes)),
        _ => None,
    }
}

/// `WRITE_SMALL`'s request: `header` (JSON) and the object's bytes.
pub fn write_small_request(header: &[u8], bytes: &[u8]) -> Option<SVec<u8>> {
    let len = u32::try_from(header.len()).ok()?;
    let mut out = SVec::with_capacity(4 + header.len() + bytes.len());
    out.copy_extend(&len.to_le_bytes());
    out.copy_extend(header);
    out.copy_extend(bytes);
    Some(out)
}

/// `WRITE_SMALL`'s header and bytes. `None` for a request too short for the
/// header it declares.
pub fn decode_write_small(req: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = req.split_first_chunk::<4>()?;
    let len = usize::try_from(u32::from_le_bytes(*len)).ok()?;
    (rest.len() >= len).then(|| rest.split_at(len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_round_trips_and_garbage_is_not_success() {
        assert_eq!(decode(&ok(b"[1]")), Some(Reply::Ok(b"[1]".as_slice())));
        assert_eq!(
            decode(&err(KIND_AUTH, b"\x08\x01")),
            Some(Reply::Err {
                kind: KIND_AUTH,
                error: b"\x08\x01".as_slice()
            })
        );
        assert_eq!(
            decode(&err(KIND_SKIP, b"s")),
            Some(Reply::Err {
                kind: KIND_SKIP,
                error: b"s".as_slice()
            })
        );
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[7, 1, 2]), None);
    }

    /// D23: the Other arm. A kind from a newer peer is not a refused
    /// credential to this one.
    #[test]
    fn an_unknown_auth_failure_kind_is_a_generic_failure() {
        for unknown in [3, 7, u32::MAX] {
            assert_eq!(
                decode(&err(unknown, b"e")),
                Some(Reply::Err {
                    kind: KIND_OTHER,
                    error: b"e".as_slice()
                }),
                "{unknown}"
            );
        }
    }

    /// D23: zero, or a body with no kind in it, decodes as Other.
    #[test]
    fn an_unset_auth_failure_kind_is_a_generic_failure() {
        assert_eq!(
            decode(&err(0, b"e")),
            Some(Reply::Err {
                kind: KIND_OTHER,
                error: b"e".as_slice()
            })
        );
        for short in [&[ERR][..], &[ERR, 1], &[ERR, 1, 0, 0]] {
            assert!(
                matches!(
                    decode(short),
                    Some(Reply::Err {
                        kind: KIND_OTHER,
                        ..
                    })
                ),
                "{short:?}"
            );
        }
    }

    #[test]
    fn a_small_reply_round_trips_present_absent_and_empty() {
        for object in [None, Some(&b""[..]), Some(&b"\x00\x01manifest"[..])] {
            let reply = small_reply(object);
            let Some(Reply::Ok(body)) = decode(&reply) else {
                panic!("not ok: {reply:?}");
            };
            assert_eq!(decode_small(body), Some(object));
        }
        assert_eq!(decode_small(&[]), None);
        assert_eq!(decode_small(&[0, 1]), None, "absent carries no bytes");
        assert_eq!(decode_small(&[2]), None);
    }

    #[test]
    fn a_write_small_request_round_trips_and_a_short_one_is_refused() {
        let big = vec![0xa5; 1 << 20];
        for bytes in [&b""[..], &big[..]] {
            let req = write_small_request(b"{\"id\":1}", bytes).expect("frame");
            assert_eq!(decode_write_small(&req), Some((&b"{\"id\":1}"[..], bytes)));
        }
        assert_eq!(decode_write_small(&[3, 0, 0]), None);
        assert_eq!(decode_write_small(&[9, 0, 0, 0, b'{']), None);
    }
}
