//! Harness for the binary end-to-end suite.
//!
//! Every test here runs the *shipped* artifacts as a child process: the `heph`
//! binary that CI uploads, and the plugin cdylibs published with it. Nothing in
//! this crate links a workspace crate.
//!
//! A test belongs here only if an in-process test cannot cover it. There are
//! three such areas:
//!
//! - **The loader**: `dlopen` of a real cdylib, the handshake with it over the
//!   plugin protocol, and the resolution of manifests and checksums. An
//!   in-process test constructs the plugin directly and runs none of this.
//! - **The terminal**: the interactive TUI starts only when stderr is a tty, and
//!   it takes over the alternate screen. This needs a real PTY.
//! - **The process**: the exit status, and that the binary launches at all on
//!   this host (dyld or glibc resolves the shipped bytes).
//!
//! Tests of engine semantics, caching and provider logic go in `crates/e2e`.

#![allow(
    dead_code,
    reason = "this module is compiled into every test binary; each uses a subset of it"
)]

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

pub mod pty;
pub mod session;

pub mod pins;

/// Env var naming the staged artifact directory.
///
/// The `e2e` devenv script sets it. That script is the only supported
/// entrypoint, both locally and in CI. When the variable is missing, the tests
/// fail instead of skipping: a suite that never ran must not look like a suite
/// that passed.
pub const DIST_ENV: &str = "HEPH_E2E_DIST";

/// Native shared-library extension for the host, matching the suffix the build
/// job gives the published plugin cdylibs.
pub const DYLIB_EXT: &str = if cfg!(target_os = "macos") {
    "dylib"
} else {
    "so"
};

/// The staged artifact directory. It holds `heph` and `plugin-<name>.<ext>`. The
/// `e2e` script produces the same layout from a local release build and from
/// CI's downloaded artifacts.
pub struct Dist {
    root: PathBuf,
}

impl Dist {
    pub fn locate() -> Self {
        let root = PathBuf::from(std::env::var_os(DIST_ENV).expect(
            "HEPH_E2E_DIST is not set — run this suite through the `e2e` devenv script \
             (it stages the artifacts and sets it), not `cargo test` directly",
        ));
        assert!(
            root.join("heph").is_file(),
            "{DIST_ENV}={} does not contain a `heph` binary",
            root.display()
        );
        Self { root }
    }

    /// A `Dist` of a folder that has a `heph` and is not the staged one.
    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn heph(&self) -> PathBuf {
        self.root.join("heph")
    }

    /// Path to a published plugin cdylib, e.g. `plugin("go")` →
    /// `<dist>/plugin-go.<ext>`.
    pub fn plugin(&self, name: &str) -> PathBuf {
        self.root.join(format!("plugin-{name}.{DYLIB_EXT}"))
    }

    /// Path to a test-only plugin cdylib. It is built and staged with the
    /// shipped ones but never published. E.g. `test_plugin("entrypoint")` →
    /// `<dist>/test-entrypoint-plugin.<ext>`.
    pub fn test_plugin(&self, name: &str) -> PathBuf {
        self.root.join(format!("test-{name}-plugin.{DYLIB_EXT}"))
    }

    /// Configure a shipped plugin by manifest, as a workspace does. This writes
    /// `plugin-<name>.json` (with a checksum) into `dir`, and returns the
    /// `plugins:` entry that names it, to append to [`BASE_CONFIG`]. E.g.
    /// `plugin_entry(ws.root(), "aws")` for an `s3://` cache, whose backend is
    /// in the `aws` cdylib.
    pub fn plugin_entry(&self, dir: &Path, name: &str) -> Result<String> {
        let dylib = self.plugin(name);
        anyhow::ensure!(dylib.is_file(), "missing {}", dylib.display());
        let manifest = dir.join(format!("plugin-{name}.json"));
        let sum = sha256_file(&dylib)?;
        write_manifest(&manifest, name, &dylib, Some(&sum))?;
        Ok(format!("  - path: {}\n", manifest.display()))
    }
}

/// A temporary workspace: a temp tree with a `.hephconfig`, and a temp `HOME`
/// so that a run cannot touch the developer's real one.
pub struct Workspace {
    dir: TempDir,
    home: TempDir,
}

/// The plugins every fixture starts from: only what it takes to declare and run
/// a trivial target.
pub const BASE_CONFIG: &str = "plugins:\n  - builtin: buildfile\n    options:\n      patterns:\n        - BUILD\n  - builtin: exec\n  - builtin: bash\n";

impl Workspace {
    pub fn new() -> Result<Self> {
        let ws = Self {
            dir: tempfile::tempdir().context("create workspace tempdir")?,
            home: tempfile::tempdir().context("create home tempdir")?,
        };
        ws.config(BASE_CONFIG)?;
        Ok(ws)
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The temp `HOME` every [`Self::cmd`] runs with.
    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// Overwrite `.hephconfig`. Callers that need a plugin append to
    /// [`BASE_CONFIG`] rather than restating the builtins.
    pub fn config(&self, yaml: &str) -> Result<()> {
        std::fs::write(self.root().join(".hephconfig"), yaml).context("write .hephconfig")
    }

    pub fn write(&self, rel: impl AsRef<Path>, contents: &str) -> Result<()> {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        std::fs::write(&path, contents).with_context(|| format!("write {}", path.display()))
    }

    /// A `heph` command that runs in this workspace, isolated from the
    /// developer's environment: telemetry is off, `HOME` is the temp one, and
    /// self-update is off so that a run cannot re-exec into another binary.
    pub fn cmd(&self, dist: &Dist, args: &[&str]) -> Command {
        let mut cmd = Command::new(dist.heph());
        cmd.args(args)
            .current_dir(self.root())
            .env("HOME", self.home.path())
            .env("HEPH_CWD", self.root())
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .env("RUST_BACKTRACE", "1");
        clear_network_env(&mut cmd);
        cmd
    }

    /// Run to completion with both streams captured. So stderr is *not* a tty,
    /// and heph uses the CI line renderer.
    ///
    /// A heph that runs past [`RUN_DEADLINE`] is killed, and the test fails with
    /// the name of the command. Otherwise a hang would block the suite until
    /// CI's timeout.
    pub fn run(&self, dist: &Dist, args: &[&str]) -> Result<Output> {
        let child = self
            .cmd(dist, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawn heph {}", args.join(" ")))?;
        wait_output(child, RUN_DEADLINE).with_context(|| format!("heph {}", args.join(" ")))
    }
}

/// heph's plugin store (`$HOME/.heph/plugins/store`) keeps its trees read-only.
/// `TempDir`'s drop cannot remove those, and ignores the failure. Without this,
/// every workspace that loaded a plugin from the store would leave its `HOME`,
/// with the library copies, in `$TMPDIR`.
impl Drop for Workspace {
    fn drop(&mut self) {
        make_writable(self.home.path());
        make_writable(self.dir.path());
    }
}

/// Give the owner write access to every directory under `dir`, best effort.
pub fn make_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    // After a failure the drop that follows leaves the tree on disk. Nothing
    // here can prevent that.
    if mode & 0o700 != 0o700
        && std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700)).is_err()
    {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
}

/// How long one heph run may take before the suite kills it. It leaves enough
/// time for a release binary that builds a dependency on a shared CI runner.
pub const RUN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// `wait_with_output` with a time limit. After `timeout` it kills the child with
/// SIGKILL, and returns an error with what the child printed so far. The child's
/// supervisor then reaps whatever it ran.
pub fn wait_output(child: std::process::Child, timeout: std::time::Duration) -> Result<Output> {
    let pid = i32::try_from(child.id()).context("pid")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // The send fails only when the caller has already stopped waiting.
        drop(tx.send(child.wait_with_output()));
    });
    match rx.recv_timeout(timeout) {
        Ok(out) => out.context("wait for heph"),
        Err(_) => {
            // SAFETY: a plain syscall on integers; the waiter thread still
            // owns the child, so the pid cannot have been reaped and reused.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            let out = rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .map(|o| o.map(|o| describe(&o)).unwrap_or_default())
                .unwrap_or_default();
            anyhow::bail!("still running after {timeout:?}; killed\n{out}")
        }
    }
}

/// Render a captured run for an assertion message. It holds the whole output,
/// because people investigate these failures from CI logs.
pub fn describe(out: &Output) -> String {
    format!(
        "status: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    )
}

/// What `heph tool probe-native` reports of a library: the `requires` of its
/// manifest's `core.native`, and the component kinds its `create` returns.
#[derive(Debug, Clone)]
pub struct NativeProbe {
    pub requires: serde_json::Value,
    pub kinds: Vec<String>,
}

/// Ask the shipped `heph` what `lib` exports (`heph tool probe-native`).
/// `options` is the plugin's options as JSON, for a library whose `create`
/// needs one.
pub fn probe_native(lib: &Path, options: Option<&str>) -> Result<NativeProbe> {
    let dist = Dist::locate();
    let mut cmd = Command::new(dist.heph());
    cmd.args(["tool", "probe-native"]);
    if let Some(options) = options {
        cmd.args(["--options", options]);
    }
    let out = cmd
        .arg(lib)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .context("spawn heph tool probe-native")?;
    anyhow::ensure!(
        out.status.success(),
        "heph tool probe-native {}: {}",
        lib.display(),
        describe(&out)
    );
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parse the probe's JSON")?;
    let requires = v
        .get("requires")
        .context("the probe does not report what the library requires")?
        .clone();
    let kinds = v
        .get("kinds")
        .and_then(serde_json::Value::as_array)
        .context("the probe reports no kinds")?
        .iter()
        .map(|k| {
            k.as_str()
                .map(str::to_owned)
                .context("a kind is not a string")
        })
        .collect::<Result<_>>()?;
    Ok(NativeProbe { requires, kinds })
}

/// Write a `manifest: 1` plugin manifest (`plugin-*.json`) on the
/// `core.native` host, with `lib` as its `lib` asset. It has the shape that
/// `heph tool plugin pack` publishes, but the library is not compressed, because
/// that takes seconds.
///
/// `requires` and `entries` come from [`probe_native`]. The go library
/// (`plugin-go.<ext>`, whatever `name` it loads under) is probed with
/// `gotool: host`, because its `create` needs that option. Its kinds do not
/// depend on the option.
///
/// The asset is the library's file beside the manifest. A library from
/// elsewhere is hard-linked or copied there.
/// - `checksum: Some`: a relative `url` with that checksum. heph verifies the
///   bytes and copies them into its plugin store before it loads them.
///   [`sha256_file`] gives the right value; a wrong one tests the rejection.
/// - `checksum: None`: a `local` asset, used in place and not checked.
pub fn write_manifest(path: &Path, name: &str, lib: &Path, checksum: Option<&str>) -> Result<()> {
    let go = lib.file_name() == Some(format!("plugin-go.{DYLIB_EXT}").as_ref());
    let options = go.then_some(r#"{"gotool":"host"}"#);
    let probe = probe_native(lib, options)?;
    let kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
    write_manifest_declaring(path, name, lib, checksum, &probe.requires, &kinds)
}

/// [`write_manifest`], but the caller gives `requires` and the kinds of
/// `entries`. It is for a library that the probe refuses, or a manifest that
/// lists fewer kinds than its library has.
pub fn write_manifest_declaring(
    path: &Path,
    name: &str,
    lib: &Path,
    checksum: Option<&str>,
    requires: &serde_json::Value,
    kinds: &[&str],
) -> Result<()> {
    let file = place_beside(path, lib)?;
    let (os, arch) = host_os_arch();
    let variant = match checksum {
        Some(sum) => serde_json::json!({"os": os, "arch": arch, "url": file, "checksum": sum}),
        None => serde_json::json!({"os": os, "arch": arch, "local": file}),
    };
    let entries: serde_json::Map<String, serde_json::Value> = kinds
        .iter()
        .map(|k| ((*k).to_owned(), "lib".into()))
        .collect();
    write_manifest_json(
        path,
        &serde_json::json!({
            "manifest": 1,
            "name": name,
            "version": "e2e",
            "host": {"name": "core.native", "requires": requires},
            "entries": entries,
            "assets": {"lib": [variant]},
        }),
    )
}

/// Write `doc` to `path` as a plugin manifest.
pub fn write_manifest_json(path: &Path, doc: &serde_json::Value) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(doc).context("encode plugin manifest")?;
    std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

/// Put `lib` beside `manifest`, unless it is there already, and return its file
/// name. It is hard-linked, or copied when the link fails, e.g. across
/// filesystems.
pub fn place_beside(manifest: &Path, lib: &Path) -> Result<String> {
    let dir = manifest.parent().context("the manifest has no parent")?;
    let file = lib
        .file_name()
        .and_then(|f| f.to_str())
        .with_context(|| format!("{} has no UTF-8 file name", lib.display()))?
        .to_owned();
    let beside = dir.join(&file);
    if beside != lib && !beside.exists() {
        std::fs::hard_link(lib, &beside)
            .or_else(|_| std::fs::copy(lib, &beside).map(|_| ()))
            .with_context(|| format!("place {} beside {}", lib.display(), manifest.display()))?;
    }
    Ok(file)
}

/// `sha256:<hex>` of a file, in the spelling the manifest's `checksum` field
/// takes.
pub fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest as _, Sha256};

    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(&bytes))))
}

/// CSI 6n, the Device Status Report query: "where is the cursor?".
///
/// Nothing on the master end of a pty answers queries by itself. The inline
/// viewport sends this query to find its position, and **blocks until the
/// terminal replies**. So a harness that only reads deadlocks the child. Every
/// pty test must answer *every* query: one that is missed hangs the run forever.
pub const DSR_CURSOR: &[u8] = b"\x1b[6n";

/// The reply a real terminal would give: the cursor is at row 1, column 1. The
/// value only sets the position of the inline viewport.
pub const DSR_REPLY: &[u8] = b"\x1b[1;1R";

/// Count the cursor-position queries in `tail`, and leave in it only what could
/// be the start of another.
///
/// `tail` carries bytes from one pty read to the next, because a query can be
/// split between two chunks. This removes everything up to the end of the
/// **last** complete query, then keeps at most `DSR_CURSOR.len() - 1` trailing
/// bytes, so that the next read can complete a split query.
///
/// Clearing the whole tail after a match would lose a query when two arrive
/// close together, as the viewport rebuilds at resume and at teardown do. After
/// a chunk that ends in `…\x1b[6n…\x1b[6`, the three bytes that begin the second
/// query would be gone, and nobody would answer it. heph would then block forever
/// in `Terminal::with_options`. The test fails with `child did not exit within
/// 180s`, and the last bytes of the run are an unanswered `\x1b[6n`. That looks
/// like a hang of heph, but the fault is in the harness.
pub fn take_dsr_queries(tail: &mut Vec<u8>) -> usize {
    let mut queries = 0;
    let mut consumed = 0;
    while let Some(pos) = tail
        .get(consumed..)
        .and_then(|rest| rest.windows(DSR_CURSOR.len()).position(|w| w == DSR_CURSOR))
    {
        consumed += pos + DSR_CURSOR.len();
        queries += 1;
    }
    tail.drain(..consumed);
    // The rest holds no complete query, so keep only what may be the start of one.
    let straddle = DSR_CURSOR.len() - 1;
    if tail.len() > straddle {
        let excess = tail.len() - straddle;
        tail.drain(..excess);
    }
    queries
}

/// Send `sig` to `pid`.
pub fn signal(pid: i32, sig: i32) {
    // SAFETY: a plain syscall on integers.
    let rc = unsafe { libc::kill(pid, sig) };
    assert_eq!(
        rc,
        0,
        "kill({pid}, {sig}): {}",
        std::io::Error::last_os_error()
    );
}

/// Whether `pid` still exists (a zombie counts).
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The state letters of `ps` for `pid` (`T` is stopped, `Z` is a zombie), or an
/// empty string once the process is gone. `ps` works the same on Linux and
/// macOS, and macOS has no `/proc`.
pub fn proc_state(pid: i32) -> String {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps is a prerequisite of this suite");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Whether `pid` is stopped.
pub fn is_stopped(pid: i32) -> bool {
    proc_state(pid).starts_with('T')
}

/// Poll `cond` until it holds, or panic naming `what`.
pub fn wait_until(what: &str, timeout: std::time::Duration, mut cond: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !cond() {
        assert!(
            started.elapsed() < timeout,
            "timed out after {timeout:?} waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Remove every variable of GitHub Actions that `cmd` would inherit. On a CI runner they give the
/// gh plugin the real job's summary and token.
pub fn clear_actions_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let actions = key
            .to_str()
            .is_some_and(|k| k.starts_with("GITHUB_") || k.starts_with("RUNNER_"));
        if actions {
            cmd.env_remove(&key);
        }
    }
}

/// `off` keeps the CAs added to this machine away from targets.
const ADDED_CAS_ENV: &str = "HEPH_ADDED_CAS";

/// Makes `cmd` behave the same on every network. Removes each variable that names a CA file or a
/// proxy, for any tool, and sets [`ADDED_CAS_ENV`] to `off`. [`with_cas`] turns it on again.
pub fn clear_network_env(cmd: &mut Command) {
    for key in network_vars() {
        cmd.env_remove(key);
    }
    cmd.env(ADDED_CAS_ENV, "off");
}

/// [`clear_network_env`] for a command on a PTY.
pub fn clear_pty_network_env(cmd: &mut portable_pty::CommandBuilder) {
    for key in network_vars() {
        cmd.env_remove(key);
    }
    cmd.env(ADDED_CAS_ENV, "off");
}

/// The variables of this process that name a CA file or a proxy.
fn network_vars() -> impl Iterator<Item = std::ffi::OsString> {
    let names = std::env::vars_os().map(|(key, _)| key);
    names.filter(|key| {
        key.to_str().map(str::to_ascii_uppercase).is_some_and(|k| {
            let cas = ["CERT_FILE", "CA_BUNDLE", "CA_CERTS", "CAINFO", "_PROXY"];
            cas.iter().any(|part| k.contains(part))
        })
    })
}

/// Lets targets get the CAs of this machine, and those in the files that `vars` name for heph.
pub fn with_cas<'a>(cmd: &'a mut Command, vars: &[(&str, &Path)]) -> &'a mut Command {
    cmd.env_remove(ADDED_CAS_ENV).envs(vars.iter().copied())
}

/// The host's `go`, as an absolute path into its GOROOT, or `None` without one.
pub fn host_go() -> Option<PathBuf> {
    let out = Command::new("go").args(["env", "GOROOT"]).output().ok()?;
    let root = String::from_utf8(out.stdout).ok()?;
    let go = Path::new(root.trim()).join("bin/go");
    (out.status.success() && go.is_file()).then_some(go)
}

/// Every file under `dir`, recursively.
pub fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// The host's OS and architecture, as heph's manifest resolver and the published
/// artifacts spell them (`darwin`/`linux`, `amd64`/`arm64`).
pub fn host_os_arch() -> (&'static str, &'static str) {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    (os, arch)
}

#[cfg(test)]
mod dsr_tests {
    use super::{DSR_CURSOR, take_dsr_queries};

    /// A query can begin in the chunk that ends another one. Without the kept
    /// bytes it gets no answer, and heph hangs.
    #[test]
    fn a_query_straddling_a_boundary_after_another_is_still_answered() {
        let mut tail = b"\x1b[6nxx\x1b[6".to_vec();
        assert_eq!(take_dsr_queries(&mut tail), 1, "the complete query");
        tail.extend_from_slice(b"n");
        assert_eq!(
            take_dsr_queries(&mut tail),
            1,
            "the straddling query must be answered on the next read"
        );
    }

    /// The harness sends one reply per counted query.
    #[test]
    fn every_query_in_a_chunk_is_counted() {
        let mut tail = b"a\x1b[6nb\x1b[6nc".to_vec();
        assert_eq!(take_dsr_queries(&mut tail), 2);
    }

    /// A chunk with no query keeps only a possible prefix of one. Otherwise the
    /// tail would grow without limit during a large transfer.
    #[test]
    fn a_miss_keeps_only_the_straddle_overlap() {
        let mut tail = vec![b'x'; 100_000];
        assert_eq!(take_dsr_queries(&mut tail), 0);
        assert_eq!(tail.len(), DSR_CURSOR.len() - 1);
    }

    /// A query is never answered twice. An extra reply wakes nothing, and heph
    /// would take it for the answer to its next query.
    #[test]
    fn an_answered_query_is_not_seen_again() {
        let mut tail = b"\x1b[6n".to_vec();
        assert_eq!(take_dsr_queries(&mut tail), 1);
        tail.extend_from_slice(b"plain output");
        assert_eq!(take_dsr_queries(&mut tail), 0);
    }
}
