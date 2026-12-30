use std::fs::FileType;
use std::path::PathBuf;

/// A plugin library that cannot be used: which one, and why. The text has both,
/// so there is no [`source`](std::error::Error::source) that repeats it.
#[derive(Debug)]
pub struct LoadError {
    pub path: PathBuf,
    pub reason: Reason,
}

/// Why a library cannot be used. Its text says what to do, and ends without a
/// full stop: it is the end of somebody else's sentence.
#[derive(Debug)]
#[non_exhaustive]
pub enum Reason {
    Missing,
    /// The file, or a directory on the way to it, cannot be read.
    Unreadable(std::io::Error),
    /// It is this instead.
    NotAFile(FileType),
    /// Some other file, or a damaged one.
    NotALibrary,
    Program,
    /// A library, for these platforms. They are written as in a manifest.
    OtherPlatform {
        built_for: Vec<String>,
    },
    /// The system's loader said no to a library that is for this platform: these
    /// are its words, in one line. They name what is missing.
    System(String),
    /// Nothing in it is for heph.
    NotAPlugin,
    /// A plugin of the interface before this one.
    BuiltBefore,
    /// It has only the entry of a C layer that this heph does not know.
    TooNew {
        layer: u32,
    },
}

/// The platform this heph runs on.
pub(crate) fn this_platform() -> String {
    use std::env::consts::{ARCH, OS};
    platform(OS, ARCH)
}

/// `darwin/arm64`, from Rust's words.
pub(crate) fn platform(os: &str, arch: &str) -> String {
    let os = if os == "macos" { "darwin" } else { os };
    let arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}/{arch}")
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.reason)
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("there is no such file. Build it, or correct the path"),
            Self::Unreadable(why) => write!(f, "heph cannot read it: {why}"),
            Self::NotAFile(what) => write!(
                f,
                "it is a {}. Give the path of the library itself",
                match what.is_dir() {
                    true => "directory",
                    false => "pipe, a socket or a device",
                }
            ),
            Self::NotALibrary => f.write_str(
                "it is not a shared library, or it is damaged. Give the path of the library that \
                 the plugin's build made",
            ),
            Self::Program => f.write_str(
                "it is a program, not a shared library. Build the plugin as a library (in Rust, \
                 crate-type = [\"cdylib\"])",
            ),
            Self::OtherPlatform { built_for } => {
                let (built_for, this) = (built_for.join(" and "), this_platform());
                write!(
                    f,
                    "it is built for {built_for}, and this heph runs on {this}. Use the plugin's \
                     build for {this}"
                )
            }
            Self::System(words) => write!(
                f,
                "the system cannot load it. Either this machine lacks something that the plugin \
                 needs, or the plugin's build is wrong. The system says: {words}"
            ),
            Self::NotAPlugin => f.write_str(
                "it is a shared library, but not one of a heph plugin. Give the path of the \
                 plugin's own; if this is it, its source does not export the plugin",
            ),
            Self::BuiltBefore => f.write_str(
                "it was built before heph's plugin protocol. Use a release made for this heph, or \
                 rebuild it",
            ),
            Self::TooNew { .. } => f.write_str(
                "it needs a newer heph than this one. Upgrade heph, or use an older release of \
                 the plugin",
            ),
        }
    }
}

impl std::error::Error for LoadError {}
