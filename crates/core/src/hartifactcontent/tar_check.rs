//! Checks a tar archive that heph did not make, such as one from a plugin. Every
//! reader of an accepted archive finds the same files in it. The rules are at the
//! top of `proto/protocol/artifact.proto`. An archive that
//! [`TarPacker`](super::tar::TarPacker) makes needs no check.

use super::tar::{MemberKind, check_links};
use anyhow::{Context as _, bail, ensure};
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use tar::{Archive, Entries, EntryType};

const BLOCK: u64 = 512;

/// Checks `archive`. It reads all of it, so the caller can hash the bytes in the
/// same pass. It calls `stop` before each entry, and fails once `stop` returns
/// true.
pub fn check<R: Read>(archive: R, stop: &dyn Fn() -> bool) -> anyhow::Result<()> {
    let mut archive = Archive::new(Counted::new(archive));
    let entries = archive.entries().context("reading the archive")?;
    let end = check_entries(entries, stop)?;
    check_end(archive.into_inner(), end)
}

/// [`check`], but it does not read the data of the files.
pub fn check_headers<R: Read + Seek>(archive: R, stop: &dyn Fn() -> bool) -> anyhow::Result<()> {
    let mut archive = Archive::new(Counted::new(archive));
    let entries = archive.entries_with_seek().context("reading the archive")?;
    let end = check_entries(entries, stop)?;
    check_end(archive.into_inner(), end)
}

/// Checks every entry, and returns the offset at which the last one ends.
fn check_entries<R: Read>(entries: Entries<'_, R>, stop: &dyn Fn() -> bool) -> anyhow::Result<u64> {
    let mut members = Vec::new();
    let mut end = 0u64;
    for entry in entries {
        ensure!(!stop(), "the check of an archive was cancelled");
        let after = || match members.last() {
            Some((path, _)) => format!("reading the entry after {path:?}"),
            None => "reading the first entry".to_owned(),
        };
        let mut entry = entry.with_context(after)?;
        let raw = entry.path_bytes().into_owned();
        let shown = String::from_utf8_lossy(&raw).into_owned();
        let kind = member(&mut entry).with_context(|| format!("the entry {shown:?}"))?;
        let size = entry.size().checked_next_multiple_of(BLOCK);
        let next = size.and_then(|size| entry.raw_file_position().checked_add(size));
        end = next.with_context(|| format!("the entry {shown:?} is too long"))?;
        // `member` has checked that the path is UTF-8, so `shown` is exact. The
        // path of a directory may end in `/`, which is removed here.
        let path = match (&kind, shown.strip_suffix('/')) {
            (MemberKind::Dir, Some(path)) => path.to_owned(),
            _ => shown,
        };
        members.push((path, kind));
    }
    check_paths(&members)?;
    check_links(&members, true)?;
    Ok(end)
}

/// The kind of an entry. An entry that breaks a rule on its own is an error.
fn member<R: Read>(entry: &mut tar::Entry<'_, R>) -> anyhow::Result<MemberKind> {
    let header = entry.header();
    let of = header.entry_type();
    let dir = match of {
        EntryType::Regular | EntryType::Symlink => false,
        EntryType::Directory => true,
        _ => bail!("it is a {of:?}, and an archive has files, symbolic links and directories"),
    };
    ensure!(
        header.as_ustar().is_some() || header.as_gnu().is_some(),
        "its header is neither ustar's nor GNU tar's"
    );
    let in_header = header.entry_size().context("its size")?;
    check_pax(entry)?;
    // heph's own readers use the size in the header.
    ensure!(
        entry.size() == in_header,
        "a PAX record says that it has {} bytes, and its header {in_header}: heph cannot read that yet",
        entry.size()
    );
    let path = entry.path_bytes();
    let path = std::str::from_utf8(&path).context("its path is not UTF-8")?;
    let path = match dir {
        true => path.strip_suffix('/').unwrap_or(path),
        false => path,
    };
    let odd = |part: &str| matches!(part, "" | "." | "..");
    ensure!(
        !path.split('/').any(odd) && !path.contains('\0'),
        "its path is not a relative one without an empty part, a `.`, a `..` and a zero byte"
    );
    if of != EntryType::Symlink {
        return Ok(match dir {
            true => MemberKind::Dir,
            false => MemberKind::File,
        });
    }
    let target = entry.link_name_bytes().unwrap_or_default();
    let target = std::str::from_utf8(&target).context("its target is not UTF-8")?;
    ensure!(
        !target.is_empty() && !target.contains('\0'),
        "its target {target:?} is empty or has a zero byte"
    );
    Ok(MemberKind::Link(target.into()))
}

/// Refuses two PAX records with the same key, because readers differ in which one
/// they use. Refuses a sparse file, because few readers support it.
fn check_pax<R: Read>(entry: &mut tar::Entry<'_, R>) -> anyhow::Result<()> {
    let mut seen = Vec::new();
    for record in entry.pax_extensions()?.into_iter().flatten() {
        let key = record?.key_bytes();
        ensure!(!key.starts_with(b"GNU.sparse."), "it is a sparse file");
        if matches!(key, b"path" | b"linkpath" | b"size") {
            let key = String::from_utf8_lossy(key);
            ensure!(!seen.contains(&key), "it has two PAX records {key:?}");
            seen.push(key);
        }
    }
    Ok(())
}

/// Each path must occur once, and only a directory may have entries below it.
fn check_paths(members: &[(String, MemberKind)]) -> anyhow::Result<()> {
    let mut all = HashMap::with_capacity(members.len());
    for (path, kind) in members {
        ensure!(
            all.insert(path.as_str(), kind).is_none(),
            "the entry {path:?} is there twice"
        );
    }
    for (path, _) in members {
        let mut below = path.as_str();
        while let Some((parent, _)) = below.rsplit_once('/') {
            let is = match all.get(parent) {
                None | Some(MemberKind::Dir) => "",
                Some(MemberKind::Link(_)) => "a link",
                Some(_) => "a file",
            };
            ensure!(
                is.is_empty(),
                "the entry {path:?} is below {parent:?}, which is {is}"
            );
            below = parent;
        }
    }
    Ok(())
}

/// The archive must end in two blocks of zeroes, with only zeroes after them. The
/// `tar` crate does not check this: it stops at the first block of zeroes or at the
/// end of the bytes. So an archive cut off between two entries would look whole.
fn check_end<R: Read>(mut rest: Counted<R>, end: u64) -> anyhow::Result<()> {
    let mut block = [0u8; 4096];
    loop {
        let read = match rest.read(&mut block) {
            Err(why) if why.kind() == io::ErrorKind::Interrupted => continue,
            read => read.context("reading the archive's end")?,
        };
        let Some(read) = block.get(..read).filter(|read| !read.is_empty()) else {
            break;
        };
        ensure!(
            read.iter().all(|byte| *byte == 0),
            "there is something behind the archive's end"
        );
    }
    ensure!(
        rest.at >= end.saturating_add(2 * BLOCK),
        "the archive is cut off: it does not end in two blocks of zeroes"
    );
    Ok(())
}

/// A reader that keeps its offset in `at`.
struct Counted<R> {
    from: R,
    at: u64,
}

impl<R> Counted<R> {
    fn new(from: R) -> Self {
        Self { from, at: 0 }
    }
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        let read = self.from.read(to)?;
        self.at = self.at.saturating_add(u64::try_from(read).unwrap_or(0));
        Ok(read)
    }
}

impl<R: Seek> Seek for Counted<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.at = self.from.seek(to)?;
        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tar::{Builder, Header};

    /// The type, the path and the link target of an entry. They are written to the
    /// archive unchecked.
    type Raw<'a> = (EntryType, &'a [u8], &'a [u8]);

    fn header(of: EntryType, path: &[u8], target: &[u8], size: usize) -> Header {
        let mut header = Header::new_gnu();
        header.set_size(size.try_into().expect("a size"));
        header.set_entry_type(of);
        header.set_mode(0o644);
        let old = header.as_old_mut();
        let name = old.name.get_mut(..path.len()).expect("a short path");
        name.copy_from_slice(path);
        let link = old.linkname.get_mut(..target.len()).expect("a short one");
        link.copy_from_slice(target);
        if of == EntryType::GNUSparse {
            // GNU tar writes a file that is one hole like this: no data, and the
            // offset at which the file ends.
            let gnu = header.as_gnu_mut().expect("GNU's");
            gnu.realsize = *b"00000002000\0";
            gnu.sparse[0].offset = *b"00000002000\0";
            gnu.sparse[0].numbytes = *b"00000000000\0";
        }
        header.set_cksum();
        header
    }

    fn archive(entries: &[Raw<'_>]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        for (of, path, target) in entries {
            let data: &[u8] = match of {
                EntryType::Regular => b"some text",
                _ => b"",
            };
            let header = header(*of, path, target, data.len());
            builder.append(&header, data).expect("an entry");
        }
        builder.into_inner().expect("an archive")
    }

    /// The result of [`check`]. [`check_headers`] must accept or refuse the same
    /// archives.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "the result is what the test looks at"
    )]
    fn said(archive: &[u8]) -> Result<(), String> {
        let say = |checked: anyhow::Result<()>| checked.map_err(|why| format!("{why:#}"));
        let whole = say(check(archive, &|| false));
        let headers = say(check_headers(Cursor::new(archive), &|| false));
        assert_eq!(whole.is_ok(), headers.is_ok(), "{whole:?} {headers:?}");
        whole
    }

    const FILE: EntryType = EntryType::Regular;
    const DIR: EntryType = EntryType::Directory;
    const LINK: EntryType = EntryType::Symlink;

    #[test]
    fn what_the_rules_allow_is_taken() {
        let cases: &[&[Raw<'_>]] = &[
            &[],
            &[
                (FILE, b"a", b""),
                (FILE, b"b/c", b""),
                (FILE, b"b/..d", b""),
            ],
            // A directory before its file, an empty one, and one after its file.
            &[(DIR, b"a/", b""), (FILE, b"a/b", b""), (DIR, b"c", b"")],
            &[(FILE, b"a/b", b""), (DIR, b"a/", b"")],
            &[(LINK, b"a/l", b"../b/c"), (FILE, b"b/c", b"")],
            // A link to a directory without an entry of its own, and one to the root.
            &[
                (LINK, b"l", b"b/"),
                (FILE, b"b/c", b""),
                (LINK, b"b/r", b".."),
            ],
            &[(LINK, b"l", b"m"), (LINK, b"m", b"f"), (FILE, b"f", b"")],
        ];
        for case in cases {
            assert_eq!(said(&archive(case)), Ok(()), "{case:?}");
        }
    }

    #[test]
    fn what_a_reader_could_take_otherwise_is_refused() {
        let cases: &[(&str, &[Raw<'_>], &str)] = &[
            ("up", &[(FILE, b"../a", b"")], "\"../a\""),
            ("up inside", &[(FILE, b"a/../b", b"")], "\"a/../b\""),
            ("absolute", &[(FILE, b"/a", b"")], "\"/a\""),
            ("a dot", &[(FILE, b"./a", b"")], "\"./a\""),
            ("an empty part", &[(FILE, b"a//b", b"")], "\"a//b\""),
            ("no path", &[(FILE, b"", b"")], "\"\""),
            ("the root", &[(DIR, b"./", b"")], "\"./\""),
            ("a file that ends so", &[(FILE, b"a/", b"")], "\"a/\""),
            ("two slashes", &[(DIR, b"a//", b"")], "\"a//\""),
            ("no text", &[(FILE, b"a\xff", b"")], "UTF-8"),
            (
                "twice",
                &[(FILE, b"a", b""), (FILE, b"a", b"")],
                "\"a\" is there twice",
            ),
            (
                "a directory twice",
                &[(DIR, b"a/", b""), (DIR, b"a", b"")],
                "twice",
            ),
            (
                "both",
                &[(FILE, b"a", b""), (DIR, b"a/", b"")],
                "\"a\" is there twice",
            ),
            (
                "below a file",
                &[(FILE, b"a", b""), (FILE, b"a/b/c", b"")],
                "\"a/b/c\" is below \"a\", which is a file",
            ),
            (
                "below a file that comes later",
                &[(FILE, b"a/b", b""), (FILE, b"a", b"")],
                "\"a/b\" is below \"a\", which is a file",
            ),
            (
                "below a link",
                &[(LINK, b"l", b"d"), (FILE, b"l/b", b""), (FILE, b"d/c", b"")],
                "\"l/b\" is below \"l\", which is a link",
            ),
            (
                "a hard link that leads out",
                &[(EntryType::Link, b"h", b"../../secret")],
                "\"h\": it is a Link",
            ),
            (
                "a hard link inside",
                &[(FILE, b"a", b""), (EntryType::Link, b"h", b"a")],
                "\"h\": it is a Link",
            ),
            ("a FIFO", &[(EntryType::Fifo, b"p", b"")], "it is a Fifo"),
            ("a device", &[(EntryType::Char, b"c", b"")], "it is a Char"),
            (
                "a contiguous file",
                &[(EntryType::Continuous, b"s", b"")],
                "Continuous",
            ),
            (
                "GNU's sparse file",
                &[(EntryType::GNUSparse, b"s", b"")],
                "\"s\": it is a GNUSparse",
            ),
            (
                "a link out",
                &[(LINK, b"a/l", b"../../b")],
                "a/l -> ../../b",
            ),
            ("an absolute link", &[(LINK, b"l", b"/etc")], "l -> /etc"),
            ("a link to nothing", &[(LINK, b"l", b"b")], "l -> b"),
            ("a link to itself", &[(LINK, b"l", b"l")], "loops"),
            ("a link without a target", &[(LINK, b"l", b"")], "\"l\""),
            (
                "a link through a file",
                &[
                    (LINK, b"l", b"a/../b"),
                    (FILE, b"a", b""),
                    (FILE, b"b", b""),
                ],
                "l -> a/../b",
            ),
            (
                "a link to a file as a directory",
                &[(LINK, b"l", b"a/"), (FILE, b"a", b"")],
                "l -> a/",
            ),
            (
                "a link to a file's inside",
                &[(LINK, b"l", b"a/."), (FILE, b"a", b"")],
                "l -> a/.",
            ),
        ];
        for (what, entries, expected) in cases {
            let why = said(&archive(entries)).expect_err(what);
            assert!(why.contains(expected), "{what}: {why}");
        }
    }

    /// An archive with a chain of `links` links: `0` points to `1`, and so on, and
    /// the last one points to the file `end`.
    fn chain(links: usize) -> Vec<u8> {
        let all: Vec<_> = (0..links)
            .map(|at| match at + 1 == links {
                true => (at.to_string(), "end".to_owned()),
                false => (at.to_string(), (at + 1).to_string()),
            })
            .collect();
        let mut entries: Vec<Raw<'_>> = all
            .iter()
            .map(|(path, target)| (LINK, path.as_bytes(), target.as_bytes()))
            .collect();
        entries.push((FILE, b"end", b""));
        archive(&entries)
    }

    /// The rules of the plugin protocol contain this number, so it must not change,
    /// even if the limit of heph's own packer does.
    const MOST_LINKS: usize = 32;

    /// The link that is resolved counts as one of the 32.
    #[test]
    fn a_link_is_resolved_through_at_most_32_links_in_all() {
        assert_eq!(said(&chain(MOST_LINKS)), Ok(()));
        let why = said(&chain(MOST_LINKS + 1)).expect_err("one too many");
        assert!(why.contains("symlink 0 -> 1 loops"), "{why}");
    }

    /// The operating system must be able to open every link that heph accepts.
    #[test]
    fn a_file_behind_the_longest_chain_can_be_opened() {
        let dir = tempfile::tempdir().expect("a directory");
        // Links in the path of the directory count too, and `/var` is a link on
        // macOS.
        let root = dir.path().canonicalize().expect("its own path");
        let longest = chain(MOST_LINKS);
        Archive::new(&longest[..]).unpack(&root).expect("unpacked");
        std::fs::write(root.join("end"), "it").expect("written");
        let read = std::fs::read_to_string(root.join("0"));
        assert_eq!(read.expect("opened"), "it");
    }

    /// The key and the value of a PAX record.
    type Record<'a> = (&'a str, &'a [u8]);

    /// An archive with PAX records of type `of`, followed by one file `a`.
    fn with_pax(of: u8, records: &[Record<'_>]) -> Vec<u8> {
        let mut text = Vec::new();
        for (key, value) in records {
            // The length of a record includes the digits of the length itself.
            let rest = key.len() + value.len() + 3;
            let mut length = rest + 1;
            while length != rest + length.to_string().len() {
                length += 1;
            }
            text.extend_from_slice(format!("{length} {key}=").as_bytes());
            text.extend_from_slice(value);
            text.push(b'\n');
        }
        let mut builder = Builder::new(Vec::new());
        let pax = header(EntryType::new(of), b"pax", b"", text.len());
        builder.append(&pax, &text[..]).expect("records");
        let file = header(FILE, b"a", b"", 1);
        builder.append(&file, &b"x"[..]).expect("a file");
        builder.into_inner().expect("an archive")
    }

    #[test]
    fn pax_records_count_only_where_every_reader_knows_them() {
        let long = "p/".repeat(200) + "f";
        for fine in [
            &[("path", long.as_bytes()), ("mtime", b"1.5"), ("uid", b"7")][..],
            &[("size", b"1")],
        ] {
            assert_eq!(said(&with_pax(b'x', fine)), Ok(()), "{fine:?}");
        }
        let cases: &[(u8, &[Record<'_>], &str)] = &[
            (b'x', &[("path", b"../out")], "\"../out\""),
            (b'x', &[("path", b"b\0c")], "zero byte"),
            (b'x', &[("path", b"b"), ("path", b"c")], "two PAX records"),
            (b'x', &[("GNU.sparse.major", b"1")], "sparse"),
            // heph's readers use the size in the header, not this one.
            (b'x', &[("size", b"0")], "0 bytes, and its header 1"),
            (b'g', &[("mtime", b"1")], "XGlobalHeader"),
        ];
        for (of, records, expected) in cases {
            let why = said(&with_pax(*of, records)).expect_err(expected);
            assert!(why.contains(expected), "{records:?}: {why}");
        }
    }

    #[test]
    fn an_archive_that_does_not_end_as_one_is_refused() {
        let whole = archive(&[(FILE, b"a", b""), (FILE, b"b", b"")]);
        // Two entries, each a header block and a data block, and two end blocks.
        assert_eq!(whole.len(), 6 * 512);
        let padded = [&whole[..], &[0; 10 * 512]].concat();
        assert_eq!(said(&padded), Ok(()), "as `tar` pads one");
        for cut in [0, 100, 512, 600, 1024, 1500, 2048, 5 * 512] {
            said(&whole[..cut]).expect_err("cut off");
        }
        let two = [&whole[..], &whole].concat();
        let why = said(&two).expect_err("two archives");
        assert!(why.contains("behind the archive's end"), "{why}");
        let mut squeezed = b"\x1f\x8b\x08".to_vec();
        squeezed.resize(2048, 7);
        said(&squeezed).expect_err("a compressed one");
    }

    #[test]
    fn a_check_stops_when_it_is_asked_to() {
        let archive = archive(&[(FILE, b"a", b"")]);
        check(&archive[..], &|| true).expect_err("stopped");
    }
}
