//! Decoding a compressed release asset.
//!
//! heph's releases publish each binary and plugin twice: as-is, and
//! zstd-compressed beside it under the same name plus [`ZSTD_SUFFIX`]. A
//! downloader that fetched the compressed one decodes it here before the
//! file is checked and installed.
//!
//! The input is treated as hostile: the decoder's window is capped (so a
//! frame cannot ask for an unbounded buffer), the decoded size is capped by the
//! caller, and a stream that ends mid-frame is an error rather than a short
//! file.

use std::io::{Read, Write};

use anyhow::Context;

/// The suffix a zstd-compressed release asset carries after the plain asset's
/// name: `heph_linux_amd64` → `heph_linux_amd64.zst`.
pub const ZSTD_SUFFIX: &str = ".zst";

/// The `encoding` a plugin manifest names a zstd-compressed artifact with.
pub const ZSTD_ENCODING: &str = "zstd";

/// The largest window a frame may ask for: 2^27 = 128 MiB, what `zstd --long`
/// writes and what the `zstd` CLI decodes without extra flags.
const WINDOW_LOG_MAX: u32 = 27;

/// Decode the zstd stream `src` into `dst`, returning the decoded length.
/// Fails once more than `limit` bytes would be written, on a stream that is not
/// zstd, on one that ends before its last frame does, and on one that decodes
/// to nothing: no release asset is empty.
pub fn zstd_decode(
    src: impl Read,
    dst: &mut (impl Write + ?Sized),
    limit: u64,
) -> anyhow::Result<u64> {
    let mut decoder = zstd::stream::read::Decoder::new(src).context("starting zstd decoder")?;
    decoder
        .window_log_max(WINDOW_LOG_MAX)
        .context("bounding the zstd window")?;
    // One byte past the limit tells "exactly at the limit" from "over it".
    let mut bounded = decoder.take(limit.saturating_add(1));
    let written = std::io::copy(&mut bounded, dst).context("decoding zstd stream")?;
    if written > limit {
        anyhow::bail!("decoded zstd stream is larger than the {limit}-byte limit");
    }
    if written == 0 {
        anyhow::bail!("decoded zstd stream is empty");
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(data: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(data, 19).unwrap()
    }

    #[test]
    fn round_trips() {
        let data: Vec<u8> = (0..200_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let mut out = Vec::new();
        let n = zstd_decode(compress(&data).as_slice(), &mut out, u64::MAX).unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(out, data);
    }

    /// Two frames back to back (what `cat a.zst b.zst` gives) decode as one.
    #[test]
    fn decodes_concatenated_frames() {
        let mut input = compress(b"hello ");
        input.extend(compress(b"world"));
        let mut out = Vec::new();
        zstd_decode(input.as_slice(), &mut out, u64::MAX).unwrap();
        assert_eq!(out, b"hello world");
    }

    /// Decoding exactly `limit` bytes is fine; one more is refused. A small
    /// compressed file that expands without bound is the case this guards.
    #[test]
    fn refuses_output_past_the_limit() {
        let data = vec![0u8; 1 << 20];
        let input = compress(&data);
        assert!(input.len() < 1024, "fixture must be a high-ratio bomb");

        let mut out = Vec::new();
        zstd_decode(input.as_slice(), &mut out, 1 << 20).unwrap();

        let err = zstd_decode(input.as_slice(), &mut Vec::new(), (1 << 20) - 1).unwrap_err();
        assert!(format!("{err:#}").contains("limit"), "got: {err:#}");
    }

    /// A download cut short must not install a truncated binary.
    #[test]
    fn refuses_a_truncated_stream() {
        let data: Vec<u8> = (0..100_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let input = compress(&data);
        let cut = &input[..input.len() / 2];
        let err = zstd_decode(cut, &mut Vec::new(), u64::MAX).unwrap_err();
        assert!(format!("{err:#}").contains("zstd"), "got: {err:#}");
    }

    /// An error page served as a 200 is not a zstd stream.
    #[test]
    fn refuses_input_that_is_not_zstd() {
        let err =
            zstd_decode(&b"<html>Not Found</html>"[..], &mut Vec::new(), u64::MAX).unwrap_err();
        assert!(format!("{err:#}").contains("zstd"), "got: {err:#}");
    }

    /// An empty body, or a valid frame of nothing, must not install an empty
    /// file as a binary.
    #[test]
    fn refuses_empty_output() {
        zstd_decode(&b""[..], &mut Vec::new(), u64::MAX).unwrap_err();
        let err = zstd_decode(compress(b"").as_slice(), &mut Vec::new(), u64::MAX).unwrap_err();
        assert!(format!("{err:#}").contains("empty"), "got: {err:#}");
    }
}
