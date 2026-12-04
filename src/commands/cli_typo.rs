//! A mistyped subcommand's suggestion (error-reporting D4, CLI-10).
//!
//! clap ranks every name a subcommand answers to, its aliases included, so
//! `heph rnu` and even `heph frobnicate` were told "a similar subcommand
//! exists: 'r'". The suggestion is recomputed with the near-miss helper over
//! the level's visible subcommand names only.

use clap::error::{ContextKind, ContextValue, ErrorKind};

/// `err` with its subcommand suggestion recomputed, when it refuses an
/// unknown subcommand: the nearest visible subcommand *names* of the level
/// the word was typed at, never an alias, and none at all when nothing is
/// near ([`hcore::suggest`]). Any other error comes back as it was; the
/// kind, and so the exit code (2), never changes.
///
/// The level is clap's own answer, not a re-reading of `argv`: a partial
/// parse of `argv` (`ignore_errors`) records every subcommand clap
/// dispatched before the refused word, and the level is the last of them. A
/// flag value that happens to spell a subcommand name is a value to clap,
/// so it is one here too. When the partial parse yields no matches, the
/// level is unknown and the error carries no suggestion.
pub fn with_subcommand_suggestion(
    mut err: clap::Error,
    cmd: &clap::Command,
    argv: impl IntoIterator<Item = std::ffi::OsString>,
) -> clap::Error {
    if err.kind() != ErrorKind::InvalidSubcommand {
        return err;
    }
    let Some(ContextValue::String(invalid)) = err.get(ContextKind::InvalidSubcommand) else {
        return err;
    };
    let invalid = invalid.clone();
    let names = refused_at(cmd, argv).map_or_else(Vec::new, |level| {
        hcore::suggest::suggest(
            &invalid,
            level
                .get_subcommands()
                .filter(|s| !s.is_hide_set())
                .map(clap::Command::get_name),
        )
    });
    if names.is_empty() {
        err.remove(ContextKind::SuggestedSubcommand);
    } else {
        err.insert(
            ContextKind::SuggestedSubcommand,
            ContextValue::Strings(names.into_iter().map(str::to_owned).collect()),
        );
    }
    err
}

/// The command clap was parsing when it refused a subcommand of `argv`: the
/// deepest subcommand of clap's partial parse, which records each level it
/// dispatched into even when a level below fails.
fn refused_at(
    cmd: &clap::Command,
    argv: impl IntoIterator<Item = std::ffi::OsString>,
) -> Option<&clap::Command> {
    let matches = cmd
        .clone()
        .ignore_errors(true)
        .try_get_matches_from(argv)
        .ok()?;
    let mut level = cmd;
    let mut m = &matches;
    while let Some((name, sub)) = m.subcommand() {
        level = level.find_subcommand(name)?;
        m = sub;
    }
    Some(level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::gendocs::cli_command;

    fn rendered(argv: &[&str]) -> (clap::Error, String) {
        let cli = cli_command();
        let err = cli
            .clone()
            .try_get_matches_from(argv)
            .expect_err("an unknown subcommand");
        let err = with_subcommand_suggestion(err, &cli, argv.iter().map(Into::into));
        let text = err.render().to_string();
        (err, text)
    }

    /// CLI-10: a typo gets the full name, an unrelated word no tip, and an
    /// alias is never the suggestion, at the top level or below it.
    #[test]
    fn subcommand_typo_never_suggests_alias() {
        let (err, text) = rendered(&["heph", "rnu", "//c:ok"]);
        assert_eq!(err.kind(), ErrorKind::InvalidSubcommand);
        assert_eq!(err.exit_code(), 2);
        assert!(
            text.contains("a similar subcommand exists: 'run'"),
            "{text}"
        );
        assert!(!text.contains("'r'"), "{text}");

        let (_, text) = rendered(&["heph", "frobnicate"]);
        assert!(
            text.contains("unrecognized subcommand 'frobnicate'"),
            "{text}"
        );
        assert!(!text.contains("similar subcommand"), "{text}");

        // Below the top level, after a global flag.
        let (_, text) = rendered(&["heph", "--fail-fast", "inspect", "failur", "//c:ok"]);
        assert!(
            text.contains("a similar subcommand exists: 'failure'"),
            "{text}"
        );

        // A flag value that spells a subcommand name is a value: clap
        // dispatched `inspect`, not `run`, so the suggestion is inspect's.
        let (_, text) = rendered(&["heph", "--pprof-cpu", "run", "inspect", "failur"]);
        assert!(
            text.contains("a similar subcommand exists: 'failure'"),
            "{text}"
        );

        // An alias typed exactly still dispatches: no error to rewrite.
        assert!(
            cli_command()
                .try_get_matches_from(["heph", "r", "//c:ok"])
                .is_ok()
        );
    }
}
