//! One decode API for a plugin asset's bytes, whatever its [`Encoding`]: a
//! single file (`identity`, `zstd`, `gzip`) or an archive (`tar`,
//! `tar+zstd`, `tar+gzip`, `zip`).
//!
//! The publisher states the encoding, and nothing here sniffs the bytes to
//! check it. An `identity` file that starts with zstd's magic is stored byte for
//! byte, and a `zstd` asset whose bytes are plain fails.
//!
//! An archive unpacks through [`crate::unpack`] with all its rules, plus the
//! tree rules ([`crate::portable`]): portable names and no links of any kind.
//! Each file is hashed as it is written, so the caller gets the tree's file
//! list, sorted by path bytes, and reads nothing back. A directory is created
//! only as the parent of a file. [`Limits`] are counted while decoding, so a
//! decompression bomb stops at the limit.

use crate::unpack::unpack_recorded;
use crate::{Format, LimitExceeded, Limits, UnpackOptions};
use anyhow::Context as _;
use hcore::hartifactcontent::StopRead;
use sha2::Digest as _;
use std::io::{Read, Write};
use std::path::Path;

/// How a plugin asset's fetched bytes become files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Encoding {
    /// The bytes are the file.
    Identity,
    /// One zstd-compressed file.
    Zstd,
    /// One gzip-compressed file.
    Gzip,
    Tar,
    TarZstd,
    TarGzip,
    Zip,
}

/// A decoder an [`Encoding`] runs its bytes through. Each has its own
/// unpack version in the plugin store's key, so a fix to one moves only the
/// assets that use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Decoder {
    Zstd,
    Gzip,
    Tar,
    Zip,
}

impl Decoder {
    /// Every decoder.
    pub const ALL: [Self; 4] = [Self::Zstd, Self::Gzip, Self::Tar, Self::Zip];

    /// Its name, as in an encoding's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
            Self::Tar => "tar",
            Self::Zip => "zip",
        }
    }
}

impl Encoding {
    /// Every encoding this crate decodes.
    pub const ALL: [Self; 7] = [
        Self::Identity,
        Self::Zstd,
        Self::Gzip,
        Self::Tar,
        Self::TarZstd,
        Self::TarGzip,
        Self::Zip,
    ];

    /// The manifest's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
            Self::Tar => "tar",
            Self::TarZstd => "tar+zstd",
            Self::TarGzip => "tar+gzip",
            Self::Zip => "zip",
        }
    }

    /// The encoding a manifest spells `raw`, or `None` for one this heph
    /// does not know.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == raw)
    }

    /// Whether it gives a directory (an archive) rather than one file.
    pub fn is_archive(self) -> bool {
        matches!(self, Self::Tar | Self::TarZstd | Self::TarGzip | Self::Zip)
    }

    /// The decoders the bytes go through, in the order they run: `tar+zstd`
    /// is zstd, then tar. `identity` uses none.
    pub fn decoders(self) -> &'static [Decoder] {
        match self {
            Self::Identity => &[],
            Self::Zstd => &[Decoder::Zstd],
            Self::Gzip => &[Decoder::Gzip],
            Self::Tar => &[Decoder::Tar],
            Self::TarZstd => &[Decoder::Zstd, Decoder::Tar],
            Self::TarGzip => &[Decoder::Gzip, Decoder::Tar],
            Self::Zip => &[Decoder::Zip],
        }
    }
}

/// A file encoding's decoder.
enum Single {
    Identity,
    Zstd,
    Gzip,
}

impl std::fmt::Display for Encoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One regular file a decode wrote: its path below the output (`/`-separated),
/// the sha256 of its bytes, and whether it is executable.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DecodedFile {
    pub relpath: String,
    pub sha256: [u8; 32],
    pub executable: bool,
}

/// What [`decode`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A file encoding's one file: its digest and length.
    File { sha256: [u8; 32], len: u64 },
    /// An archive's regular files, sorted by their path's bytes.
    Tree(Vec<DecodedFile>),
}

/// How [`decode`] decodes, besides the source and the destination.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecodeOptions {
    /// The most entries and decoded bytes; a file encoding is one entry.
    pub limits: Limits,
    /// A file encoding's file is `0o755` rather than `0o644`. An archive's
    /// files carry their own normalized modes.
    pub executable: bool,
}

/// The largest window a zstd frame may ask for: 2^27 = 128 MiB, what `zstd
/// --long` writes and what the `zstd` CLI decodes without extra flags.
const ZSTD_WINDOW_LOG_MAX: u32 = 27;

/// Decode the file at `src` as `encoding` into `dest`, which must not exist:
/// the file `dest` for a file encoding, the directory `dest` for an archive.
/// `cancelled` is polled on every read. On an error, what was written stays:
/// the caller owns the directory it decodes into and removes it.
///
/// A file encoding is read to the end of its stream, so a `zstd` or `gzip` that
/// is truncated or has trailing garbage fails. An archive is held to
/// [`crate::unpack`]'s rules with `portable_names` and `no_links` set.
pub fn decode(
    src: &Path,
    encoding: Encoding,
    dest: &Path,
    opts: DecodeOptions,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Decoded> {
    let single = match encoding {
        Encoding::Identity => Single::Identity,
        Encoding::Zstd => Single::Zstd,
        Encoding::Gzip => Single::Gzip,
        Encoding::Tar => return decode_archive(src, Format::Tar, dest, opts, cancelled),
        Encoding::TarZstd => return decode_archive(src, Format::TarZst, dest, opts, cancelled),
        Encoding::TarGzip => return decode_archive(src, Format::TarGz, dest, opts, cancelled),
        Encoding::Zip => return decode_archive(src, Format::Zip, dest, opts, cancelled),
    };
    if opts.limits.max_entries == 0 {
        return Err(LimitExceeded::Entries(0).into());
    }
    let file = std::fs::File::open(src).with_context(|| format!("open {}", src.display()))?;
    let reader = std::io::BufReader::new(file);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("create {}", dest.display()))?;
    let (sha256, len) = match single {
        Single::Identity => copy_capped(reader, &mut out, opts.limits, cancelled),
        Single::Zstd => {
            let mut z = zstd::stream::read::Decoder::new(reader).context("open zstd stream")?;
            z.window_log_max(ZSTD_WINDOW_LOG_MAX)
                .context("bound the zstd window")?;
            copy_capped(z, &mut out, opts.limits, cancelled)
        }
        Single::Gzip => copy_capped(
            flate2::read::MultiGzDecoder::new(reader),
            &mut out,
            opts.limits,
            cancelled,
        ),
    }
    .with_context(|| format!("decode {} as {encoding}", src.display()))?;
    drop(out);
    let mode = if opts.executable { 0o755 } else { 0o644 };
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod {}", dest.display()))?;
    }
    Ok(Decoded::File { sha256, len })
}

fn decode_archive(
    src: &Path,
    format: Format,
    dest: &Path,
    opts: DecodeOptions,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Decoded> {
    let unpack = UnpackOptions {
        limits: opts.limits,
        portable_names: true,
        no_links: true,
        ..UnpackOptions::default()
    };
    unpack_recorded(src, format, unpack, dest, cancelled).map(Decoded::Tree)
}

/// Copy `src` to `out` to its end and hash what is written. A source longer than
/// `limits.max_bytes` fails: the copy reads one byte past the cap, to tell "at it"
/// from "over it", and never the rest.
fn copy_capped(
    src: impl Read,
    out: &mut impl Write,
    limits: Limits,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<([u8; 32], u64)> {
    let mut src = src;
    let mut guarded = StopRead::new(&mut src, cancelled).take(limits.max_bytes.saturating_add(1));
    let mut hashing = Hashing::new(out);
    let n = std::io::copy(&mut guarded, &mut hashing)?;
    if n > limits.max_bytes {
        return Err(LimitExceeded::Bytes(limits.max_bytes).into());
    }
    Ok((hashing.finish(), n))
}

/// Writes through to `inner` and hashes every byte that `inner` accepts.
pub(crate) struct Hashing<W> {
    inner: W,
    hasher: sha2::Sha256,
}

impl<W: Write> Hashing<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: sha2::Sha256::new(),
        }
    }

    pub(crate) fn finish(self) -> [u8; 32] {
        self.hasher.finalize().into()
    }
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(data)?;
        self.hasher.update(data.get(..n).unwrap_or(data));
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portable::TreeViolation;

    fn never() -> bool {
        false
    }

    fn tar_of(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, data, mode) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            b.append_data(&mut h, path, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    fn zst(bytes: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(bytes, 3).unwrap()
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (path, data) in entries {
            w.start_file(*path, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn run(bytes: &[u8], encoding: Encoding, opts: DecodeOptions) -> anyhow::Result<Decoded> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        std::fs::write(&src, bytes)?;
        decode(&src, encoding, &dir.path().join("out"), opts, &never)
    }

    fn sha(bytes: &[u8]) -> [u8; 32] {
        sha2::Sha256::digest(bytes).into()
    }

    #[test]
    fn every_encoding_decodes() {
        let body = b"hello plugin";
        for (enc, bytes) in [
            (Encoding::Identity, body.to_vec()),
            (Encoding::Zstd, zst(body)),
            (Encoding::Gzip, gz(body)),
        ] {
            assert_eq!(
                run(&bytes, enc, DecodeOptions::default()).unwrap(),
                Decoded::File {
                    sha256: sha(body),
                    len: body.len() as u64
                },
                "{enc}"
            );
        }
        let tar = tar_of(&[("b/x.star", b"x", 0o644), ("a", b"run", 0o755)]);
        let want = Decoded::Tree(vec![
            DecodedFile {
                relpath: "a".into(),
                sha256: sha(b"run"),
                executable: true,
            },
            DecodedFile {
                relpath: "b/x.star".into(),
                sha256: sha(b"x"),
                executable: false,
            },
        ]);
        for (enc, bytes) in [
            (Encoding::Tar, tar.clone()),
            (Encoding::TarZstd, zst(&tar)),
            (Encoding::TarGzip, gz(&tar)),
        ] {
            assert_eq!(
                run(&bytes, enc, DecodeOptions::default()).unwrap(),
                want,
                "{enc}"
            );
        }
        let zip = zip_of(&[("b/x.star", b"x"), ("a", b"run")]);
        let Decoded::Tree(files) = run(&zip, Encoding::Zip, DecodeOptions::default()).unwrap()
        else {
            panic!("zip is an archive");
        };
        assert_eq!(
            files.iter().map(|f| f.relpath.as_str()).collect::<Vec<_>>(),
            ["a", "b/x.star"]
        );
        for e in Encoding::ALL {
            assert_eq!(Encoding::parse(e.as_str()), Some(e));
        }
        assert_eq!(Encoding::parse("tar.zst"), None);
    }

    #[test]
    fn identity_is_never_sniffed() {
        let looks_zstd = zst(b"payload");
        let Decoded::File { sha256, .. } =
            run(&looks_zstd, Encoding::Identity, DecodeOptions::default()).unwrap()
        else {
            panic!("a file");
        };
        assert_eq!(sha256, sha(&looks_zstd));
    }

    #[test]
    fn wrong_or_broken_bytes_fail() {
        let html = b"<html>Not Found</html>";
        for enc in [
            Encoding::Zstd,
            Encoding::Gzip,
            Encoding::TarZstd,
            Encoding::Zip,
        ] {
            run(html, enc, DecodeOptions::default()).expect_err(enc.as_str());
        }
        let z = zst(&[7u8; 100_000]);
        run(&z[..z.len() / 2], Encoding::Zstd, DecodeOptions::default()).unwrap_err();
        let mut trailing = gz(b"x");
        trailing.extend_from_slice(b"garbage");
        run(&trailing, Encoding::Gzip, DecodeOptions::default()).unwrap_err();
        let mut tz = zst(&tar_of(&[("a", b"x", 0o644)]));
        tz.extend_from_slice(b"garbage");
        run(&tz, Encoding::TarZstd, DecodeOptions::default()).unwrap_err();
    }

    #[test]
    fn caps_are_counted_while_decoding() {
        let limits = Limits {
            max_bytes: 1 << 20,
            max_entries: 3,
        };
        let opts = DecodeOptions {
            limits,
            executable: false,
        };
        let bomb = zst(&vec![0u8; (1 << 20) + 1]);
        let err = run(&bomb, Encoding::Zstd, opts).unwrap_err();
        assert_eq!(
            err.chain().find_map(|c| c.downcast_ref::<LimitExceeded>()),
            Some(&LimitExceeded::Bytes(1 << 20))
        );
        run(&zst(&vec![0u8; 1 << 20]), Encoding::Zstd, opts).unwrap();
        let many = tar_of(&[
            ("a", b"", 0o644),
            ("b", b"", 0o644),
            ("c", b"", 0o644),
            ("d", b"", 0o644),
        ]);
        let err = run(&many, Encoding::Tar, opts).unwrap_err();
        assert_eq!(
            err.chain().find_map(|c| c.downcast_ref::<LimitExceeded>()),
            Some(&LimitExceeded::Entries(3))
        );
    }

    fn violation(err: &anyhow::Error) -> Option<&TreeViolation> {
        err.chain().find_map(|c| c.downcast_ref::<TreeViolation>())
    }

    /// The table of `tree_collisions_refused` (`crates/plugin-store`), inside one
    /// archive. The unpacker refuses the names before they collide on disk, so
    /// the error is the same on Linux and on macOS's case-insensitive APFS.
    #[test]
    fn archive_collisions_are_refused_on_every_platform() {
        for (a, b) in [
            ("A.star", "a.star"),
            ("Lib/a", "lib/b"),
            ("\u{e9}", "e\u{301}"),
            ("\u{212a}", "k"),
            ("\u{df}", "ss"),
            ("\u{3c2}", "\u{3c3}"),
            ("\u{130}", "i\u{307}"),
        ] {
            let tar = tar_of(&[(a, b"1", 0o644), (b, b"2", 0o644)]);
            let err = run(&tar, Encoding::Tar, DecodeOptions::default()).unwrap_err();
            assert!(
                matches!(violation(&err), Some(TreeViolation::Collision { .. })),
                "{a:?} vs {b:?}: {err:#}"
            );
            let zip = zip_of(&[(a, b"1"), (b, b"2")]);
            let err = run(&zip, Encoding::Zip, DecodeOptions::default()).unwrap_err();
            assert!(
                matches!(violation(&err), Some(TreeViolation::Collision { .. })),
                "zip {a:?} vs {b:?}: {err:#}"
            );
        }
    }

    #[test]
    fn links_and_bad_names_are_refused() {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "lib/x", "y").unwrap();
        let err = run(
            &b.into_inner().unwrap(),
            Encoding::Tar,
            DecodeOptions::default(),
        )
        .unwrap_err();
        assert_eq!(
            violation(&err).map(ToString::to_string).as_deref(),
            Some("is a symlink at lib/x; plugin trees hold regular files and directories only")
        );
        let long = "x".repeat(256);
        let err = run(
            &tar_of(&[(&long, b"", 0o644)]),
            Encoding::Tar,
            DecodeOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(
            violation(&err),
            Some(TreeViolation::ComponentTooLong { .. })
        ));
    }

    #[test]
    fn executable_sets_a_single_file_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::write(&src, b"#!/bin/sh\n").unwrap();
        for (exec, mode) in [(true, 0o755), (false, 0o644)] {
            let out = dir.path().join(format!("out-{exec}"));
            let opts = DecodeOptions {
                executable: exec,
                ..DecodeOptions::default()
            };
            decode(&src, Encoding::Identity, &out, opts, &never).unwrap();
            let got = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
            assert_eq!(got, mode);
        }
    }
}
