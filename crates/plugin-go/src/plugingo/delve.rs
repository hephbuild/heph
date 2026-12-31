//! The delve `test_debug`/`xtest_debug` run their test binary under.
//!
//! heph ships no delve. The go plugin's `dlv` option names a target whose
//! single output is the `dlv` executable, built in any way the workspace
//! chooses (a Go `tool` module, Nix, a devenv runner, …). The debug families run
//! it as `${src:<that target>}`. That declares the edge inline, so delve is
//! built when someone debugs, never by `test`, `test_run`, a listing or a
//! query.
//!
//! When the option is unset, the debug families are still listed and still
//! resolve, so their lens, `heph query` and `heph inspect file` all show them.
//! Only running one fails, with [`UNSET_MESSAGE`]. If `get` failed instead,
//! every file listing would drop the row, and the user would not learn that the
//! option exists.
//!
//! On darwin delve debugs through Xcode's `debugserver` at run time, which
//! [`DEBUGSERVER_LAUNCHER`] finds.

use anyhow::Context as _;

/// The OS a debug entrypoint runs delve on: the host this plugin was built
/// for, because an entrypoint runs on the caller's machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DebugHost {
    /// The configured delve is enough.
    Linux,
    /// delve needs Apple's signed `debugserver`, a host tool that heph does
    /// not pin. [`DEBUGSERVER_LAUNCHER`] finds it.
    MacOs,
}

impl DebugHost {
    /// The host this plugin was built for.
    pub(crate) const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Linux
    };

    /// The words that start delve on this host, before delve's own argv:
    /// none on Linux, [`DEBUGSERVER_LAUNCHER`] under `/bin/sh` on macOS.
    pub(crate) fn launcher(self) -> &'static [&'static str] {
        match self {
            Self::Linux => &[],
            Self::MacOs => &["/bin/sh", "-c", DEBUGSERVER_LAUNCHER, "sh"],
        }
    }
}

/// On macOS, runs its arguments (delve's argv) with `DELVE_DEBUGSERVER_PATH`
/// set to the host's Apple `debugserver`, resolved when the entrypoint runs.
///
/// Only Apple's signed `debugserver` may attach to a process. delve looks for
/// one under `xcode-select -p`, which reads `DEVELOPER_DIR`. A devenv (nix)
/// shell sets that to its Apple SDK, so delve falls back to nix's
/// `lldb-server`, which crashes ("trace/BPT trap").
///
/// An entrypoint's `env` can set a variable but not remove one, so the launcher
/// asks `xcode-select` with `DEVELOPER_DIR` removed (the selected Xcode or
/// Command Line Tools). Then it tries the Command Line Tools' fixed path, and
/// gives delve the first `debugserver` it finds. delve and the test binary
/// still see `DEVELOPER_DIR` unchanged.
///
/// A `DELVE_DEBUGSERVER_PATH` that the caller set wins, as it does in delve.
/// With no `debugserver`, the run fails with a message that says how to install
/// one, before delve can fall back to `lldb-server`.
///
/// POSIX sh, absolute paths only, no `${`: the engine reads `${…}` in a
/// deferrable field as a reference.
pub(crate) const DEBUGSERVER_LAUNCHER: &str = r#"if [ -z "$DELVE_DEBUGSERVER_PATH" ]; then
  l=LLDB.framework/Versions/A/Resources/debugserver
  s=$(unset DEVELOPER_DIR; /usr/bin/xcode-select -p 2>/dev/null) || s=
  for d in "$s" /Library/Developer/CommandLineTools; do
    [ -n "$d" ] || continue
    for p in "$d/../SharedFrameworks/$l" "$d/Library/PrivateFrameworks/$l"; do
      if [ -x "$p" ]; then
        DELVE_DEBUGSERVER_PATH=$p
        export DELVE_DEBUGSERVER_PATH
        break 2
      fi
    done
  done
  if [ -z "$DELVE_DEBUGSERVER_PATH" ]; then
    echo 'heph: delve needs the debugserver from Xcode on macOS, and none was found: install the Xcode Command Line Tools (`xcode-select --install`)' >&2
    exit 1
  fi
fi
exec "$@""#;

/// The go plugin's option naming the delve target.
pub(crate) const DLV_OPTION: &str = "dlv";

/// Read the go plugin's `dlv` option from the config-yaml `options:` map: the
/// address of a target whose single output is the `dlv` executable, as
/// [`check_dlv_addr`] normalizes it. Absent and empty both mean unset.
pub(crate) fn read_dlv_option(
    options: &hplugin::config::Options,
) -> anyhow::Result<Option<String>> {
    hplugin::config::decode_opt::<String>(options, "go", DLV_OPTION)?
        .filter(|raw| !raw.is_empty())
        .map(|raw| check_dlv_addr(&raw))
        .transpose()
}

/// `raw` as the absolute target address the debug families name in
/// `${src:…}`, or an error saying what the option takes. This runs at config
/// load, so a typo fails there and not at the first debug run.
pub(crate) fn check_dlv_addr(raw: &str) -> anyhow::Result<String> {
    let addr = hmodel::htaddr::parse_addr(raw).with_context(|| {
        format!(
            "go plugin: `{DLV_OPTION}` must be the absolute address of a target whose single \
             output is the dlv executable, like \"//tools:dlv\"; got {raw:?}"
        )
    })?;
    Ok(addr.format())
}

/// What running a debug family prints when the `dlv` option is unset, before
/// it exits 1. The command gets it in [`UNSET_MESSAGE_VAR`], so no shell has to
/// quote it. It must not hold `${`, which the engine would read as a reference.
pub(crate) const UNSET_MESSAGE: &str = "heph: debugging a Go test needs delve, and the go \
plugin's `dlv` option is not set.
Set it to a target whose single output is the dlv executable, built however you like \
(a Go `tool` module, Nix, a devenv runner, ...), e.g. in .hephconfig:

  plugins:
    - path: ~/.heph/plugins/go/plugin-go.json
      options:
        dlv: \"//tools:dlv\"";

/// The environment variable [`UNSET_MESSAGE`] travels in.
pub(crate) const UNSET_MESSAGE_VAR: &str = "HEPH_GO_DLV_UNSET";

/// The command a debug family runs with the `dlv` option unset: print
/// [`UNSET_MESSAGE_VAR`] to stderr and exit 1. It is POSIX sh, so the same text
/// serves as the bash driver's one line and as `/bin/sh -c`'s script under
/// exec.
pub(crate) const UNSET_SCRIPT: &str = r#"printf '%s\n' "$HEPH_GO_DLV_UNSET" >&2; exit 1"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(pairs: &[(&str, &str)]) -> hplugin::config::Options {
        let mut o = hplugin::config::Options::new();
        for (k, v) in pairs {
            o.insert(
                (*k).to_string(),
                serde_yaml::Value::String((*v).to_string()),
            );
        }
        o
    }

    /// Absent and empty both leave delve unset, so the option can be blanked
    /// rather than deleted.
    #[test]
    fn an_absent_or_empty_dlv_option_is_unset() {
        assert_eq!(read_dlv_option(&opts(&[])).expect("decode"), None);
        assert_eq!(
            read_dlv_option(&opts(&[("dlv", "")])).expect("decode"),
            None
        );
    }

    /// A target address is taken, normalized to the form `${src:…}` names.
    #[test]
    fn a_dlv_address_is_read() {
        for (raw, want) in [
            ("//tools:dlv", "//tools:dlv"),
            (
                "//tools/dlv/@heph/go/thirdparty/github.com/go-delve/delve@v1.27.2/cmd/dlv:build",
                "//tools/dlv/@heph/go/thirdparty/github.com/go-delve/delve@v1.27.2/cmd/dlv:build",
            ),
            ("//tools:dlv@v=host", "//tools:dlv@v=host"),
        ] {
            assert_eq!(
                read_dlv_option(&opts(&[("gotool", "host"), ("dlv", raw)]))
                    .expect("decode")
                    .as_deref(),
                Some(want),
                "{raw}"
            );
        }
    }

    /// Anything that is not an absolute address is refused at config load,
    /// naming the option and the shape it takes.
    #[test]
    fn an_invalid_dlv_address_is_refused() {
        for raw in [
            "dlv",
            "tools:dlv",
            ":dlv",
            "./tools:dlv",
            "//tools",
            "${src://a:b}",
        ] {
            let err = read_dlv_option(&opts(&[("dlv", raw)]))
                .expect_err(raw)
                .to_string();
            assert!(err.contains("`dlv`"), "{raw}: {err}");
            assert!(err.contains("//tools:dlv"), "{raw}: {err}");
        }
        // A non-string value is a decode error, not an unset option.
        let mut o = hplugin::config::Options::new();
        o.insert("dlv".to_string(), serde_yaml::Value::Bool(true));
        assert!(read_dlv_option(&o).is_err());
    }

    /// The message names the option and shows a config that sets it, and
    /// holds nothing the engine would read as a reference.
    #[test]
    fn the_unset_message_shows_how_to_set_the_option() {
        assert!(UNSET_MESSAGE.contains("`dlv` option"), "{UNSET_MESSAGE}");
        assert!(UNSET_MESSAGE.contains("dlv: \"//tools:dlv\""));
        assert!(UNSET_MESSAGE.contains("options:"));
        for text in [UNSET_MESSAGE, UNSET_SCRIPT] {
            assert!(!text.contains("${"), "{text}");
        }
        assert!(UNSET_SCRIPT.contains(UNSET_MESSAGE_VAR));
    }

    /// The script prints the message to stderr, nothing to stdout, and exits 1,
    /// whatever caller args follow it.
    #[test]
    fn the_unset_script_fails_with_the_message() {
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", UNSET_SCRIPT, "-test.v", "x"])
            .env(UNSET_MESSAGE_VAR, UNSET_MESSAGE)
            .output()
            .expect("run /bin/sh");
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            format!("{UNSET_MESSAGE}\n")
        );
    }

    /// A nix shell's `DEVELOPER_DIR`: an Apple SDK with no `debugserver`.
    const NIX_SDK: &str = "/nix/store/0000-apple-sdk-14.4";

    /// Runs [`DEBUGSERVER_LAUNCHER`] over a command that prints what delve
    /// would see, `<DELVE_DEBUGSERVER_PATH>|<DEVELOPER_DIR>`, under a nix
    /// `DEVELOPER_DIR` and `debugserver_path` as the caller's
    /// `DELVE_DEBUGSERVER_PATH`.
    fn launch(debugserver_path: Option<&str>) -> std::process::Output {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", DEBUGSERVER_LAUNCHER, "sh", "/bin/sh", "-c"])
            .arg(r#"printf '%s|%s' "$DELVE_DEBUGSERVER_PATH" "$DEVELOPER_DIR""#)
            .env("DEVELOPER_DIR", NIX_SDK)
            .env_remove("DELVE_DEBUGSERVER_PATH");
        if let Some(path) = debugserver_path {
            cmd.env("DELVE_DEBUGSERVER_PATH", path);
        }
        cmd.output().expect("run /bin/sh")
    }

    const INSTALL_HINT: &str = "install the Xcode Command Line Tools (`xcode-select --install`)";

    /// A `DELVE_DEBUGSERVER_PATH` the caller set wins, as it does in delve,
    /// and `DEVELOPER_DIR` reaches delve unchanged.
    #[test]
    fn launcher_keeps_the_callers_debugserver() {
        let out = launch(Some("/opt/debugserver"));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("/opt/debugserver|{NIX_SDK}")
        );
    }

    /// With no Xcode and no Command Line Tools (every Linux host), the run
    /// fails with the install hint before delve starts. Otherwise delve falls
    /// back to an `lldb-server` that cannot attach.
    #[cfg(target_os = "linux")]
    #[test]
    fn launcher_without_a_debugserver_fails_with_the_install_hint() {
        let out = launch(None);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty(), "delve ran: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(INSTALL_HINT), "{stderr}");
    }

    /// Under a nix `DEVELOPER_DIR`, the launcher hands delve the host's
    /// `debugserver` from the selected Xcode or Command Line Tools, and
    /// leaves `DEVELOPER_DIR` as it was. A Mac with neither gets the hint.
    #[cfg(target_os = "macos")]
    #[test]
    fn launcher_finds_the_host_debugserver_past_a_nix_developer_dir() {
        let selected = std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .env_remove("DEVELOPER_DIR")
            .output()
            .expect("run xcode-select");
        let clt = std::path::Path::new(
            "/Library/Developer/CommandLineTools/Library/PrivateFrameworks/\
             LLDB.framework/Versions/A/Resources/debugserver",
        );
        let out = launch(None);
        if !selected.status.success() && !clt.exists() {
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(INSTALL_HINT), "{stderr}");
            return;
        }
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (path, developer_dir) = stdout.split_once('|').expect("two fields");
        assert_eq!(developer_dir, NIX_SDK);
        assert!(path.ends_with("/debugserver"), "{path}");
        assert!(!path.starts_with(NIX_SDK), "{path}");
        assert!(std::path::Path::new(path).is_file(), "{path}");
    }
}
