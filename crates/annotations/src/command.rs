//! A row's `command`: the literal argv the editor runs, the indices of the
//! elements holding the editor's `{port}`, and the argv shell-quoted for
//! people (D24). Always `heph run [--force] [--env K=V]… <addr> [-- args]`
//! (I4): no other command is ever built from an annotation.

use crate::template::Rendered;

/// The argv a click runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// Always an array of strings.
    pub argv: Vec<String>,
    /// Indices of the `argv` elements holding a `{port}` token: the editor
    /// replaces `{port}` in exactly these and nowhere else. `[]` when none.
    pub port_slots: Vec<usize>,
}

impl Command {
    /// `heph run [--force] [--raw] [--env K=V]… <addr> [-- args]`. `env` is
    /// emitted in the order given (the caller passes it sorted), each as the
    /// two elements `--env`, `K=V`; an env value holding `{port}` makes its
    /// `K=V` element a slot. `--` is added only when there are args. `raw` is
    /// a stdio debug session's: heph's stdout must carry only the tool's bytes
    /// (I9).
    pub fn heph_run<'a>(
        addr: &str,
        force: bool,
        raw: bool,
        env: impl IntoIterator<Item = (&'a str, &'a Rendered)>,
        args: &[Rendered],
    ) -> Self {
        let mut argv = vec!["heph".to_string(), "run".to_string()];
        let mut port_slots = Vec::new();
        if force {
            argv.push("--force".to_string());
        }
        if raw {
            argv.push("--raw".to_string());
        }
        for (k, v) in env {
            argv.push("--env".to_string());
            if v.port_slot {
                port_slots.push(argv.len());
            }
            argv.push(format!("{k}={}", v.text));
        }
        argv.push(addr.to_string());
        if !args.is_empty() {
            argv.push("--".to_string());
            for a in args {
                if a.port_slot {
                    port_slots.push(argv.len());
                }
                argv.push(a.text.clone());
            }
        }
        Self { argv, port_slots }
    }

    /// `argv` shell-quoted into one string, for people and logs. The editor
    /// never parses it.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for (i, a) in self.argv.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&shell_quote(a));
        }
        out
    }
}

/// `s` as one POSIX shell word: bare when it holds only characters no shell
/// treats specially, single-quoted otherwise (`'` written `'\''`).
pub fn shell_quote(s: &str) -> String {
    let bare = !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | '/' | ':' | ',' | '+' | '=' | '@' | '%')
        });
    if bare {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str(r"'\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str, port_slot: bool) -> Rendered {
        Rendered {
            text: text.to_string(),
            port_slot,
        }
    }

    #[test]
    fn heph_run_shape_and_slots() {
        let port = r("NODE_OPTIONS_PORT={port}", true);
        let plain = r("1", false);
        let cmd = Command::heph_run(
            "//go/payments:test_debug",
            false,
            false,
            [("A", &plain), ("P", &port)],
            &[
                r("--listen=127.0.0.1:{port}", true),
                r("--", false),
                r("{port}", false),
            ],
        );
        assert_eq!(
            cmd.argv,
            vec![
                "heph",
                "run",
                "--env",
                "A=1",
                "--env",
                "P=NODE_OPTIONS_PORT={port}",
                "//go/payments:test_debug",
                "--",
                "--listen=127.0.0.1:{port}",
                "--",
                "{port}",
            ]
        );
        assert_eq!(cmd.port_slots, vec![5, 8]);
        assert!(cmd.text().contains("'--listen=127.0.0.1:{port}'"));
    }

    #[test]
    fn force_and_no_args() {
        let cmd = Command::heph_run("//p:test", true, false, [], &[]);
        assert_eq!(cmd.argv, vec!["heph", "run", "--force", "//p:test"]);
        assert!(cmd.port_slots.is_empty());
        assert_eq!(cmd.text(), "heph run --force //p:test");
    }

    /// A stdio debug session's command carries `--raw`, before the address.
    #[test]
    fn raw_before_the_address() {
        let one = r("1", false);
        let cmd = Command::heph_run("//p:dap", false, true, [("A", &one)], &[]);
        assert_eq!(
            cmd.argv,
            vec!["heph", "run", "--raw", "--env", "A=1", "//p:dap"]
        );
    }

    #[test]
    fn command_text_splits_back_exactly() {
        let args: Vec<Rendered> = [
            "has space",
            "it's",
            "$HOME",
            "{port}",
            "\"q\"",
            "",
            "été ☃",
            "a\\b",
            "-test.run",
            "^(?:A|B)$",
            "*",
            "~x",
            "#c",
            "a\nb",
        ]
        .iter()
        .map(|s| r(s, false))
        .collect();
        let cmd = Command::heph_run("//p:t", false, false, [], &args);
        let split = shlex::split(&cmd.text()).expect("splits");
        assert_eq!(split, cmd.argv);
    }
}
