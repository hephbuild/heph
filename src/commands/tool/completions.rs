use std::ffi::OsString;
use std::io::{self, Write};

use anyhow::Context;
use clap_complete::env::{Bash, Elvish, EnvCompleter, Fish, Powershell, Shells};

#[derive(clap::Args)]
pub struct Args {
    /// Shell to emit the completion-registration script for
    #[arg(value_enum)]
    pub shell: Shell,
}

/// Shells supported by the dynamic completion engine.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Elvish,
    Powershell,
}

/// The shells `COMPLETE=<shell> heph` answers for: clap's own, with zsh
/// replaced by [`Zsh`].
pub const SHELLS: Shells<'static> = Shells(&[&Bash, &Elvish, &Fish, &Powershell, &Zsh]);

/// clap's zsh completer with one change to its registration script: a
/// candidate ending in `:` is inserted with no space after it.
///
/// Package completion offers `//pkg:`, `./sub:` and `../sib:`, each of which
/// the user goes on to complete with a target name. clap's script leaves the
/// word open only after a candidate ending in `/`. With that script, zsh closes
/// the word after the `:` and the next `<TAB>` starts a new argument. Bash
/// needs no change (its script already sets `nospace` after `=`, `/` and `:`),
/// and neither does fish (it adds no space after a `:`).
///
/// Answering a completion request is clap's: [`EnvCompleter::write_complete`]
/// delegates, so the escaping the script undoes is the one clap writes.
#[derive(Debug, Clone, Copy)]
pub struct Zsh;

impl EnvCompleter for Zsh {
    fn name(&self) -> &'static str {
        clap_complete::env::Zsh.name()
    }

    fn is(&self, name: &str) -> bool {
        clap_complete::env::Zsh.is(name)
    }

    fn write_registration(
        &self,
        var: &str,
        name: &str,
        bin: &str,
        completer: &str,
        buf: &mut dyn Write,
    ) -> io::Result<()> {
        let escaped_name = name.replace('-', "_");
        let bin = shlex::try_quote(bin).unwrap_or(std::borrow::Cow::Borrowed(bin));
        let completer =
            shlex::try_quote(completer).unwrap_or(std::borrow::Cow::Borrowed(completer));

        // clap_complete 4.6's zsh script, plus the `open` group. Each line the
        // completer prints is `value[:help]`, with `\` and `:` escaped inside
        // the value, so the value is the longest run of escaped pairs and
        // plain characters before the first bare `:`.
        let script = r#"#compdef BIN
function _clap_dynamic_completer_NAME() {
    local _CLAP_COMPLETE_INDEX=$(expr $CURRENT - 1)
    local _CLAP_IFS=$'\n'

    local completions=("${(@f)$( \
        _CLAP_IFS="$_CLAP_IFS" \
        _CLAP_COMPLETE_INDEX="$_CLAP_COMPLETE_INDEX" \
        VAR="zsh" \
        COMPLETER -- "${words[@]}" 2>/dev/null \
    )}")

    if [[ -n $completions ]]; then
        setopt localoptions extendedglob
        local -a dirs=()
        local -a open=()
        local -a other=()
        local completion value
        for completion in $completions; do
            value=${(M)completion##(\\?|[^\\:])#}
            if [[ "$value" == */ ]]; then
                dirs+=("${value%/}${completion#"$value"}")
            elif [[ "$value" == *: ]]; then
                open+=("$completion")
            else
                other+=("$completion")
            fi
        done
        [[ -n $dirs ]] && _describe -V 'values' dirs -S '/' -r '/'
        [[ -n $open ]] && _describe -V 'values' open -S ''
        [[ -n $other ]] && _describe -V 'values' other
    fi
}

compdef _clap_dynamic_completer_NAME BIN"#
            .replace("NAME", &escaped_name)
            .replace("COMPLETER", &completer)
            .replace("BIN", &bin)
            .replace("VAR", var);

        writeln!(buf, "{script}")
    }

    fn write_complete(
        &self,
        cmd: &mut clap::Command,
        args: Vec<OsString>,
        current_dir: Option<&std::path::Path>,
        buf: &mut dyn Write,
    ) -> io::Result<()> {
        clap_complete::env::Zsh.write_complete(cmd, args, current_dir, buf)
    }
}

/// Print the registration snippet that wires up dynamic completion for the
/// chosen shell. The script drives completion back through this binary via the
/// `COMPLETE` env var, so target addresses are resolved live (see
/// [`crate::commands::completion`]).
///
/// Install by sourcing it, e.g. for zsh: `source <(heph tool completions zsh)`
/// in `~/.zshrc`.
pub fn execute(args: &Args) -> anyhow::Result<()> {
    let completer: &dyn EnvCompleter = match args.shell {
        Shell::Bash => &Bash,
        Shell::Zsh => &Zsh,
        Shell::Fish => &Fish,
        Shell::Elvish => &Elvish,
        Shell::Powershell => &Powershell,
    };

    let stdout = io::stdout();
    let mut lock = stdout.lock();
    completer
        .write_registration("COMPLETE", "heph", "heph", "heph", &mut lock)
        .context("write completion registration")?;
    lock.flush().context("flush stdout")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// Run the zsh registration against a completer that prints `lines`
    /// (already in clap's escaped `value[:help]` form), with `_describe`
    /// stubbed to print each group it is handed: its candidates, then the
    /// options it passes to `compadd`.
    fn describe_calls(lines: &str) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("candidates");
        std::fs::write(&out, lines).expect("write candidates");
        let completer = dir.path().join("completer");
        std::fs::write(&completer, format!("#!/bin/sh\ncat '{}'\n", out.display()))
            .expect("write completer");
        std::fs::set_permissions(&completer, std::fs::Permissions::from_mode(0o755))
            .expect("chmod completer");

        let mut script = Vec::new();
        Zsh.write_registration(
            "COMPLETE",
            "heph",
            "heph",
            completer.to_str().expect("utf-8 path"),
            &mut script,
        )
        .expect("registration");
        let registration = dir.path().join("registration.zsh");
        std::fs::write(&registration, script).expect("write registration");

        let driver = format!(
            r#"compdef() {{ : }}
_describe() {{ local arr=$3; shift 3; print -r -- "${{(j:|:)${{(P)arr}}}} => ${{(qq)@}}" }}
source '{}'
words=(heph run //)
CURRENT=3
_clap_dynamic_completer_heph"#,
            registration.display()
        );
        let output = std::process::Command::new("zsh")
            .args(["-f", "-c", &driver])
            .output()
            .expect("running zsh (devenv puts it on PATH)");
        assert!(
            output.status.success(),
            "zsh failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf-8 output")
    }

    /// A package candidate (`//pkg:`) is added with an empty suffix, so the
    /// word stays open for the target name; a directory keeps clap's `/`
    /// handling, and everything else, a value with a `:` inside or a help
    /// text included, keeps the default space.
    #[test]
    fn zsh_adds_no_space_after_a_trailing_colon() {
        let got = describe_calls(
            "//foo\\:\n\
             ./sub\\:\n\
             //foo\\:bar\n\
             run:Run targets\n\
             a\\\\:help ending in a colon\\:\n\
             src/\n",
        );
        assert_eq!(
            got,
            "src => '-S' '/' '-r' '/'\n\
             //foo\\:|./sub\\: => '-S' ''\n\
             //foo\\:bar|run:Run targets|a\\\\:help ending in a colon\\: => \n"
        );
    }
}
