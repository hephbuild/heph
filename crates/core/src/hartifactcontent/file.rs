use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::{Content, ReadSeek, WalkEntry, WalkEntryKind};

/// The [`Content`] of a single file on disk, such as the log of a process. Each
/// read opens the file, so this holds none of its bytes in memory. The file must
/// still exist when it is read.
#[derive(Debug, Clone)]
pub struct FileContent {
    path: PathBuf,
}

impl FileContent {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open(&self) -> anyhow::Result<std::fs::File> {
        std::fs::File::open(&self.path).with_context(|| format!("opening {}", self.path.display()))
    }
}

impl Content for FileContent {
    fn reader(&self) -> anyhow::Result<Box<dyn io::Read>> {
        Ok(Box::new(self.open()?))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let name = self.path.file_name().map(PathBuf::from).unwrap_or_default();
        let size = std::fs::metadata(&self.path)
            .with_context(|| format!("stat {}", self.path.display()))?
            .len();
        let entry = WalkEntry {
            path: name,
            kind: WalkEntryKind::File {
                data: self.reader()?,
                x: false,
                size,
            },
        };
        Ok(Box::new(std::iter::once(Ok(entry))))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        // Empty means that the content has no hash. Nothing looks up a log by
        // its hash.
        Ok(String::new())
    }

    fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
        Ok(Some(Box::new(self.open()?)))
    }

    /// `None` when the file does not exist, because a caller opens the path and
    /// does not fall back to the byte stream (see [`Content::file_path`]). The
    /// file can be missing: the log in a sandbox is deleted on the target's next
    /// run.
    fn file_path(&self) -> Option<PathBuf> {
        self.path.is_file().then(|| self.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[test]
    fn reads_backing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("log.txt");
        std::fs::write(&path, b"line1\nline2\n").expect("write");

        let content = FileContent::new(&path);
        assert_eq!(content.file_path().as_deref(), Some(path.as_path()));

        let mut buf = String::new();
        content
            .reader()
            .expect("reader")
            .read_to_string(&mut buf)
            .expect("read");
        assert_eq!(buf, "line1\nline2\n");
    }

    #[test]
    fn missing_file_errors_on_read() {
        let content = FileContent::new("/no/such/log.txt");
        assert!(content.reader().is_err());
    }
}
