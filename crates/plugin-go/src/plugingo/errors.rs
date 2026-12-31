use std::fmt;

/// Returned by `read_golist_package` when `go list -e` reports the package has
/// no buildable Go files: `go_files`, `test_go_files` and `xtest_go_files` are
/// all empty, and go list set the `error` field. The error is typically "no Go
/// files in <dir>" or "build constraints exclude all Go files in <dir>".
///
/// Callers detect it via `hmemoizer::downcast_chain_ref::<NoGoFilesError>` to
/// short-circuit to `GetError::NotFound`.
#[derive(Debug, Clone)]
pub struct NoGoFilesError {
    pub import_path: String,
}

impl fmt::Display for NoGoFilesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no Go files in package {}", self.import_path)
    }
}

impl std::error::Error for NoGoFilesError {}

/// Returned when a `go list` subprocess exits non-zero. [`NoGoFilesError`] is
/// a "not found" signal; this one is a real failure and carries the stderr
/// tail. `Display` includes the tail, so it shows up in the rendered cause.
#[derive(Debug, Clone)]
pub struct GoListError {
    pub import_path: String,
    pub stderr_tail: String,
}

impl fmt::Display for GoListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.import_path.is_empty() {
            write!(f, "go list failed")?;
        } else {
            write!(f, "go list failed for {}", self.import_path)?;
        }
        if !self.stderr_tail.is_empty() {
            write!(f, "\n{}", self.stderr_tail)?;
        }
        Ok(())
    }
}

impl std::error::Error for GoListError {}
