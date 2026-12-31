//! Decides whether the bytes of an artifact are worth compressing.
//!
//! Every cache artifact is a tar, so the first bytes of the blob only say that it
//! is a tar. The scan looks at the *members* of the tar instead: a container image
//! layer, a `.tar.gz`, a jar, a PNG. To compress those a second time costs CPU on
//! every write and every read, and makes them slightly larger.
//!
//! The scan is cheap enough to run each time an artifact is stored.
//! `tar::entries_with_seek` reads the 512-byte header of each member and seeks
//! past its data. So a 500 MB image tar with few members costs a few seeks and a
//! few small reads. Nothing is compressed or decoded.
//!
//! Members count by their size, so their order does not matter. A container image
//! export may start with `manifest.json` and a config blob, but its layers hold
//! most of the bytes and decide the verdict.
//!
//! The verdict is only a hint for code that compresses. It must never reach a
//! hash or a cache key: an artifact is the same whether it is compressed or not.

use anyhow::Context;
use std::io::{Read, Seek};

/// The magic number of a format whose payload is already compressed.
struct Signature {
    /// Byte offset of `magic` within the member.
    offset: usize,
    magic: &'static [u8],
    /// Short name, for the log line that says why compression was skipped.
    label: &'static str,
}

/// Makes one row of [`SIGNATURES`]. rustfmt keeps a call on one line, but not a
/// struct literal, and the table is easier to read with one row per line.
const fn sig(offset: usize, magic: &'static [u8], label: &'static str) -> Signature {
    Signature {
        offset,
        magic,
        label,
    }
}

/// Formats that occur in a build cache and do not get smaller when compressed
/// again. The list is short on purpose. A missing format only costs a useless
/// gzip, but a wrong entry stops the compression of every artifact it matches.
///
/// ELF and Mach-O binaries, wasm and PDF are left out on purpose, because they
/// compress well.
const SIGNATURES: &[Signature] = &[
    // Stream codecs: `.tar.gz`/`.tgz` members and the layers of container images.
    sig(0, b"\x1f\x8b", "gzip"),
    sig(0, b"\x28\xb5\x2f\xfd", "zstd"),
    sig(0, b"\xfd7zXZ\x00", "xz"),
    sig(0, b"BZh", "bzip2"),
    sig(0, b"\x04\x22\x4d\x18", "lz4"),
    // Archives that compress their members. `zip` includes jar, whl, apk, egg and nupkg.
    sig(0, b"PK\x03\x04", "zip"),
    sig(0, b"7z\xbc\xaf\x27\x1c", "7z"),
    sig(0, b"Rar!\x1a\x07", "rar"),
    // Media. Common as test fixtures, web assets, and embedded resources.
    sig(0, b"\x89PNG\r\n\x1a\n", "png"),
    sig(0, b"\xff\xd8\xff", "jpeg"),
    sig(0, b"GIF8", "gif"),
    sig(0, b"OggS", "ogg"),
    sig(0, b"fLaC", "flac"),
    // `RIFF....WEBP` and `....ftyp` (mp4/mov/heif). Their magic is not at the
    // start, so [`PEEK_LEN`] is 12 bytes.
    sig(8, b"WEBP", "webp"),
    sig(4, b"ftyp", "mp4"),
    // Web fonts: both are compressed wrappers around sfnt.
    sig(0, b"wOFF", "woff"),
    sig(0, b"wOF2", "woff2"),
];

/// Bytes read from the start of each member that is checked. This is enough for
/// the signature that ends last (`WEBP` at offset 8).
const PEEK_LEN: usize = 12;

/// The size of a tar block. Every member has at least one, its header, and
/// headers compress very well.
const BLOCK_BYTES: u64 = 512;

/// The scan does not read the start of a member smaller than this, which saves
/// reads on a tar of many tiny files.
///
/// Such a member counts as compressible. So the scan can only find too few
/// compressed bytes, and the worst result is a useless compression.
const MIN_MEMBER_BYTES: u64 = 4 * 1024;

/// A blob is not worth compressing when at least this percentage of it is
/// already compressed.
///
/// It is a percentage of the *whole blob*, not of the sum of the member sizes. So
/// tar headers and padding count as compressible, which they are. An archive that
/// is mostly headers and padding (thousands of tiny files) never reaches it.
///
/// It is an integer to avoid float rounding in the comparison and in the limit
/// that stops the scan early.
const PRECOMPRESSED_PERCENT: u64 = 90;

/// The result of the scan of a tar blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// True when the blob is not worth compressing.
    pub precompressed: bool,
    /// Total size of the members in an already compressed format. This is a
    /// *lower bound*: the scan can stop early (see [`scan_tar`]), and a blob that
    /// is not precompressed then reports only the members seen until then.
    pub incompressible_bytes: u64,
    /// The format that holds the most of those bytes, to tell a person why the
    /// blob was not compressed. `None` when no member matched.
    pub dominant: Option<&'static str>,
}

/// Matches `head` against [`SIGNATURES`]. A `head` that ends before the magic of a
/// signature ends does not match it.
fn match_signature(head: &[u8]) -> Option<&'static str> {
    SIGNATURES
        .iter()
        .find(|s| {
            head.get(s.offset..s.offset + s.magic.len())
                .is_some_and(|window| window == s.magic)
        })
        .map(|s| s.label)
}

/// Reads until `buf` is full or `r` ends, and returns the number of bytes read. One
/// `read` may return fewer bytes than asked, so this calls it in a loop.
fn peek(mut r: impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while let Some(rest) = buf.get_mut(n..).filter(|r| !r.is_empty()) {
        match r.read(rest) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Scans a seekable tar of `blob_size` bytes and decides whether it is worth
/// compressing.
///
/// It reads the header and at most the first [`PEEK_LEN`] bytes of each member,
/// and seeks past the rest. So the cost depends on the *number* of members, not on
/// the size of the archive: about 2µs per member.
///
/// **It stops once the blob cannot be precompressed.** It adds up the bytes that
/// are not known to be compressed: the header block of each member, and the data
/// of each member that did not match or is below [`MIN_MEMBER_BYTES`]. When they
/// are more than `100 - PRECOMPRESSED_PERCENT` percent of the blob, the remaining
/// members cannot change the verdict.
///
/// Without this, an archive of tens of thousands of small files would be walked to
/// its end, which adds about 6% to the cost of its compression. With it, the scan
/// ends after a small part of the members.
pub fn scan_tar<R: Read + Seek>(reader: R, blob_size: u64) -> anyhow::Result<Verdict> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries_with_seek()
        .context("tar archive entries_with_seek")?;

    // Bytes that are not known to be compressed. Padding and the two
    // end-of-archive blocks are not counted, so the total can only be too low.
    let mut rejected_bytes = 0u64;
    let reject_budget = blob_size / 100 * (100 - PRECOMPRESSED_PERCENT);

    let mut incompressible_bytes = 0u64;
    // At most one pair per signature. At this size a Vec is faster than a map.
    let mut by_label: Vec<(&'static str, u64)> = Vec::new();

    for entry in entries {
        let mut entry = entry.context("read tar entry header")?;
        let header = entry.header();
        let size = header.size().context("read tar entry size")?;
        // The header block of the member.
        rejected_bytes = rejected_bytes.saturating_add(BLOCK_BYTES);

        let matched = if header.entry_type().is_file() && size >= MIN_MEMBER_BYTES {
            let mut head = [0u8; PEEK_LEN];
            // Read from the entry, not at its `raw_file_position`. The read then
            // stays inside this member, and the iterator itself seeks to the next
            // header.
            let n = peek(&mut entry, &mut head).context("read tar entry head")?;
            head.get(..n).and_then(match_signature)
        } else {
            None
        };

        match matched {
            Some(label) => {
                incompressible_bytes = incompressible_bytes.saturating_add(size);
                match by_label.iter_mut().find(|(l, _)| *l == label) {
                    Some((_, bytes)) => *bytes = bytes.saturating_add(size),
                    None => by_label.push((label, size)),
                }
            }
            None => {
                rejected_bytes = rejected_bytes.saturating_add(size);
                if rejected_bytes > reject_budget {
                    // The verdict is `precompressed: false` whatever follows.
                    // `incompressible_bytes` stays incomplete.
                    break;
                }
            }
        }
    }

    let dominant = by_label
        .iter()
        .max_by_key(|(_, bytes)| *bytes)
        .map(|(label, _)| *label);

    Ok(Verdict {
        precompressed: blob_size > 0
            && incompressible_bytes.saturating_mul(100)
                >= blob_size.saturating_mul(PRECOMPRESSED_PERCENT),
        incompressible_bytes,
        dominant,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Builds a tar in memory from `(path, contents)` pairs.
    fn tar_of(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, data.as_slice())
                .expect("append");
        }
        builder.into_inner().expect("finish tar")
    }

    /// `len` bytes that start with `magic`. The value of the other bytes does not
    /// matter, because the scan looks only at the size and the magic.
    fn blob(magic: &[u8], len: usize) -> Vec<u8> {
        let mut v = magic.to_vec();
        v.resize(len, 0xA5);
        v
    }

    fn scan(bytes: &[u8]) -> Verdict {
        scan_tar(Cursor::new(bytes.to_vec()), bytes.len() as u64).expect("scan")
    }

    #[test]
    fn plain_text_members_are_worth_compressing() {
        let tar = tar_of(&[
            ("a.txt", vec![b'a'; 64 * 1024]),
            ("b.txt", vec![b'b'; 64 * 1024]),
        ]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 0);
        assert_eq!(v.dominant, None);
        assert!(!v.precompressed);
    }

    #[test]
    fn gzip_members_dominate_the_verdict() {
        let tar = tar_of(&[("layer.tar.gz", blob(b"\x1f\x8b", 512 * 1024))]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 512 * 1024);
        assert_eq!(v.dominant, Some("gzip"));
        assert!(v.precompressed);
    }

    /// The layout of a container image export: small JSON files first, then the
    /// layers. A scan of only the start of the blob would call it compressible.
    #[test]
    fn json_before_the_layers_does_not_fool_the_scan() {
        let tar = tar_of(&[
            ("manifest.json", vec![b'{'; 8 * 1024]),
            ("config.json", vec![b'{'; 16 * 1024]),
            ("layer0/layer.tar.gz", blob(b"\x1f\x8b", 2 * 1024 * 1024)),
            ("layer1/layer.tar.gz", blob(b"\x1f\x8b", 2 * 1024 * 1024)),
        ]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 4 * 1024 * 1024);
        assert_eq!(v.dominant, Some("gzip"));
        assert!(v.precompressed);
    }

    /// A small image in an artifact that is mostly text must not stop the
    /// compression of the artifact.
    #[test]
    fn a_minority_of_compressed_members_still_compresses() {
        let tar = tar_of(&[
            ("icon.png", blob(b"\x89PNG\r\n\x1a\n", 64 * 1024)),
            ("src.txt", vec![b's'; 4 * 1024 * 1024]),
        ]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 64 * 1024);
        assert_eq!(v.dominant, Some("png"));
        assert!(!v.precompressed);
    }

    /// Headers and padding count as compressible. A percentage of the sum of the
    /// member sizes would call this archive precompressed, although most of it is
    /// zeros, which compress very well.
    #[test]
    fn an_archive_that_is_mostly_framing_is_worth_compressing() {
        let members: Vec<(String, Vec<u8>)> = (0..64)
            .map(|i| (format!("f{i}.gz"), blob(b"\x1f\x8b", 8 * 1024)))
            .collect();
        let refs: Vec<(&str, Vec<u8>)> = members
            .iter()
            .map(|(p, d)| (p.as_str(), d.clone()))
            .collect();
        let mut tar = tar_of(&refs);
        // Add padding until the members are less than half of the blob, as in a
        // tar of very many small files.
        tar.resize(tar.len() * 3, 0);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 64 * 8 * 1024);
        assert!(!v.precompressed);
    }

    #[test]
    fn members_below_the_floor_are_skipped() {
        let tar = tar_of(&[("tiny.gz", blob(b"\x1f\x8b", 1024))]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 0);
        assert_eq!(v.dominant, None);
    }

    #[test]
    fn offset_signatures_match() {
        let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
        webp.resize(64 * 1024, 0xA5);
        let mut mp4 = b"\0\0\0\x20ftypisom".to_vec();
        mp4.resize(64 * 1024, 0xA5);
        let tar = tar_of(&[("a.webp", webp), ("b.mp4", mp4)]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 128 * 1024);
    }

    #[test]
    fn every_signature_is_recognized() {
        for sig in SIGNATURES {
            let mut data = vec![0u8; sig.offset];
            data.extend_from_slice(sig.magic);
            data.resize(MIN_MEMBER_BYTES as usize * 2, 0xA5);
            let tar = tar_of(&[("m.bin", data)]);
            let v = scan(&tar);
            assert_eq!(
                v.dominant,
                Some(sig.label),
                "signature {} did not round-trip through a tar scan",
                sig.label
            );
        }
    }

    /// Binaries are the most common large artifacts in a build cache, and they
    /// compress well. No signature may match them.
    #[test]
    fn executables_are_not_treated_as_compressed() {
        let elf = blob(b"\x7fELF\x02\x01\x01\x00", 1024 * 1024);
        let macho = blob(b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01", 1024 * 1024);
        let wasm = blob(b"\x00asm\x01\x00\x00\x00", 1024 * 1024);
        let tar = tar_of(&[("bin", elf), ("dylib", macho), ("mod.wasm", wasm)]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 0);
        assert!(!v.precompressed);
    }

    /// Counts the `read` calls, so that a test can see how far the scan went.
    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        reads: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reads.set(self.reads.get() + 1);
            self.inner.read(buf)
        }
    }

    impl Seek for CountingReader {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    /// The scan must stop once too many bytes are not known to be compressed.
    /// Without this, it reads every header of an archive of many small members,
    /// although the verdict is already certain.
    #[test]
    fn the_scan_gives_up_once_the_bar_is_unreachable() {
        let members: Vec<(String, Vec<u8>)> = (0..2000)
            .map(|i| (format!("f{i}.txt"), vec![b'x'; 32 * 1024]))
            .collect();
        let refs: Vec<(&str, Vec<u8>)> = members
            .iter()
            .map(|(p, d)| (p.as_str(), d.clone()))
            .collect();
        let tar = tar_of(&refs);

        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let v = scan_tar(
            CountingReader {
                inner: Cursor::new(tar.clone()),
                reads: std::rc::Rc::clone(&reads),
            },
            tar.len() as u64,
        )
        .expect("scan");

        assert!(!v.precompressed);
        // About 10% of the blob is enough for the verdict, so the scan must read
        // far fewer than all 2000 members.
        assert!(
            reads.get() < 2000 / 4,
            "the scan read {} times for an archive of 2000 members; it did not stop early",
            reads.get()
        );
    }

    /// The scan must not stop early on a precompressed archive that also holds a
    /// small member that did not match.
    #[test]
    fn a_precompressed_archive_is_still_recognized_with_the_early_exit() {
        let tar = tar_of(&[
            ("layer0.tar.gz", blob(b"\x1f\x8b", 4 * 1024 * 1024)),
            ("small.txt", vec![b'x'; 8 * 1024]),
            ("layer1.tar.gz", blob(b"\x1f\x8b", 4 * 1024 * 1024)),
        ]);
        let v = scan(&tar);
        assert!(v.precompressed);
        assert_eq!(v.incompressible_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn an_empty_archive_is_not_precompressed() {
        let tar = tar_of(&[]);
        let v = scan(&tar);
        assert_eq!(v.incompressible_bytes, 0);
        assert!(!v.precompressed);
        assert!(
            !scan_tar(Cursor::new(tar_of(&[])), 0)
                .expect("scan")
                .precompressed
        );
    }
}
