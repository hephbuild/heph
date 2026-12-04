//! `tar`, `gzip`/`gunzip` and `zstd` — reproducible by default.
//!
//! These are the applets where the divergence is not a flag but the *bytes*.
//! GNU tar and bsdtar disagree about which of `--transform`, `--sort`,
//! `--owner` and `--mtime` exist at all; `gzip` writes the source filename and
//! its mtime into the header unless told not to; and `zstd` is not installed by
//! default on either host. Archiving the same tree twice, on two machines,
//! should produce the same bytes — and with the host tools it does not.
//!
//! So the reproducible settings are the *defaults* here, not flags anyone has
//! to remember:
//!
//! * entries sorted by path, so the archive does not inherit directory order;
//! * uid/gid 0 and empty owner names, so it does not inherit whoever built it;
//! * mtime from `SOURCE_DATE_EPOCH` when set, otherwise 0;
//! * no gzip header name or timestamp.
//!
//! `tar -c` writes through `harchive::write` (`crates/archive`), the writer the
//! `archive.create` driver uses; only `SOURCE_DATE_EPOCH` is read here.
//!
//! There is deliberately no flag to turn any of that off. A recipe that wants a
//! non-reproducible archive is a recipe with a bug.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

const OK: i32 = 0;
const ERROR: i32 = 1;

/// Timestamp stamped into every entry.
///
/// `SOURCE_DATE_EPOCH` is the cross-ecosystem convention for exactly this, so a
/// workspace that already sets it gets archives that agree with everything else
/// it builds. Without it, 0 — a real timestamp is the single most common reason
/// two builds of the same tree differ.
fn source_date_epoch() -> u64 {
    parse_epoch(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())
}

/// The parsing half, split out so it can be tested without touching the
/// process environment.
///
/// Mutating `SOURCE_DATE_EPOCH` from a test is not a local act: the test
/// harness is one process, tests run in parallel, and anything else reading it
/// — such as the archive writer — sees the change. That is exactly how the
/// original version of this test passed locally and failed on CI.
fn parse_epoch(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
}

fn fail(program: &str, msg: impl std::fmt::Display) -> i32 {
    eprintln!("{program}: {msg}");
    ERROR
}

// ---------------------------------------------------------------- tar

#[derive(Debug, Default)]
struct TarOptions {
    create: bool,
    extract: bool,
    list: bool,
    gzip: bool,
    zstd: bool,
    file: Option<PathBuf>,
    dir: Option<PathBuf>,
    paths: Vec<PathBuf>,
}

fn parse_tar(argv: &[OsString]) -> Result<TarOptions, String> {
    let mut o = TarOptions::default();
    let mut it = argv.iter().skip(1).peekable();
    while let Some(raw) = it.next() {
        let arg = raw.to_string_lossy().into_owned();
        if !arg.starts_with('-') {
            o.paths.push(PathBuf::from(raw));
            continue;
        }
        if arg == "--" {
            o.paths.extend(it.map(PathBuf::from));
            break;
        }
        let flags = arg.trim_start_matches('-');
        let mut chars = flags.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                'c' => o.create = true,
                'x' => o.extract = true,
                't' => o.list = true,
                'z' => o.gzip = true,
                'v' => {}
                'f' => {
                    let rest: String = chars.by_ref().collect();
                    let value = if rest.is_empty() {
                        it.next().map(PathBuf::from)
                    } else {
                        Some(PathBuf::from(rest))
                    };
                    match value {
                        Some(v) => o.file = Some(v),
                        None => return Err("option requires an argument -- f".to_string()),
                    }
                }
                'C' => {
                    let rest: String = chars.by_ref().collect();
                    let value = if rest.is_empty() {
                        it.next().map(PathBuf::from)
                    } else {
                        Some(PathBuf::from(rest))
                    };
                    match value {
                        Some(v) => o.dir = Some(v),
                        None => return Err("option requires an argument -- C".to_string()),
                    }
                }
                other => return Err(format!("invalid option -- {other}")),
            }
        }
    }
    match (o.create, o.extract, o.list) {
        (true, false, false) | (false, true, false) | (false, false, true) => {}
        (false, false, false) => {
            return Err("one of -c, -x or -t is required".to_string());
        }
        _ => return Err("-c, -x and -t are mutually exclusive".to_string()),
    }
    Ok(o)
}

/// Every file and symlink under `root`, in path order.
///
/// The walk visits each directory's entries by name, so it does not depend on
/// the filesystem's directory order — nor does which error it stops at — and
/// a depth-first walk in name order already yields the paths sorted.
fn walk_sorted(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(io::Error::other)?;
        if entry.file_type().is_dir() {
            continue;
        }
        out.push(entry.into_path());
    }
    Ok(out)
}

fn tar_create(o: &TarOptions) -> io::Result<()> {
    tar_create_at(o, source_date_epoch())
}

/// The archive itself is written by the shared reproducible writer
/// (`harchive::write`), the one the `archive.create` driver uses: it sorts the
/// members by name and flattens owners, modes and times. What stays here is
/// turning the command line into members.
fn tar_create_at(o: &TarOptions, mtime: u64) -> io::Result<()> {
    let Some(file) = &o.file else {
        return Err(io::Error::other("-f is required"));
    };
    let base = o.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    let mut members = Vec::new();
    for p in &o.paths {
        let full = base.join(p);
        if full.is_dir() {
            for found in walk_sorted(&full)? {
                let rel = found.strip_prefix(&base).unwrap_or(&found).to_path_buf();
                members.push(harchive::Member {
                    name: rel,
                    source: found,
                });
            }
        } else {
            // The shared writer refuses `.` and empty components in a name;
            // `tar -cf out.tar ./a.txt` (or `a//b`, `a/./b`) has always
            // archived as the normalized name, so normalize it here.
            let name = p
                .components()
                .filter(|c| !matches!(c, Component::CurDir))
                .collect::<PathBuf>();
            members.push(harchive::Member { name, source: full });
        }
    }

    // The compressor is chosen here rather than by extension: guessing from a
    // name is how you end up with a `.tar.gz` that is not gzipped.
    let format = if o.gzip {
        harchive::Format::TarGz
    } else if o.zstd {
        harchive::Format::TarZst
    } else {
        harchive::Format::Tar
    };
    let out = BufWriter::new(File::create(file)?);
    harchive::write(
        out,
        format,
        members,
        harchive::WriteOptions { mtime },
        &|| false,
    )
    .map_err(|e| io::Error::other(format!("{e:#}")))?
    .flush()
}

fn open_maybe_compressed(path: &Path) -> io::Result<Box<dyn Read>> {
    let f = BufReader::new(File::open(path)?);
    let mut probe = f;
    let mut magic = [0u8; 4];
    let read = probe.read(&mut magic)?;
    let head = magic.get(..read).unwrap_or(&[]);
    let rest: Box<dyn Read> = Box::new(io::Cursor::new(head.to_vec()).chain(probe));
    // Detected from the bytes, not the name: an archive named `.tar` that is
    // gzipped should still extract rather than fail confusingly.
    if head.starts_with(&[0x1f, 0x8b]) {
        Ok(Box::new(flate2::read::GzDecoder::new(rest)))
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Ok(Box::new(zstd::stream::Decoder::new(rest)?))
    } else {
        Ok(rest)
    }
}

fn tar_extract(o: &TarOptions) -> io::Result<()> {
    let Some(file) = &o.file else {
        return Err(io::Error::other("-f is required"));
    };
    let dest = o.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dest)?;
    let mut archive = tar::Archive::new(open_maybe_compressed(file)?);
    archive.set_overwrite(true);
    archive.unpack(&dest)
}

fn tar_list(o: &TarOptions) -> io::Result<()> {
    let Some(file) = &o.file else {
        return Err(io::Error::other("-f is required"));
    };
    let mut archive = tar::Archive::new(open_maybe_compressed(file)?);
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for entry in archive.entries()? {
        let entry = entry?;
        writeln!(out, "{}", entry.path()?.display())?;
    }
    Ok(())
}

pub fn tar(argv: Vec<OsString>) -> i32 {
    let program = argv
        .first()
        .and_then(|a| a.to_str())
        .unwrap_or("tar")
        .to_string();
    let o = match parse_tar(&argv) {
        Ok(o) => o,
        Err(e) => return fail(&program, e),
    };
    let res = if o.create {
        tar_create(&o)
    } else if o.extract {
        tar_extract(&o)
    } else {
        tar_list(&o)
    };
    match res {
        Ok(()) => OK,
        Err(e) => fail(&program, e),
    }
}

// ------------------------------------------------------- gzip / zstd

#[derive(Debug, Default)]
struct CompressOptions {
    decompress: bool,
    to_stdout: bool,
    keep: bool,
    level: Option<u32>,
    files: Vec<PathBuf>,
}

fn parse_compress(
    argv: &[OsString],
    decompress_by_default: bool,
) -> Result<CompressOptions, String> {
    let mut o = CompressOptions {
        decompress: decompress_by_default,
        ..CompressOptions::default()
    };
    let mut it = argv.iter().skip(1);
    for raw in it.by_ref() {
        let arg = raw.to_string_lossy().into_owned();
        if arg == "-" || !arg.starts_with('-') {
            o.files.push(PathBuf::from(raw));
            continue;
        }
        if arg == "--" {
            break;
        }
        for c in arg.chars().skip(1) {
            match c {
                'd' => o.decompress = true,
                'c' => o.to_stdout = true,
                'k' => o.keep = true,
                'f' | 'q' | 'n' => {}
                '1'..='9' => o.level = c.to_digit(10),
                other => return Err(format!("invalid option -- {other}")),
            }
        }
    }
    o.files.extend(it.map(PathBuf::from));
    Ok(o)
}

/// Wrap `w` in the compressor for `kind`.
fn encoder(kind: Kind, w: Box<dyn Write>, level: Option<u32>) -> io::Result<Box<dyn Write>> {
    Ok(match kind {
        // `GzBuilder` with no filename and no mtime: gzip normally records both,
        // which is why gzipping the same bytes twice gives two different files.
        Kind::Gzip => Box::new(
            flate2::GzBuilder::new()
                .mtime(0)
                .write(w, flate2::Compression::new(level.unwrap_or(6).min(9))),
        ),
        Kind::Zstd => {
            Box::new(zstd::stream::Encoder::new(w, level.unwrap_or(3) as i32)?.auto_finish())
        }
    })
}

fn decoder(kind: Kind, r: Box<dyn Read>) -> io::Result<Box<dyn Read>> {
    Ok(match kind {
        Kind::Gzip => Box::new(flate2::read::GzDecoder::new(r)),
        Kind::Zstd => Box::new(zstd::stream::Decoder::new(r)?),
    })
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Gzip,
    Zstd,
}

impl Kind {
    fn suffix(self) -> &'static str {
        match self {
            Kind::Gzip => "gz",
            Kind::Zstd => "zst",
        }
    }
}

fn compress_main(kind: Kind, argv: Vec<OsString>, decompress_by_default: bool) -> i32 {
    let program = argv
        .first()
        .and_then(|a| a.to_str())
        .unwrap_or("gzip")
        .to_string();
    let o = match parse_compress(&argv, decompress_by_default) {
        Ok(o) => o,
        Err(e) => return fail(&program, e),
    };

    // No operands is the stream form: `cat x | gzip > x.gz`.
    if o.files.is_empty() {
        let res = (|| -> io::Result<()> {
            let stdin = io::stdin();
            let stdout = io::stdout();
            let r: Box<dyn Read> = Box::new(stdin.lock());
            let w: Box<dyn Write> = Box::new(stdout.lock());
            if o.decompress {
                let mut d = decoder(kind, r)?;
                let mut w = w;
                io::copy(&mut d, &mut w)?;
                w.flush()
            } else {
                let mut e = encoder(kind, w, o.level)?;
                let mut r = r;
                io::copy(&mut r, &mut e)?;
                e.flush()
            }
        })();
        return match res {
            Ok(()) => OK,
            Err(e) => fail(&program, e),
        };
    }

    for path in &o.files {
        let res = (|| -> io::Result<()> {
            let target = if o.decompress {
                path.to_string_lossy()
                    .strip_suffix(&format!(".{}", kind.suffix()))
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        io::Error::other(format!(
                            "{}: unknown suffix — expected .{}",
                            path.display(),
                            kind.suffix()
                        ))
                    })?
            } else {
                PathBuf::from(format!("{}.{}", path.display(), kind.suffix()))
            };

            let src: Box<dyn Read> = Box::new(BufReader::new(File::open(path)?));
            let stdout = io::stdout();
            let dst: Box<dyn Write> = if o.to_stdout {
                Box::new(stdout.lock())
            } else {
                Box::new(BufWriter::new(File::create(&target)?))
            };

            if o.decompress {
                let mut d = decoder(kind, src)?;
                let mut dst = dst;
                io::copy(&mut d, &mut dst)?;
                dst.flush()?;
            } else {
                let mut e = encoder(kind, dst, o.level)?;
                let mut src = src;
                io::copy(&mut src, &mut e)?;
                e.flush()?;
            }
            // gzip replaces its input unless told to keep it; `-c` never does,
            // because it did not create the destination.
            if !o.keep && !o.to_stdout {
                std::fs::remove_file(path)?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            return fail(&program, e);
        }
    }
    OK
}

pub fn gzip(argv: Vec<OsString>) -> i32 {
    compress_main(Kind::Gzip, argv, false)
}

pub fn gunzip(argv: Vec<OsString>) -> i32 {
    compress_main(Kind::Gzip, argv, true)
}

pub fn zstd(argv: Vec<OsString>) -> i32 {
    compress_main(Kind::Zstd, argv, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn tar_requires_exactly_one_mode() {
        parse_tar(&argv(&["tar", "-f", "x"])).expect_err("no mode is an error");
        parse_tar(&argv(&["tar", "-cxf", "x"])).expect_err("two modes are an error");
        parse_tar(&argv(&["tar", "-cf", "x", "a"])).expect("one mode is fine");
    }

    #[test]
    fn tar_f_takes_an_attached_or_separate_value() {
        let a = parse_tar(&argv(&["tar", "-cfout.tar", "p"])).expect("attached");
        assert_eq!(a.file, Some(PathBuf::from("out.tar")));
        let b = parse_tar(&argv(&["tar", "-cf", "out.tar", "p"])).expect("separate");
        assert_eq!(b.file, Some(PathBuf::from("out.tar")));
    }

    /// The property the whole module exists for.
    #[test]
    fn the_same_tree_tars_to_the_same_bytes() {
        let build = |dir: &Path, out: &Path| {
            write(dir, "b.txt", "bee");
            write(dir, "a.txt", "aye");
            write(dir, "sub/c.txt", "sea");
            let code = tar(argv(&[
                "tar",
                "-cf",
                &out.to_string_lossy(),
                "-C",
                &dir.to_string_lossy(),
                ".",
            ]));
            assert_eq!(code, OK);
            std::fs::read(out).unwrap()
        };

        let one = hcore::fsutil::tempdir().unwrap();
        let two = hcore::fsutil::tempdir().unwrap();
        let outs = hcore::fsutil::tempdir().unwrap();
        let a = build(one.path(), &outs.path().join("a.tar"));
        let b = build(two.path(), &outs.path().join("b.tar"));
        assert_eq!(a, b, "the same tree must produce byte-identical archives");
    }

    /// Members are ordered by path, whatever order the paths were given in:
    /// component by component, so `a/c/e` comes before `a/c.d` and `a/b`
    /// before `a-c`, where a byte-wise sort of the names would not.
    #[test]
    fn members_are_in_path_order_whatever_the_argument_order() {
        let dir = hcore::fsutil::tempdir().unwrap();
        for rel in ["a/b", "a/c.d", "a/c/e", "a-c", "a.txt", "z"] {
            write(dir.path(), rel, rel);
        }
        let outs = hcore::fsutil::tempdir().unwrap();
        let build = |name: &str, paths: &[&str]| {
            let out = outs.path().join(name);
            let mut args = vec![
                "tar".to_string(),
                "-cf".to_string(),
                out.to_string_lossy().into_owned(),
                "-C".to_string(),
                dir.path().to_string_lossy().into_owned(),
            ];
            args.extend(paths.iter().map(|p| p.to_string()));
            assert_eq!(tar(args.into_iter().map(OsString::from).collect()), OK);
            std::fs::read(out).unwrap()
        };
        let forward = build("forward.tar", &["a", "a-c", "a.txt", "z"]);
        let backward = build("backward.tar", &["z", "a.txt", "a-c", "a"]);
        assert_eq!(forward, backward, "argument order must not reach the bytes");

        let mut archive = tar::Archive::new(&forward[..]);
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a/b", "a/c/e", "a/c.d", "a-c", "a.txt", "z"]);
    }

    #[test]
    fn a_tar_records_neither_the_builder_nor_the_clock() {
        let dir = hcore::fsutil::tempdir().unwrap();
        write(dir.path(), "f", "x");
        let out = dir.path().join("a.tar");
        assert_eq!(
            tar(argv(&[
                "tar",
                "-cf",
                &out.to_string_lossy(),
                "-C",
                &dir.path().to_string_lossy(),
                "f",
            ])),
            OK
        );
        // The declared epoch, whatever it is — this must not assume it is
        // unset, because the devenv shell and CI both export
        // `SOURCE_DATE_EPOCH`, and a test that hardcodes 0 passes only where
        // nothing set it.
        let declared = source_date_epoch();
        let on_disk = std::fs::metadata(dir.path().join("f"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let mut archive = tar::Archive::new(File::open(&out).unwrap());
        let mut seen = 0;
        for entry in archive.entries().unwrap() {
            let e = entry.unwrap();
            let h = e.header();
            assert_eq!(h.uid().unwrap(), 0, "uid must be flattened");
            assert_eq!(h.gid().unwrap(), 0, "gid must be flattened");
            assert_eq!(
                h.mtime().unwrap(),
                declared,
                "mtime must be the declared epoch"
            );
            assert_ne!(
                h.mtime().unwrap(),
                on_disk,
                "mtime must not be the file's own — that is the clock leaking in"
            );
            seen += 1;
        }
        assert_eq!(seen, 1);
    }

    /// `tar -c`'s bytes, pinned: the hashes were captured from the writer as it
    /// was before it moved into the shared `archive` crate, so a change to that
    /// writer which moves a single byte of what `tar -c` produces fails here.
    /// The tree covers what reaches a header: an executable and a
    /// non-executable file (and modes beyond the execute bit), a nested
    /// directory, symlinks, and a path over tar's 100-byte name field.
    #[test]
    fn tar_create_bytes_are_pinned() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = hcore::fsutil::tempdir().unwrap();
        write(dir.path(), "a.txt", "aye");
        write(dir.path(), "bin/tool", "#!/bin/sh\necho hi\n");
        write(dir.path(), "secret", "s");
        let long = format!("sub/{}.txt", "x".repeat(120));
        write(dir.path(), &long, "long");
        let chmod = |rel: &str, mode: u32| {
            std::fs::set_permissions(dir.path().join(rel), std::fs::Permissions::from_mode(mode))
                .unwrap();
        };
        chmod("bin/tool", 0o750);
        chmod("secret", 0o600);
        std::os::unix::fs::symlink("a.txt", dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink("../bin", dir.path().join("sub/dirlink")).unwrap();

        let outs = hcore::fsutil::tempdir().unwrap();
        let digest = |gzip: bool, zstd: bool, mtime: u64| {
            let out = outs.path().join("out");
            let o = TarOptions {
                create: true,
                gzip,
                zstd,
                file: Some(out.clone()),
                dir: Some(dir.path().to_path_buf()),
                paths: vec![PathBuf::from(".")],
                ..TarOptions::default()
            };
            tar_create_at(&o, mtime).unwrap();
            let bytes = std::fs::read(&out).unwrap();
            format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&bytes))
        };
        let got = [
            digest(false, false, 0),
            digest(false, false, 1_700_000_000),
            digest(true, false, 0),
            digest(false, true, 0),
        ];
        assert_eq!(
            got,
            [
                "8f0956b970fb5ab2",
                "f6642111ec18513d",
                "01e664c7a5e40f2a",
                "c673fbe7852eb226"
            ],
            "tar, tar at a non-zero epoch, tar.gz, tar.zst"
        );
    }

    /// A FILE argument spelled with `.` or doubled separators archives under
    /// its normalized name, as it did before the shared writer, which refuses
    /// such names, took over.
    #[test]
    fn a_file_argument_is_archived_under_its_normalized_name() {
        let dir = hcore::fsutil::tempdir().unwrap();
        write(dir.path(), "a.txt", "aye");
        write(dir.path(), "a/b", "bee");
        let outs = hcore::fsutil::tempdir().unwrap();
        let build = |name: &str, path: &str| {
            let out = outs.path().join(name);
            assert_eq!(
                tar(argv(&[
                    "tar",
                    "-cf",
                    &out.to_string_lossy(),
                    "-C",
                    &dir.path().to_string_lossy(),
                    path,
                ])),
                OK,
                "tar -c {path}"
            );
            std::fs::read(out).unwrap()
        };
        let names = |bytes: &[u8]| -> Vec<String> {
            tar::Archive::new(bytes)
                .entries()
                .unwrap()
                .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
                .collect()
        };

        let dotted = build("dotted.tar", "./a.txt");
        assert_eq!(names(&dotted), ["a.txt"]);
        assert_eq!(
            dotted,
            build("plain.tar", "a.txt"),
            "`./a.txt` must archive to the same bytes as `a.txt`"
        );
        assert_eq!(names(&build("inner-dot.tar", "a/./b")), ["a/b"]);
        assert_eq!(names(&build("double-slash.tar", "a//b")), ["a/b"]);
    }

    #[test]
    fn source_date_epoch_is_parsed_or_defaults_to_zero() {
        assert_eq!(parse_epoch(Some("1234567890")), 1_234_567_890);
        assert_eq!(parse_epoch(None), 0, "no epoch means the start of time");
        assert_eq!(parse_epoch(Some("")), 0, "an empty value is not a date");
        assert_eq!(parse_epoch(Some("tomorrow")), 0, "nor is prose");
    }

    #[test]
    fn tar_round_trips_through_gzip() {
        let src = hcore::fsutil::tempdir().unwrap();
        write(src.path(), "hello.txt", "world");
        let out = src.path().join("a.tgz");
        assert_eq!(
            tar(argv(&[
                "tar",
                "-czf",
                &out.to_string_lossy(),
                "-C",
                &src.path().to_string_lossy(),
                "hello.txt",
            ])),
            OK
        );

        let dest = hcore::fsutil::tempdir().unwrap();
        assert_eq!(
            tar(argv(&[
                "tar",
                "-xf",
                &out.to_string_lossy(),
                "-C",
                &dest.path().to_string_lossy(),
            ])),
            OK
        );
        assert_eq!(
            std::fs::read_to_string(dest.path().join("hello.txt")).unwrap(),
            "world"
        );
    }

    #[test]
    fn gzip_is_reproducible_and_round_trips() {
        let dir = hcore::fsutil::tempdir().unwrap();
        let make = |name: &str| {
            write(dir.path(), name, "the same content");
            let p = dir.path().join(name);
            assert_eq!(gzip(argv(&["gzip", "-k", &p.to_string_lossy()])), OK);
            std::fs::read(dir.path().join(format!("{name}.gz"))).unwrap()
        };
        // Two files with identical content compress to identical bytes only if
        // the name and mtime stay out of the header.
        assert_eq!(make("one"), make("two"));

        let p = dir.path().join("one.gz");
        assert_eq!(gunzip(argv(&["gunzip", &p.to_string_lossy()])), OK);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("one")).unwrap(),
            "the same content"
        );
    }

    #[test]
    fn gzip_removes_its_input_unless_told_to_keep_it() {
        let dir = hcore::fsutil::tempdir().unwrap();
        write(dir.path(), "gone", "x");
        let p = dir.path().join("gone");
        assert_eq!(gzip(argv(&["gzip", &p.to_string_lossy()])), OK);
        assert!(!p.exists(), "gzip replaces its input");
        assert!(dir.path().join("gone.gz").exists());
    }

    #[test]
    fn zstd_round_trips() {
        let dir = hcore::fsutil::tempdir().unwrap();
        write(dir.path(), "z", "compress me");
        let p = dir.path().join("z");
        assert_eq!(zstd(argv(&["zstd", "-k", &p.to_string_lossy()])), OK);
        let zp = dir.path().join("z.zst");
        assert!(zp.exists());
        assert_eq!(zstd(argv(&["zstd", "-d", "-k", &zp.to_string_lossy()])), OK);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "compress me");
    }

    #[test]
    fn compression_is_detected_from_the_bytes_not_the_name() {
        // A `.tar` that is actually gzipped must still extract: guessing from
        // the name is how you get a confusing failure instead of a file.
        let src = hcore::fsutil::tempdir().unwrap();
        write(src.path(), "f", "content");
        let out = src.path().join("misnamed.tar");
        assert_eq!(
            tar(argv(&[
                "tar",
                "-czf",
                &out.to_string_lossy(),
                "-C",
                &src.path().to_string_lossy(),
                "f",
            ])),
            OK
        );
        let dest = hcore::fsutil::tempdir().unwrap();
        assert_eq!(
            tar(argv(&[
                "tar",
                "-xf",
                &out.to_string_lossy(),
                "-C",
                &dest.path().to_string_lossy(),
            ])),
            OK
        );
        assert_eq!(
            std::fs::read_to_string(dest.path().join("f")).unwrap(),
            "content"
        );
    }
}
