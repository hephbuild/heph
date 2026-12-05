//! The "not on this target's PATH" hint (error-reporting D8, RUN-07).
//!
//! The hint is given only where heph itself knows a program is missing: its
//! own spawn of the target's program failed with `ENOENT`
//! ([`spawn_not_found`]). A run that exits 127 gets no hint: heph does not
//! read a run's output to guess what it could not find.

use hcore::diagnostic::{Hint, HintKind};

/// What a target's PATH holds besides its declared tools, for the hint's
/// wording.
#[derive(Debug)]
pub(crate) struct PathEnv {
    /// heph's builtin coreutils are on it.
    pub coreutils: bool,
    /// The driver's `path` option, joined; empty when it names none.
    pub search_path: String,
    /// The exec runner the target runs under.
    pub runner: Option<String>,
    /// The caller's own PATH is on it (an entrypoint run).
    pub caller_path: bool,
}

/// The hint for `program`, which heph could not find on a target's PATH
/// described by `env`.
pub(crate) fn declare_tool_hint(program: &str, env: &PathEnv) -> Hint {
    let text = if env.caller_path {
        format!(
            "`{program}` is not on this run's PATH: the target's declared `tools`, then \
             the caller's PATH{builtins}. Declare it in `tools = [...]`, or put it on your PATH.",
            builtins = if env.coreutils {
                ", then heph's builtin coreutils"
            } else {
                ""
            },
        )
    } else {
        let (sees, never) = target_path(env);
        let remedy = if env.runner.is_some() {
            "Declare it in `tools = [...]`, or add it to the runner's environment."
        } else {
            "Declare it in `tools = [...]`."
        };
        format!(
            "`{program}` is not on this target's PATH: a target sees only {sees}, {never}. \
             {remedy}"
        )
    };
    Hint::new(HintKind::DeclareTool, text)
}

/// What a target's PATH holds, as a list ("its declared `tools` and heph's
/// builtin coreutils"), and what it never holds ("never the host PATH").
fn target_path(env: &PathEnv) -> (String, &'static str) {
    let mut sees = vec!["its declared `tools`".to_owned()];
    if env.coreutils {
        sees.push("heph's builtin coreutils".to_owned());
    }
    if !env.search_path.is_empty() {
        sees.push(format!("the driver's `path` ({})", env.search_path));
    }
    let never = match &env.runner {
        Some(runner) => {
            sees.push(format!("the environment of its exec runner `{runner}`"));
            "not the host PATH"
        }
        None => "never the host PATH",
    };
    (and_list(&sees), never)
}

/// A spawn that failed with `ENOENT`, as the exec driver saw it.
#[derive(Debug)]
pub(crate) struct SpawnFailed<'a> {
    /// The target's program, as written.
    pub program: &'a str,
    /// ` (via exec runner …)` under a runner, else empty.
    pub via: &'a str,
    pub error: &'a std::io::Error,
    /// The directory the process was spawned in.
    pub cwd: &'a std::path::Path,
}

/// The message of a spawn `ENOENT` (RUN-07), and its hint. The hint is the
/// [`declare_tool_hint`] for the program, when the program is a word looked
/// up on PATH (no `/`) and the target is not under a runner, whose wrapper is
/// what failed to spawn. The working directory is named only when it is missing:
/// a missing cwd fails the spawn with the same error.
pub(crate) fn spawn_not_found(s: &SpawnFailed<'_>, env: &PathEnv) -> (String, Option<Hint>) {
    let SpawnFailed {
        program,
        via,
        error,
        cwd,
    } = s;
    let looked = if env.caller_path {
        "not found on the run's PATH (the target's tools, then the caller's PATH, then heph's \
         builtin utilities). Call it by absolute path, or put it on your PATH."
            .to_owned()
    } else {
        // PV-5: the sources by name, as the hint says them: the PATH string
        // alone hid the declared tools and the builtins.
        let (sees, never) = target_path(env);
        format!(
            "not found on the target's PATH, which holds only {sees}, {never}. Call it by \
             absolute path, or name its directory in the driver's `path` option in .hephconfig."
        )
    };
    let cwd_missing = if cwd.is_dir() {
        String::new()
    } else {
        format!(
            " The working directory {cwd:?} does not exist, which fails the spawn the same way."
        )
    };
    let message = format!("spawn child process {program:?}{via}: {error} — {looked}{cwd_missing}");
    let word = !program.is_empty() && !program.contains('/') && env.runner.is_none();
    let hint = word.then(|| declare_tool_hint(program, env));
    (message, hint)
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => items.join(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> PathEnv {
        PathEnv {
            coreutils: true,
            search_path: String::new(),
            runner: None,
            caller_path: false,
        }
    }

    fn hint(program: &str, env: &PathEnv) -> String {
        declare_tool_hint(program, env).text
    }

    #[test]
    fn declare_tool_hint_names_the_program_and_the_path() {
        assert_eq!(
            hint("jq", &env()),
            "`jq` is not on this target's PATH: a target sees only its declared `tools` and \
             heph's builtin coreutils, never the host PATH. Declare it in `tools = [...]`."
        );
    }

    #[test]
    fn declare_tool_hint_coreutils_off_drops_builtins() {
        let h = hint(
            "jq",
            &PathEnv {
                coreutils: false,
                ..env()
            },
        );
        assert_eq!(
            h,
            "`jq` is not on this target's PATH: a target sees only its declared `tools`, \
             never the host PATH. Declare it in `tools = [...]`."
        );
    }

    #[test]
    fn declare_tool_hint_under_runner_names_its_environment() {
        let h = hint(
            "jq",
            &PathEnv {
                runner: Some("//tools/devenv:runner".to_owned()),
                ..env()
            },
        );
        assert!(
            h.contains(
                "the environment of its exec runner `//tools/devenv:runner`, not the host PATH"
            ),
            "{h}"
        );
        assert!(!h.contains("never the host PATH"), "{h}");
    }

    #[test]
    fn declare_tool_hint_caller_path_and_search_path() {
        let h = hint(
            "jq",
            &PathEnv {
                caller_path: true,
                ..env()
            },
        );
        assert!(
            h.contains("then the caller's PATH, then heph's builtin coreutils"),
            "{h}"
        );
        let h = hint(
            "jq",
            &PathEnv {
                search_path: "/usr/bin:/bin".to_owned(),
                ..env()
            },
        );
        assert!(
            h.contains("its declared `tools`, heph's builtin coreutils and the driver's `path` (/usr/bin:/bin), never the host PATH"),
            "{h}"
        );
    }

    fn spawn(program: &str, cwd: &std::path::Path, env: &PathEnv) -> (String, Option<Hint>) {
        let error = std::io::Error::from(std::io::ErrorKind::NotFound);
        spawn_not_found(
            &SpawnFailed {
                program,
                via: "",
                error: &error,
                cwd,
            },
            env,
        )
    }

    #[test]
    fn spawn_enoent_cwd_exists() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (message, hint) = spawn("jq", dir.path(), &env());
        assert!(!message.contains("working directory"), "{message}");
        assert!(
            message.contains(
                "not found on the target's PATH, which holds only its declared `tools` and \
                 heph's builtin coreutils, never the host PATH."
            ),
            "PV-5: the message names the PATH's sources: {message}"
        );
        let hint = hint.expect("a hint");
        assert_eq!(hint.kind, HintKind::DeclareTool);
        assert!(
            hint.text.starts_with("`jq` is not on this target's PATH"),
            "{}",
            hint.text
        );
    }

    #[test]
    fn spawn_enoent_cwd_missing() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let gone = dir.path().join("gone");
        let (message, hint) = spawn("jq", &gone, &env());
        assert!(
            message.contains(&format!("The working directory {gone:?} does not exist")),
            "{message}"
        );
        assert!(hint.is_some());
    }

    /// A path is not looked up on PATH, and under a runner the wrapper is
    /// what failed to spawn: neither gets the PATH hint.
    #[test]
    fn spawn_enoent_of_a_path_or_a_runner_has_no_hint() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        assert!(spawn("./bin/tool", dir.path(), &env()).1.is_none());
        let runner = PathEnv {
            runner: Some("//t:r".to_owned()),
            ..env()
        };
        assert!(spawn("jq", dir.path(), &runner).1.is_none());
    }
}
