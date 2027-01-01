//! Checks a signature (AWS Signature Version 4) as S3 does, from the request it
//! receives. It is written from AWS's description and shares no code with the
//! signer, so a bug in the signer cannot hide here too.
//!
//! This is test code only. The unit tests of this crate check it against AWS's
//! published examples. The fake stores of `crates/e2e` and `crates/bin-e2e`
//! include this file by its path, so they check requests in the same way.

use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
    assert!(
        key.len() <= 64,
        "this HMAC does not support a key of more than 64 bytes"
    );
    let pad = |x: u8| -> Vec<u8> {
        (0..64)
            .map(|i| key.get(i).copied().unwrap_or(0) ^ x)
            .collect()
    };
    let inner = Sha256::digest([pad(0x36), message.to_vec()].concat());
    Sha256::digest([pad(0x5c), inner.to_vec()].concat()).to_vec()
}

fn decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next().expect("hex"), bytes.next().expect("hex")];
            out.extend(hex::decode(hex).expect("hex"));
        } else {
            out.push(b);
        }
    }
    out
}

fn encode(bytes: &[u8], keep_slash: bool) -> String {
    bytes
        .iter()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(*b).to_string()
            }
            b'/' if keep_slash => "/".to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// The signature of a request for `target`, the path and query as sent. It
/// covers all of `headers`.
pub fn signature(
    method: &str,
    target: &str,
    headers: &BTreeMap<String, String>,
    secret: &str,
    region: &str,
) -> String {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut query: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .map(|(k, v)| (encode(&decode(k), false), encode(&decode(v), false)))
        .collect();
    query.sort();
    let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let lines: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    let canonical = format!(
        "{method}\n{}\n{}\n{lines}\n{}\n{}",
        encode(&decode(path), true),
        query.join("&"),
        names.join(";"),
        headers["x-amz-content-sha256"],
    );
    let time = &headers["x-amz-date"];
    let day = time.split('T').next().expect("a day");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{time}\n{day}/{region}/s3/aws4_request\n{}",
        hex::encode(Sha256::digest(canonical))
    );
    let key = [day, region, "s3", "aws4_request"]
        .iter()
        .fold(format!("AWS4{secret}").into_bytes(), |key, part| {
            hmac(&key, part.as_bytes())
        });
    hex::encode(hmac(&key, to_sign.as_bytes()))
}

/// Checks a GET as S3 does, from its head as received. S3 requires that the
/// signature covers the host and every `x-amz-*` header.
pub fn verify(head: &str, key_id: &str, secret: &str, region: &str) -> Result<(), String> {
    let mut lines = head.lines();
    let target = lines
        .next()
        .and_then(|l| l.strip_prefix("GET ")?.strip_suffix(" HTTP/1.1"))
        .ok_or("not a GET")?;
    let mut headers: BTreeMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let auth = headers.remove("authorization").ok_or("not signed")?;
    headers.retain(|k, _| k == "host" || k.starts_with("x-amz-"));
    for name in ["host", "x-amz-date", "x-amz-content-sha256"] {
        if !headers.contains_key(name) {
            return Err(format!("no `{name}`"));
        }
    }
    let time = headers.get("x-amz-date").ok_or("no `x-amz-date`")?;
    let day = time.split('T').next().unwrap_or_default();
    let names: Vec<&str> = headers.keys().map(String::as_str).collect();
    let want = format!(
        "AWS4-HMAC-SHA256 Credential={key_id}/{day}/{region}/s3/aws4_request, \
         SignedHeaders={}, Signature={}",
        names.join(";"),
        signature("GET", target, &headers, secret, region)
    );
    if auth == want {
        Ok(())
    } else {
        Err(format!("signed `{auth}`, not `{want}`"))
    }
}
