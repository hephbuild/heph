//! The desktop notification that goes with the first bell of an approval
//! request. It is an escape sequence that the terminal turns into a
//! notification.
//!
//! No such sequence is a standard, so heph picks the terminal's dialect from
//! the environment the terminal sets:
//!
//! | Terminal | Sequence |
//! | --- | --- |
//! | kitty (`KITTY_WINDOW_ID`, `TERM=xterm-kitty`) | OSC 99 |
//! | Ghostty, WezTerm (`TERM_PROGRAM`, `TERM=xterm-ghostty`) | OSC 777 `notify` (title and body) |
//! | anything else: iTerm2, VS Code (with an OSC notifier extension), Windows Terminal | OSC 9 |
//!
//! A terminal that knows none of them ignores the sequence, as it does any
//! OSC it does not implement.
//!
//! Inside tmux (`TMUX`) the sequence is wrapped in tmux's passthrough. It
//! reaches the outer terminal when tmux has `allow-passthrough on`; otherwise
//! tmux drops it. `TERM_PROGRAM` names tmux there, so the dialect is OSC 9
//! unless the session still has kitty's variable.
//!
//! The text holds a target address, which comes from a BUILD file, so it is
//! cleaned:
//!
//! - Every control character is removed. An ESC or BEL would end the sequence,
//!   and the terminal would run the rest as commands.
//! - `;` is removed: it separates the fields of OSC 99 and 777.
//! - The length is capped at [`MAX_CHARS`].
//!
//! The text always starts with `heph:`. Windows Terminal and ConEmu would read
//! a text that starts with digits and a `;` as an `OSC 9;4` progress report.

use std::ffi::OsStr;

use crate::tui::approval::ApprovalAlert;

/// The longest message, in characters, after the `heph:` prefix.
pub(crate) const MAX_CHARS: usize = 200;

/// The string terminator (ST) that ends every sequence. A BEL would end them
/// too, but it rings in a terminal that does not parse the sequence.
const ST: &str = "\x1b\\";

/// The notification dialect of a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dialect {
    /// `OSC 9 ; <text> ST`, from iTerm2.
    Osc9,
    /// `OSC 777 ; notify ; <title> ; <body> ST`, from urxvt. Ghostty and
    /// WezTerm show it.
    Osc777,
    /// `OSC 99 ; ; <text> ST`, from kitty.
    Osc99,
}

/// How this process's terminal is told about a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Notify {
    dialect: Dialect,
    /// Wrap the sequence in tmux's passthrough.
    tmux: bool,
}

impl Notify {
    /// The terminal's dialect, read from `var` (the process environment in
    /// the backend). An empty variable counts as unset.
    pub(crate) fn from_env<V: AsRef<OsStr>>(var: impl Fn(&str) -> Option<V>) -> Self {
        let get = |k: &str| var(k).filter(|v| !v.as_ref().is_empty());
        let is = |k: &str, want: &[&str]| {
            get(k).is_some_and(|v| want.iter().any(|w| v.as_ref() == OsStr::new(w)))
        };
        let dialect = if get("KITTY_WINDOW_ID").is_some() || is("TERM", &["xterm-kitty"]) {
            Dialect::Osc99
        } else if is("TERM_PROGRAM", &["ghostty", "WezTerm"]) || is("TERM", &["xterm-ghostty"]) {
            Dialect::Osc777
        } else {
            Dialect::Osc9
        };
        Self {
            dialect,
            tmux: get("TMUX").is_some(),
        }
    }

    /// The bytes that post `alert` as a notification.
    pub(crate) fn sequence(&self, alert: &ApprovalAlert) -> Vec<u8> {
        let text = message(alert);
        let seq = match self.dialect {
            Dialect::Osc9 => format!("\x1b]9;heph: {text}{ST}"),
            Dialect::Osc777 => format!("\x1b]777;notify;heph;{text}{ST}"),
            Dialect::Osc99 => format!("\x1b]99;;heph: {text}{ST}"),
        };
        if self.tmux {
            // tmux passes a DCS `tmux;` payload through with each ESC
            // doubled.
            format!("\x1bPtmux;{}{ST}", seq.replace('\x1b', "\x1b\x1b")).into_bytes()
        } else {
            seq.into_bytes()
        }
    }
}

/// `approval required: <addr>`, with the number of pending requests when
/// there are several. The result is one line of at most [`MAX_CHARS`], with
/// no control character and no `;`.
fn message(alert: &ApprovalAlert) -> String {
    let mut text = format!("approval required: {}", alert.addr);
    if alert.pending > 1 {
        text.push_str(&format!(" · {} pending", alert.pending));
    }
    crate::tui::text::clean_inline(&text)
        .chars()
        .filter(|&c| c != ';')
        .take(MAX_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(addr: &str, pending: usize) -> ApprovalAlert {
        ApprovalAlert {
            addr: addr.to_owned(),
            pending,
        }
    }

    /// A process environment, by name and value.
    type Env<'a> = &'a [(&'a str, &'a str)];

    fn notify(env: Env<'_>) -> Notify {
        Notify::from_env(|k| env.iter().find(|(n, _)| *n == k).map(|(_, v)| *v))
    }

    #[test]
    fn dialect_from_the_environment() {
        use Dialect::{Osc9, Osc99, Osc777};
        let cases: &[(&str, Env<'_>, Dialect, bool)] = &[
            ("nothing set", &[], Osc9, false),
            ("iTerm2", &[("TERM_PROGRAM", "iTerm.app")], Osc9, false),
            ("VS Code", &[("TERM_PROGRAM", "vscode")], Osc9, false),
            (
                "Apple Terminal",
                &[("TERM_PROGRAM", "Apple_Terminal")],
                Osc9,
                false,
            ),
            ("kitty", &[("KITTY_WINDOW_ID", "1")], Osc99, false),
            ("kitty's TERM", &[("TERM", "xterm-kitty")], Osc99, false),
            ("Ghostty", &[("TERM_PROGRAM", "ghostty")], Osc777, false),
            (
                "Ghostty's TERM",
                &[("TERM", "xterm-ghostty")],
                Osc777,
                false,
            ),
            ("WezTerm", &[("TERM_PROGRAM", "WezTerm")], Osc777, false),
            // Exact names only.
            ("a near miss", &[("TERM_PROGRAM", "ghostty2")], Osc9, false),
            (
                "empty is unset",
                &[("KITTY_WINDOW_ID", ""), ("TMUX", "")],
                Osc9,
                false,
            ),
            (
                "tmux",
                &[
                    ("TERM_PROGRAM", "tmux"),
                    ("TMUX", "/tmp/tmux-1/default,1,0"),
                ],
                Osc9,
                true,
            ),
            (
                "kitty around tmux",
                &[("KITTY_WINDOW_ID", "3"), ("TMUX", "/tmp/t,1,0")],
                Osc99,
                true,
            ),
        ];
        for (name, env, dialect, tmux) in cases {
            assert_eq!(
                notify(env),
                Notify {
                    dialect: *dialect,
                    tmux: *tmux
                },
                "{name}"
            );
        }
    }

    #[test]
    fn sequence_per_dialect() {
        let one = alert("//pkg:deploy", 1);
        let three = alert("//pkg:deploy", 3);
        let cases: &[(&str, Env<'_>, &ApprovalAlert, &str)] = &[
            (
                "OSC 9",
                &[],
                &one,
                "\x1b]9;heph: approval required: //pkg:deploy\x1b\\",
            ),
            (
                "OSC 9, several pending",
                &[],
                &three,
                "\x1b]9;heph: approval required: //pkg:deploy · 3 pending\x1b\\",
            ),
            (
                "OSC 777",
                &[("TERM_PROGRAM", "ghostty")],
                &one,
                "\x1b]777;notify;heph;approval required: //pkg:deploy\x1b\\",
            ),
            (
                "OSC 99",
                &[("KITTY_WINDOW_ID", "1")],
                &one,
                "\x1b]99;;heph: approval required: //pkg:deploy\x1b\\",
            ),
            (
                "tmux doubles every ESC",
                &[("TMUX", "/tmp/t,1,0")],
                &one,
                "\x1bPtmux;\x1b\x1b]9;heph: approval required: //pkg:deploy\x1b\x1b\\\x1b\\",
            ),
        ];
        for (name, env, alert, want) in cases {
            let got = notify(env).sequence(alert);
            assert_eq!(String::from_utf8_lossy(&got), *want, "{name}");
        }
    }

    /// The address comes from a BUILD file. In every dialect, nothing in it
    /// ends the sequence early or reaches the terminal as a control.
    #[test]
    fn hostile_addresses_stay_text() {
        let long = format!("//pkg:{}", "a".repeat(1_000));
        let cases: &[(&str, &str, &str)] = &[
            ("an OSC of its own", "//p:x\x1b]0;pwned\x07", "//p:x"),
            ("a 7-bit ST", "//p:x\x1b\\tail", "//p:xtail"),
            // The 8-bit OSC opens a string that runs to the end.
            ("an 8-bit ST and OSC", "//p:x\u{9c}y\u{9d}0;z", "//p:xy"),
            ("a BEL", "//p:x\x07y", "//p:xy"),
            ("a CSI", "//p:x\x1b[2Jy", "//p:xy"),
            ("DEL", "//p:x\x7fy", "//p:xy"),
            ("a newline and a tab", "//p:x\ny\tz", "//p:x y z"),
            ("a field separator", "//p:a;b", "//p:ab"),
            ("a bidi override", "//p:x\u{202e}y", "//p:xy"),
            ("non-ASCII, kept", "//pkg:café", "//pkg:café"),
        ];
        for (name, addr, want) in cases {
            for env in [
                &[][..],
                &[("TERM_PROGRAM", "WezTerm")][..],
                &[("KITTY_WINDOW_ID", "1")][..],
            ] {
                let seq = String::from_utf8(notify(env).sequence(&alert(addr, 1))).expect("utf-8");
                assert!(
                    seq.ends_with(&format!("approval required: {want}{ST}")),
                    "{name} {env:?}: {seq:?}"
                );
                let body = seq.trim_end_matches(ST);
                let controls = body.chars().filter(|&c| c.is_control()).count();
                assert_eq!(controls, 1, "{name} {env:?}: only the opening ESC: {seq:?}");
            }
        }
        let seq = String::from_utf8(notify(&[]).sequence(&alert(&long, 2))).expect("utf-8");
        let text = seq
            .strip_prefix("\x1b]9;heph: ")
            .and_then(|s| s.strip_suffix(ST))
            .expect("framed");
        assert_eq!(text.chars().count(), MAX_CHARS, "capped: {text}");
    }
}
