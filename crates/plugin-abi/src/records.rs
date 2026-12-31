//! Records files (`records.proto`): lists that are too long for a message, which heph writes to disk
//! and a plugin reads during a run. A file is its records one after the other, each preceded by its
//! length as a protobuf varint. There is no header and no count.

use crate::codec;
use crate::convert::known;
use crate::feature::Features;
use crate::limits::MESSAGE_MAX_BYTES;
use crate::protocol::{features, pb};
use anyhow::{Context as _, bail, ensure};
use buffa::Message;
use std::ffi::OsString;
use std::io::{BufRead, Read as _, Write};
use std::marker::PhantomData;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

/// The most bytes that the length of a record can take.
const LENGTH_MAX: u32 = 5;

/// Appends `record` to `to`.
pub fn write<M: Message>(to: &mut impl Write, record: &M) -> anyhow::Result<()> {
    let bytes = record.encode_to_vec();
    ensure!(bytes.len() <= MESSAGE_MAX_BYTES, "a record is too long");
    let mut left = bytes.len();
    loop {
        let low = u8::try_from(left & 0x7f).context("a record's length")?;
        left >>= 7;
        let more = if left == 0 { 0 } else { 0x80 };
        to.write_all(&[low | more]).context("writing a record")?;
        if left == 0 {
            break;
        }
    }
    to.write_all(&bytes).context("writing a record")
}

/// The records of a file, up to its end or the first that is wrong.
pub struct Records<R, M> {
    from: R,
    done: bool,
    of: PhantomData<fn() -> M>,
}

impl<R: BufRead, M: Message + codec::Message> Records<R, M> {
    pub fn new(from: R) -> Self {
        Self {
            from,
            done: false,
            of: PhantomData,
        }
    }

    fn record(&mut self) -> anyhow::Result<Option<M>> {
        if self.from.fill_buf().context("reading a record")?.is_empty() {
            return Ok(None);
        }
        let length = self.length()?;
        ensure!(
            length <= MESSAGE_MAX_BYTES,
            "a record says that it has {length} bytes, and it may have {MESSAGE_MAX_BYTES}"
        );
        // Grows with the bytes that are there, so a wrong length cannot make it allocate too much.
        let mut bytes = Vec::new();
        let limit = u64::try_from(length).context("a record's length")?;
        let mut record = (&mut self.from).take(limit);
        let read = record.read_to_end(&mut bytes);
        let read = read.context("reading a record")?;
        ensure!(read == length, "the file ends inside a record");
        let record = M::decode_from_slice(&bytes).context("a record")?;
        // No field in a file belongs to a feature, and an unknown field is an error.
        let known = record.incoming(&Features::new(features::ALL, |_| None));
        known.map_err(anyhow::Error::new).context("a record")?;
        Ok(Some(record))
    }

    fn length(&mut self) -> anyhow::Result<usize> {
        let mut length = 0u64;
        for at in 0..LENGTH_MAX {
            let mut byte = [0u8];
            let read = self.from.read_exact(&mut byte);
            read.context("the file ends inside a record's length")?;
            let [byte] = byte;
            length |= u64::from(byte & 0x7f) << (7 * at);
            if byte & 0x80 == 0 {
                return usize::try_from(length).context("a record's length");
            }
        }
        bail!("a record's length takes more than {LENGTH_MAX} bytes")
    }
}

impl<R: BufRead, M: Message + codec::Message> Iterator for Records<R, M> {
    type Item = anyhow::Result<M>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let record = self.record().transpose();
        self.done = !matches!(record, Some(Ok(_)));
        record
    }
}

/// One file, link or directory of an input as it lies in the sandbox ([`pb::InputEntry`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEntry {
    pub path: PathBuf,
    pub source: PathBuf,
    pub kind: pb::EntryKind,
}

impl InputEntry {
    pub fn into_pb(self) -> anyhow::Result<pb::InputEntry> {
        let bytes = |path: PathBuf| path.into_os_string().into_vec();
        for path in [&self.path, &self.source] {
            check_absolute(path)?;
        }
        Ok(pb::InputEntry {
            path: Some(bytes(self.path)),
            source: Some(bytes(self.source)),
            kind: Some(self.kind.into()),
            __buffa_unknown_fields: Default::default(),
        })
    }

    pub fn from_pb(entry: pb::InputEntry) -> anyhow::Result<Self> {
        let pb::InputEntry {
            path,
            source,
            kind,
            __buffa_unknown_fields: _,
        } = entry;
        let path = PathBuf::from(OsString::from_vec(path.context("InputEntry.path")?));
        check_absolute(&path).context("InputEntry.path")?;
        let source = PathBuf::from(OsString::from_vec(source.context("InputEntry.source")?));
        check_absolute(&source).context("InputEntry.source")?;
        let kind = known(kind.context("InputEntry.kind")?, "InputEntry.kind")?;
        ensure!(
            kind != pb::EntryKind::Unspecified,
            "InputEntry.kind is missing"
        );
        Ok(Self { path, source, kind })
    }
}

/// Compares the text: `Path` itself leaves out a `.` and an empty part.
fn check_absolute(path: &Path) -> anyhow::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    let Some(parts) = bytes.strip_prefix(b"/") else {
        bail!("{path:?} is no absolute path");
    };
    if parts.split(|b| *b == b'/').any(|p| p == b"." || p == b"..") {
        bail!("{path:?} has a `.` or a `..`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> InputEntry {
        InputEntry {
            path: path.into(),
            source: "/stage/a".into(),
            kind: pb::EntryKind::File,
        }
    }

    fn file(entries: &[InputEntry]) -> Vec<u8> {
        let mut file = Vec::new();
        for entry in entries {
            let entry = entry.clone().into_pb().expect("a record");
            write(&mut file, &entry).expect("written");
        }
        file
    }

    fn read(file: &[u8]) -> anyhow::Result<Vec<InputEntry>> {
        Records::<_, pb::InputEntry>::new(file)
            .map(|record| InputEntry::from_pb(record?))
            .collect()
    }

    /// Covers a record whose length takes two bytes, and names that a list with one path per line
    /// cannot hold.
    #[test]
    fn what_is_written_is_read() {
        let long = format!("/s/{}", "a".repeat(200));
        let odd = OsString::from_vec(b"/s/line\nbreak\xff".to_vec());
        let entries = [entry("/s/a"), entry(&long), {
            InputEntry {
                path: odd.into(),
                kind: pb::EntryKind::Tree,
                ..entry("/s/b")
            }
        }];
        assert_eq!(read(&file(&entries)).expect("read"), entries);
        assert_eq!(read(&[]).expect("an empty file"), []);
    }

    /// Files as a plugin of protocol number 1 reads them. Their content and their encoding may never
    /// change, since heph keeps loading such a plugin.
    #[test]
    fn golden_bytes() {
        use pb::EntryKind as Kind;
        let entries: &[u8] = b"\
            \x0f\x0a\x04/s/a\x12\x05/st/a\x18\x01\
            \x10\x0a\x05/s/\xff\n\x12\x05/s/\xff\n\x18\x02\
            \x0d\x0a\x04/s/d\x12\x03/st\x18\x03";
        let read_as = |path: &[u8], source: &[u8], kind| InputEntry {
            path: OsString::from_vec(path.to_vec()).into(),
            source: OsString::from_vec(source.to_vec()).into(),
            kind,
        };
        let want = [
            read_as(b"/s/a", b"/st/a", Kind::File),
            read_as(b"/s/\xff\n", b"/s/\xff\n", Kind::Symlink),
            read_as(b"/s/d", b"/st", Kind::Tree),
        ];
        assert_eq!(read(entries).expect("the entries"), want);
        assert_eq!(file(&want), entries);

        // The second one's address is that of a target in the root package, with an argument.
        let sources: &[u8] = b"\
            \x0d\x0a\x03p/a\x12\x06\x0a\x01p\x12\x01t\
            \x12\x0a\x01b\x12\x0d\x0a\x00\x12\x01u\x1a\x06\x0a\x01k\x12\x01v";
        let records = Records::<_, pb::SourceMapEntry>::new(sources);
        let records: anyhow::Result<Vec<_>> = records.collect();
        let records = records.expect("the source map");
        let told = records.iter().map(|record| {
            let addr = record.addr.as_option().expect("an address");
            let args = addr.args.iter().map(|(k, v)| (&**k, &**v));
            (
                record.path.as_deref().expect("a path"),
                addr.package.as_deref().expect("a package"),
                addr.name.as_deref().expect("a name"),
                args.collect::<Vec<_>>(),
            )
        });
        let want: [(&[u8], _, _, _); 2] = [
            (b"p/a", "p", "t", Vec::new()),
            (b"b", "", "u", vec![("k", "v")]),
        ];
        assert_eq!(told.collect::<Vec<_>>(), want);
        let mut again = Vec::new();
        for record in &records {
            write(&mut again, record).expect("written");
        }
        assert_eq!(again, sources);
    }

    #[test]
    fn a_file_that_is_cut_or_wrong_is_refused() {
        let whole = file(&[entry(&format!("/s/{}", "a".repeat(200)))]);
        for cut in 1..whole.len() {
            assert!(read(&whole[..cut]).is_err(), "cut at {cut}");
        }
        for wrong in ["s/a", "/s/../a", "/s/./a"] {
            assert!(entry(wrong).into_pb().is_err(), "{wrong}");
        }
        let kindless = pb::InputEntry {
            path: Some(b"/a".to_vec()),
            source: Some(b"/a".to_vec()),
            ..Default::default()
        };
        let mut file = Vec::new();
        write(&mut file, &kindless).expect("written");
        assert!(read(&file).is_err(), "no kind");
        assert!(read(&[0xff; 9]).is_err(), "a length without an end");
        // Field 9 is unknown.
        assert!(read(&[2, 0x48, 1]).is_err(), "an unknown field");

        let why = |file: &[u8]| format!("{:#}", read(file).expect_err("it is wrong"));
        // Kind 3 is the last one.
        let of_kind = |kind| [b"\x0a\x0a\x02/a\x12\x02/a\x18", &[kind][..]].concat();
        read(&of_kind(3)).expect("a kind that is known");
        let error = why(&of_kind(99));
        assert!(error.contains("InputEntry.kind"), "{error}");
        assert!(error.contains("99"), "{error}");
        // The most that a record may have, 256 MiB, and one byte more. Neither is there.
        let error = why(b"\x80\x80\x80\x80\x01");
        assert_eq!(error, "the file ends inside a record");
        let error = why(b"\x81\x80\x80\x80\x01");
        assert_eq!(
            error,
            "a record says that it has 268435457 bytes, and it may have 268435456"
        );
    }
}
