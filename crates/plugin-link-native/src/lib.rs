//! The native link: a plugin in a shared library, over the C layer of
//! `heph_plugin.h`.
//!
//! [`load`] finds a library's entry, and [`NativePlugin::connect`] opens as many
//! connections as one likes; [`plugin_abi::link`] says what to do with one. A
//! library that was loaded is never unloaded, not even one that turned out to be
//! no plugin: its code may have started threads, and what it handed across is
//! valid until the process exits (rule "Threads, lifetime, failure").
//!
//! Loading a library runs its code, before heph has asked it anything. Code that
//! crashes there, or an entry that throws a C++ exception, ends heph; a panic in
//! a Rust plugin is a refusal.

mod error;
mod header;
#[cfg(test)]
mod tests;

pub use error::{LoadError, Reason};

use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
use plugin_abi::capi::Entry;
use plugin_abi::capi::raw::HephPluginConnect;
use plugin_abi::link::{
    self, ConnectError, Connected, ErrorEncoder, KNOWN, Known, Link, NoEntry, Object,
};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;

/// A plugin whose library is loaded.
#[derive(Debug, Clone)]
pub struct NativePlugin {
    path: PathBuf,
    entry: Entry,
}

impl NativePlugin {
    /// The library's absolute path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What carries its connections. heph's hello depends on it.
    pub fn link(&self) -> Link {
        self.entry.link()
    }

    /// Opens a connection, as [`Entry::connect`] does: the `open` of
    /// [`session::connect`](plugin_abi::session::connect), which says of which
    /// library an error is.
    pub fn connect(
        &self,
        hello: &[u8],
        root: Arc<dyn Object>,
        error: ErrorEncoder,
    ) -> Result<Connected, ConnectError> {
        self.entry.connect(hello, root, error)
    }
}

/// Loads the plugin at `path`, which may be loaded already: then its statics are
/// shared, and its connections are not. A relative path starts at the current
/// directory.
///
/// A library is known by its path. One that was replaced by another at the same
/// path keeps its old code until heph exits, so a new version needs a new path.
/// A copy at another path is another plugin, with statics of its own. The
/// system's debugging variables, such as `DYLD_LIBRARY_PATH`, may put another
/// library in its place.
pub fn load(path: &Path) -> Result<NativePlugin, LoadError> {
    load_with(KNOWN, path)
}

fn load_with(known: &[Known], path: &Path) -> Result<NativePlugin, LoadError> {
    let failed = |path: &Path, reason| LoadError {
        path: path.to_path_buf(),
        reason,
    };
    // `dlopen` looks for a name without a slash in the system's directories.
    let path = std::path::absolute(path).map_err(|why| failed(path, Reason::Unreadable(why)))?;
    let (known, symbol) = find(known, &path).map_err(|reason| failed(&path, reason))?;
    let entry = entry(known, symbol).map_err(|reason| failed(&path, reason))?;
    Ok(NativePlugin { path, entry })
}

/// Loads the library at the absolute `path`, and finds the newest entry of
/// `known` in it.
fn find(known: &[Known], path: &Path) -> Result<(Known, NonNull<c_void>), Reason> {
    // Before `dlopen`, which would wait for the other end of a pipe.
    let file = std::fs::metadata(path).map_err(|why| match why.kind() {
        std::io::ErrorKind::NotFound => Reason::Missing,
        _ => Reason::Unreadable(why),
    })?;
    if !file.is_file() {
        return Err(Reason::NotAFile(file.file_type()));
    }
    // `RTLD_NOW`: a function that exists nowhere fails here, and not in the
    // middle of a build at its first call (which is what `Library::new` asks
    // for). `RTLD_LOCAL`: two plugins with the same names keep them apart. It is
    // the default on Linux and not on macOS, so it is always said.
    //
    // SAFETY: this runs the library's initializers. Whoever configured the plugin
    // trusts its code with much more than that.
    let library = unsafe { Library::open(Some(path), RTLD_NOW | RTLD_LOCAL) };
    let library = library.map_err(|why| {
        header::wrong(path).unwrap_or_else(|| {
            use std::error::Error as _;
            // The error's own text is only "dlopen failed".
            let words = why.source().map(ToString::to_string);
            let words = words.unwrap_or_else(|| why.to_string());
            // macOS writes several lines.
            let lines: Vec<&str> = words.lines().map(str::trim).collect();
            Reason::System(lines.join(" "))
        })
    })?;
    // Never unloaded, whatever comes next.
    let library: &'static Library = Box::leak(Box::new(library));
    let symbol = |name: &str| {
        // SAFETY: read as an address only; `entry` gives it a type.
        let symbol = unsafe { library.get::<*mut c_void>(name) }.ok()?;
        NonNull::new(symbol.into_raw())
    };
    link::pick(known, symbol).map_err(|none| match none {
        NoEntry::TooNew { layer } => Reason::TooNew { layer },
        // The entries of the interface before this one. Plugins of this one
        // export the second too, beside their own.
        NoEntry::NotFound
            if ["heph_plugin_create", "heph_plugin_abi_semver"]
                .iter()
                .any(|name| symbol(name).is_some()) =>
        {
            Reason::BuiltBefore
        }
        // macOS loads a program like a library.
        NoEntry::NotFound => header::wrong(path).unwrap_or(Reason::NotAPlugin),
    })
}

/// The entry at `symbol`, by the rules of the C layer it belongs to.
fn entry(known: Known, symbol: NonNull<c_void>) -> Result<Entry, Reason> {
    match known.layer {
        1 => {
            // SAFETY: a function pointer is as wide as any other, and the header
            // gives the symbol of layer 1 this type, forever.
            let connect =
                unsafe { std::mem::transmute::<*mut c_void, HephPluginConnect>(symbol.as_ptr()) };
            // SAFETY: a library that exports the symbol says that it keeps the
            // header's rules, and it is never unloaded.
            Ok(unsafe { Entry::new(connect) })
        }
        // `every_known_layer_has_an_entry` keeps this away from users.
        layer => Err(Reason::TooNew { layer }),
    }
}
