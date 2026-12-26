//! A target whose one output is a single file whose bytes the driver holds in
//! memory: the `textfile` and `template` drivers.

use hplugin::driver::{RunResponse, outputartifact};
use xxhash_rust::xxh3::Xxh3;

/// `out` under package `pkg`: `<pkg>/<out>`, or `out` itself in the root
/// package.
pub(crate) fn pkg_out(pkg: &str, out: String) -> String {
    if pkg.is_empty() {
        out
    } else {
        format!("{pkg}/{out}")
    }
}

/// Heads the bytes a raw file's hashout is taken over.
const HASHOUT_FORMAT: &[u8] = b"heph-raw-file-v1\0";

/// Feeds `field` to `h` behind its length, so that it cannot run into the next
/// one.
pub(crate) fn hash_field(h: &mut Xxh3, field: &[u8]) {
    h.update(&(field.len() as u64).to_le_bytes());
    h.update(field);
}

/// The run's one artifact: `data` as a raw file at `out`, named after `out`'s
/// file name.
///
/// Its hashout is xxh3 over [`HASHOUT_FORMAT`], `data` and `out`, each behind
/// its length ([`hash_field`]), and the executable bit as one byte, in unpadded
/// lowercase hex. A consumer's key holds the hashout and nothing else of the
/// file, so two files that differ in any of the three must never share one.
/// Changing these bytes moves the key of every consumer.
pub(crate) fn raw_file_response(data: Vec<u8>, out: &str, executable: bool) -> RunResponse {
    let mut h = Xxh3::new();
    h.update(HASHOUT_FORMAT);
    hash_field(&mut h, &data);
    hash_field(&mut h, out.as_bytes());
    h.update(&[u8::from(executable)]);
    let hashout = format!("{:x}", h.digest());

    let name = std::path::Path::new(out)
        .file_name()
        .map_or_else(|| out.to_string(), |s| s.to_string_lossy().into_owned());

    RunResponse {
        artifacts: vec![outputartifact::OutputArtifact {
            group: String::new(),
            name,
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                data,
                path: out.to_string(),
                x: executable,
            }),
            hashout,
        }],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hashout(data: &str, out: &str, executable: bool) -> String {
        raw_file_response(data.as_bytes().to_vec(), out, executable)
            .artifacts
            .remove(0)
            .hashout
    }

    /// The first pair is `textfile(text = "A", out = "q/p/z")` and
    /// `textfile(text = "Ap/q/", out = "z")` in package `p`.
    #[test]
    fn two_files_never_share_a_hashout() {
        for (a, b) in [
            (("A", "p/q/p/z", false), ("Ap/q/", "p/z", false)),
            (("", "ab", false), ("a", "b", false)),
            (("a", "b", true), ("a", "b", false)),
            (("a", "b\u{1}", false), ("a", "b", true)),
        ] {
            assert_ne!(
                hashout(a.0, a.1, a.2),
                hashout(b.0, b.1, b.2),
                "{a:?} and {b:?}"
            );
        }
    }
}
