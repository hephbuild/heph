//! Decoding a compressed release asset.
//!
//! heph's releases publish each binary and plugin twice: as-is, and
//! zstd-compressed beside it under the same name plus [`ZSTD_SUFFIX`]. A
//! downloader that fetched the compressed one decodes it here before the
//! file is checked and installed. A plugin manifest may also name a
//! gzip-compressed artifact ([`GZIP_ENCODING`]).
//!
//! The input is treated as hostile: zstd's window is capped (so a frame
//! cannot ask for an unbounded buffer), the decoded size is capped by the
//! caller, and a stream that ends mid-frame (or mid-member) is an error rather
//! than a short file. Each codec has its own cargo feature, so a crate links
//! only the codec it decodes.

use std::io::{Read, Write};

use anyhow::Context;

/// The suffix a zstd-compressed release asset carries after the plain asset's
/// name: `heph_linux_amd64` → `heph_linux_amd64.zst`.
#[cfg(feature = "zstd")]
pub const ZSTD_SUFFIX: &str = ".zst";

/// The `encoding` a plugin manifest names a zstd-compressed artifact with.
#[cfg(feature = "zstd")]
pub const ZSTD_ENCODING: &str = "zstd";

/// The `encoding` a plugin manifest names a gzip-compressed artifact with.
#[cfg(feature = "gzip")]
pub const GZIP_ENCODING: &str = "gzip";

/// The largest window a frame may ask for: 2^27 = 128 MiB, what `zstd --long`
/// writes and what the `zstd` CLI decodes without extra flags.
#[cfg(feature = "zstd")]
const WINDOW_LOG_MAX: u32 = 27;

/// Decode the zstd stream `src` into `dst`, returning the decoded length.
/// Fails once more than `limit` bytes would be written, on a stream that is not
/// zstd, on one that ends before its last frame does, and on one that decodes
/// to nothing: no release asset is empty.
#[cfg(feature = "zstd")]
pub fn zstd_decode(
    src: impl Read,
    dst: &mut (impl Write + ?Sized),
    limit: u64,
) -> anyhow::Result<u64> {
    let mut decoder = zstd::stream::read::Decoder::new(src).context("starting zstd decoder")?;
    decoder
        .window_log_max(WINDOW_LOG_MAX)
        .context("bounding the zstd window")?;
    copy_bounded(decoder, dst, limit, "zstd")
}

/// Decode the gzip stream `src` into `dst`, returning the decoded length.
/// Several members back to back decode as one, as `gzip -d` reads them. Fails
/// once more than `limit` bytes would be written, on a stream that is not
/// gzip, on one that ends before its last member does (each member's CRC and
/// length are checked), and on one that decodes to nothing.
#[cfg(feature = "gzip")]
pub fn gzip_decode(
    src: impl Read,
    dst: &mut (impl Write + ?Sized),
    limit: u64,
) -> anyhow::Result<u64> {
    copy_bounded(flate2::read::MultiGzDecoder::new(src), dst, limit, "gzip")
}

/// Copy a decoder's output into `dst`, refusing more than `limit` bytes and
/// an empty result.
fn copy_bounded(
    decoder: impl Read,
    dst: &mut (impl Write + ?Sized),
    limit: u64,
    codec: &str,
) -> anyhow::Result<u64> {
    // One byte past the limit tells "exactly at the limit" from "over it".
    let mut bounded = decoder.take(limit.saturating_add(1));
    let written =
        std::io::copy(&mut bounded, dst).with_context(|| format!("decoding {codec} stream"))?;
    if written > limit {
        anyhow::bail!("decoded {codec} stream is larger than the {limit}-byte limit");
    }
    if written == 0 {
        anyhow::bail!("decoded {codec} stream is empty");
    }
    Ok(written)
}

/// The same cases for each codec: `compress` encodes one stream (one frame or
/// member), `decode` is the codec's entry point, `name` what its errors say.
#[cfg(test)]
macro_rules! codec_tests {
    ($module:ident, $compress:expr, $decode:path, $name:literal) => {
        mod $module {
            use super::*;

            fn compress(data: &[u8]) -> Vec<u8> {
                ($compress)(data)
            }

            #[test]
            fn round_trips() {
                let data: Vec<u8> = (0..200_000u32)
                    .flat_map(|i| (i % 251).to_le_bytes())
                    .collect();
                let mut out = Vec::new();
                let n = $decode(compress(&data).as_slice(), &mut out, u64::MAX).unwrap();
                assert_eq!(n, data.len() as u64);
                assert_eq!(out, data);
            }

            /// Two frames (or members) back to back, what `cat a b` gives,
            /// decode as one.
            #[test]
            fn decodes_concatenated_streams() {
                let mut input = compress(b"hello ");
                input.extend(compress(b"world"));
                let mut out = Vec::new();
                $decode(input.as_slice(), &mut out, u64::MAX).unwrap();
                assert_eq!(out, b"hello world");
            }

            /// Decoding exactly `limit` bytes is fine; one more is refused. A
            /// small compressed file that expands without bound is the case
            /// this guards.
            #[test]
            fn refuses_output_past_the_limit() {
                let data = vec![0u8; 1 << 20];
                let input = compress(&data);
                assert!(input.len() < 2048, "fixture must be a high-ratio bomb");

                let mut out = Vec::new();
                $decode(input.as_slice(), &mut out, 1 << 20).unwrap();

                let err = $decode(input.as_slice(), &mut Vec::new(), (1 << 20) - 1).unwrap_err();
                assert!(format!("{err:#}").contains("limit"), "got: {err:#}");
            }

            /// A download cut short must not install a truncated binary.
            #[test]
            fn refuses_a_truncated_stream() {
                let data: Vec<u8> = (0..100_000u32).flat_map(|i| i.to_le_bytes()).collect();
                let input = compress(&data);
                let cut = &input[..input.len() / 2];
                let err = $decode(cut, &mut Vec::new(), u64::MAX).unwrap_err();
                assert!(format!("{err:#}").contains($name), "got: {err:#}");
            }

            /// An error page served as a 200 is not a compressed stream.
            #[test]
            fn refuses_input_that_is_not_compressed() {
                let err =
                    $decode(&b"<html>Not Found</html>"[..], &mut Vec::new(), u64::MAX).unwrap_err();
                assert!(format!("{err:#}").contains($name), "got: {err:#}");
            }

            /// An empty body, or a valid stream of nothing, must not install
            /// an empty file as a binary.
            #[test]
            fn refuses_empty_output() {
                $decode(&b""[..], &mut Vec::new(), u64::MAX).unwrap_err();
                let err = $decode(compress(b"").as_slice(), &mut Vec::new(), u64::MAX).unwrap_err();
                assert!(format!("{err:#}").contains("empty"), "got: {err:#}");
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "zstd")]
    codec_tests!(
        zstd_tests,
        |data: &[u8]| zstd::stream::encode_all(data, 19).unwrap(),
        zstd_decode,
        "zstd"
    );

    #[cfg(feature = "gzip")]
    codec_tests!(
        gzip_tests,
        |data: &[u8]| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        },
        gzip_decode,
        "gzip"
    );
}
