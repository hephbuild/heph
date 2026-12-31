//! Evaluate a [`Matcher`] against a fully-parsed [`TargetDef`].
//!
//! This is in the engine, not in `htmatcher`, so that `htmatcher` does not
//! depend on the driver and target-def types. `TreeOutputTo` and `Codegen` need
//! the target's output paths and their `codegen_tree` modes, which only exist
//! after `Driver::parse`.

use crate::engine::driver::targetdef::TargetDef;
use crate::engine::driver::targetdef::path::{glob_literal_escape_at, unescape_glob_literal};
use crate::engine::provider::TargetSpec;
use crate::engine::result::codegen_modes;
use hmodel::htmatcher::{CodegenKind, MatchResult, Matcher};
use hmodel::htpkg::PkgBuf;
use std::borrow::Cow;

/// Normalise a relative filesystem path to a package path: strip leading `./`,
/// and treat `.` as the empty package. Engine output paths are already
/// `/`-separated, so separators are not translated.
fn path_to_pkg(s: &str) -> String {
    if s == "." || s.is_empty() {
        return String::new();
    }
    let mut s = s;
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.trim_end_matches('/').to_string()
}

/// Return the directory portion of `p` (everything before the last `/`),
/// or `""` if no separator exists.
fn parent_dir(p: &str) -> &str {
    p.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("")
}

/// Split a `Content::Glob` pattern into `(base, pattern)`: `base` is the
/// longest run of leading `/`-bounded components that match only themselves,
/// **unescaped**, and `pattern` the rest from the first component holding a
/// wildcard or a real class.
///
/// A one-character class of a metacharacter (`[[]`, `[]]`, `[*]`, `[?]`) is
/// a literal: it is how an output in package `app/[slug]` writes its
/// directory (`escape_glob_literal`). Read as a pattern, it would make the
/// base `app`, and the output would seem to be in every package under `app`.
/// The base borrows from `g` unless it holds such an escape.
pub(crate) fn glob_split(g: &str) -> (Cow<'_, str>, &str) {
    // `/`, `[`, `*` and `?` are ASCII, so every index tested or cut at below
    // is a char boundary.
    let bytes = g.as_bytes();
    let mut seg_start = 0;
    let mut i = 0;
    while let Some(&c) = bytes.get(i) {
        match c {
            b'/' => seg_start = i + 1,
            b'[' if g.get(i..).and_then(glob_literal_escape_at).is_some() => {
                // Every escape is three bytes: `[`, the character, `]`.
                i += 3;
                continue;
            }
            b'*' | b'?' | b'[' => {
                let base = g.get(..seg_start.saturating_sub(1)).unwrap_or_default();
                return (
                    unescape_glob_literal(base),
                    g.get(seg_start..).unwrap_or_default(),
                );
            }
            _ => {}
        }
        i += 1;
    }
    (unescape_glob_literal(g), "")
}

/// Resolve a matcher against a parsed target definition and the spec it was
/// parsed from. `TargetDef` carries no driver, so `Driver` reads the spec.
/// Every caller has already resolved the spec to get the def.
pub fn match_target(m: &Matcher, spec: &TargetSpec, def: &TargetDef) -> MatchResult {
    match m {
        Matcher::Driver(driver) => {
            if spec.driver == *driver {
                MatchResult::MatchYes
            } else {
                MatchResult::MatchNo
            }
        }
        Matcher::Addr(_) | Matcher::Package(_) | Matcher::PackagePrefix(_) => {
            m.matches_addr(&def.addr)
        }
        Matcher::Label(label) => {
            if def.labels.contains(label) {
                MatchResult::MatchYes
            } else {
                MatchResult::MatchNo
            }
        }
        Matcher::Codegen(kind) => {
            let (copy, in_place) = codegen_modes(def);
            let has = match kind {
                CodegenKind::Copy => copy,
                CodegenKind::InPlace => in_place,
            };
            if has {
                MatchResult::MatchYes
            } else {
                MatchResult::MatchNo
            }
        }
        Matcher::TreeOutputTo(matcher_pkg) => {
            use crate::engine::driver::targetdef::path::{CodegenMode, Content};

            // A cheap rejection first. A codegen output of a target in package
            // `P` is at `P/<rel>`. If neither package is a prefix of the
            // other, no output can be under the matcher package or contain it.
            if !def.addr.package.has_prefix(matcher_pkg)
                && !matcher_pkg.has_prefix(&def.addr.package)
            {
                return MatchResult::MatchNo;
            }

            // Output paths produced by `Driver::parse` (e.g. pluginexec
            // via `spec_path_to_target_path`) already start with the
            // target's package. So the output package is read from the path
            // alone, without a join with `def.addr.package`.
            for output in &def.outputs {
                for path in &output.paths {
                    if matches!(path.codegen_tree, CodegenMode::None) {
                        continue;
                    }
                    let (out_pkg, accept_either) = match &path.content {
                        Content::FilePath(p) => {
                            // Single file: pkg is its directory.
                            (path_to_pkg(parent_dir(p)), false)
                        }
                        Content::DirPath(p) => (path_to_pkg(p), true),
                        Content::Glob(g) => {
                            let (base, _) = glob_split(g);
                            (path_to_pkg(&base), true)
                        }
                    };
                    let out_pkg = PkgBuf::from(out_pkg);
                    let matched = if accept_either {
                        out_pkg.has_prefix(matcher_pkg) || matcher_pkg.has_prefix(&out_pkg)
                    } else {
                        out_pkg.has_prefix(matcher_pkg)
                    };
                    if matched {
                        return MatchResult::MatchYes;
                    }
                }
            }
            MatchResult::MatchNo
        }
        Matcher::Or(matchers) => {
            MatchResult::any(matchers.iter().map(|m| match_target(m, spec, def)))
        }
        Matcher::And(matchers) => {
            MatchResult::all(matchers.iter().map(|m| match_target(m, spec, def)))
        }
        Matcher::Not(m) => match_target(m, spec, def).negate(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::driver::targetdef::path::Path;
    use hmodel::htaddr::Addr;
    use std::collections::BTreeMap;

    fn addr(pkg: &str, name: &str) -> Addr {
        Addr::new(PkgBuf::from(pkg), name.to_string(), BTreeMap::new())
    }

    /// The def-only cases, against a spec that carries nothing but the addr.
    fn match_target(m: &Matcher, def: &TargetDef) -> MatchResult {
        let spec = TargetSpec {
            addr: def.addr.clone(),
            ..Default::default()
        };
        super::match_target(m, &spec, def)
    }

    #[test]
    fn driver_reads_the_spec() {
        let d = def_with_labels("foo", "bar", &[]);
        let spec = TargetSpec {
            addr: d.addr.clone(),
            driver: "bash".to_string(),
            ..Default::default()
        };
        let driver = |s: &str| Matcher::Driver(s.to_string());
        assert_eq!(
            super::match_target(&driver("bash"), &spec, &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            super::match_target(&driver("Bash"), &spec, &d),
            MatchResult::MatchNo
        );
        assert_eq!(
            super::match_target(&driver(""), &spec, &d),
            MatchResult::MatchNo
        );
    }

    fn def_with_labels(pkg: &str, name: &str, labels: &[&str]) -> TargetDef {
        TargetDef {
            addr: addr(pkg, name),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn def(pkg: &str, name: &str) -> TargetDef {
        def_with_labels(pkg, name, &[])
    }

    #[test]
    fn path_to_pkg_handles_dot_and_relative_prefix() {
        assert_eq!(path_to_pkg("."), "");
        assert_eq!(path_to_pkg(""), "");
        assert_eq!(path_to_pkg("./foo/bar"), "foo/bar");
        assert_eq!(path_to_pkg("foo/bar"), "foo/bar");
        assert_eq!(path_to_pkg("foo/bar/"), "foo/bar");
    }

    #[test]
    fn parent_dir_works() {
        assert_eq!(parent_dir("foo/bar/baz.go"), "foo/bar");
        assert_eq!(parent_dir("foo.go"), "");
        assert_eq!(parent_dir(""), "");
        assert_eq!(parent_dir("a/b"), "a");
    }

    #[test]
    fn glob_split_separates_base_and_pattern() {
        let split = |g| {
            let (base, pattern) = glob_split(g);
            (base.into_owned(), pattern.to_string())
        };
        assert!(matches!(
            glob_split("cmd/[ab]/*.go"),
            (Cow::Borrowed("cmd"), _)
        ));
        assert!(matches!(
            glob_split("cmd/gen"),
            (Cow::Borrowed("cmd/gen"), "")
        ));
        let want = |b: &str, p: &str| (b.to_string(), p.to_string());
        assert_eq!(split("cmd/gen/*.go"), want("cmd/gen", "*.go"));
        assert_eq!(split("cmd/**/*"), want("cmd", "**/*"));
        assert_eq!(split("*"), want("", "*"));
        assert_eq!(split("foo/bar"), want("foo/bar", ""));
        assert_eq!(split("foo/[abc]/bar"), want("foo", "[abc]/bar"));
        // An escaped metacharacter is literal, and the base comes back
        // unescaped: the package `app/[slug]`, not `app`.
        assert_eq!(split("app/[[]slug[]]/*.go"), want("app/[slug]", "*.go"));
        assert_eq!(split("a/[*][?]/b"), want("a/*?/b", ""));
        // Near misses stay patterns: a two-char class, an unclosed one.
        assert_eq!(split("a/[[x]/b"), want("a", "[[x]/b"));
        assert_eq!(split("a/[*"), want("a", "[*"));
        // `{` is a literal in the `glob` dialect.
        assert_eq!(split("a/{x,y}/*.go"), want("a/{x,y}", "*.go"));
    }

    /// An output glob in package `app/[slug]` (its directory escaped) is in
    /// that package.
    #[test]
    fn tree_output_to_reads_an_escaped_package() {
        let d = def_with_paths(
            "app/[slug]",
            "t",
            vec![p_glob("app/[[]slug[]]/*.txt", true)],
        );
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("app/[slug]")), &d),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn def_addr_match() {
        let d = def("foo/bar", "build");
        assert_eq!(
            match_target(&Matcher::Addr(addr("foo/bar", "build")), &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(&Matcher::Addr(addr("foo/bar", "test")), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn def_label_match() {
        let d = def_with_labels("foo", "bar", &["lint"]);
        assert_eq!(
            match_target(&Matcher::Label("lint".to_string()), &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(&Matcher::Label("other".to_string()), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn def_package_match() {
        let d = def("foo/bar", "build");
        assert_eq!(
            match_target(&Matcher::Package(PkgBuf::from("foo/bar")), &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(&Matcher::Package(PkgBuf::from("foo")), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn def_package_prefix_match() {
        let d = def("foo/bar/baz", "build");
        assert_eq!(
            match_target(&Matcher::PackagePrefix(PkgBuf::from("foo/bar")), &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(&Matcher::PackagePrefix(PkgBuf::from("other")), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn def_or_match() {
        let d = def("foo", "bar");
        let m = Matcher::Or(vec![
            Matcher::Package(PkgBuf::from("other")),
            Matcher::Package(PkgBuf::from("foo")),
        ]);
        assert_eq!(match_target(&m, &d), MatchResult::MatchYes);
    }

    #[test]
    fn def_and_match() {
        let d = def_with_labels("foo", "bar", &["lint"]);
        let m = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo")),
            Matcher::Label("lint".to_string()),
        ]);
        assert_eq!(match_target(&m, &d), MatchResult::MatchYes);
        let m2 = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo")),
            Matcher::Label("other".to_string()),
        ]);
        assert_eq!(match_target(&m2, &d), MatchResult::MatchNo);
    }

    #[test]
    fn def_not_match() {
        let d = def("foo", "bar");
        assert_eq!(
            match_target(
                &Matcher::Not(Box::new(Matcher::Package(PkgBuf::from("other")))),
                &d
            ),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(
                &Matcher::Not(Box::new(Matcher::Package(PkgBuf::from("foo")))),
                &d
            ),
            MatchResult::MatchNo
        );
    }

    fn def_with_paths(pkg: &str, name: &str, paths: Vec<Path>) -> TargetDef {
        use crate::engine::driver::targetdef::Output;
        TargetDef {
            addr: addr(pkg, name),
            outputs: vec![Output {
                group: "out".to_string(),
                paths,
            }],
            ..Default::default()
        }
    }

    fn p_dir(s: &str, codegen: bool) -> Path {
        use crate::engine::driver::targetdef::path::{CodegenMode, Content};
        Path {
            content: Content::DirPath(s.to_string()),
            codegen_tree: if codegen {
                CodegenMode::Copy
            } else {
                CodegenMode::None
            },
            collect: false,
        }
    }

    fn p_file(s: &str, codegen: bool) -> Path {
        use crate::engine::driver::targetdef::path::{CodegenMode, Content};
        Path {
            content: Content::FilePath(s.to_string()),
            codegen_tree: if codegen {
                CodegenMode::Copy
            } else {
                CodegenMode::None
            },
            collect: false,
        }
    }

    fn p_glob(s: &str, codegen: bool) -> Path {
        use crate::engine::driver::targetdef::path::{CodegenMode, Content};
        Path {
            content: Content::Glob(s.to_string()),
            codegen_tree: if codegen {
                CodegenMode::Copy
            } else {
                CodegenMode::None
            },
            collect: false,
        }
    }

    /// One output path of a kind is enough to select the target. The failure
    /// policy of an `in_place` output makes no difference. A plain output has
    /// neither kind.
    #[test]
    fn codegen_reads_the_modes_of_the_outputs() {
        use crate::engine::driver::targetdef::path::CodegenMode;
        let with = |modes: &[CodegenMode]| {
            let paths = modes.iter().map(|mode| Path {
                codegen_tree: mode.clone(),
                ..p_file("foo/f", false)
            });
            def_with_paths("foo", "bar", paths.collect())
        };
        let (copy, fix) = (CodegenMode::Copy, CodegenMode::in_place(true));
        for (modes, is_copy, is_in_place) in [
            (vec![], false, false),
            (vec![CodegenMode::None], false, false),
            (vec![CodegenMode::None, copy.clone()], true, false),
            (vec![fix.clone()], false, true),
            (vec![CodegenMode::in_place(false)], false, true),
            (vec![copy, fix], true, true),
        ] {
            let d = with(&modes);
            for (kind, selected) in [
                (CodegenKind::Copy, is_copy),
                (CodegenKind::InPlace, is_in_place),
            ] {
                let want = [MatchResult::MatchNo, MatchResult::MatchYes][usize::from(selected)];
                let m = Matcher::Codegen(kind);
                assert_eq!(match_target(&m, &d), want, "{kind} of {modes:?}");
                let not = Matcher::Not(Box::new(m));
                assert_eq!(
                    match_target(&not, &d),
                    want.negate(),
                    "!{kind} of {modes:?}"
                );
            }
        }
    }

    #[test]
    fn tree_output_to_yes_when_dir_output_in_pkg() {
        let d = def_with_paths("foo", "bar", vec![p_dir("foo/gen", true)]);
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen")), &d),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn tree_output_to_yes_when_matcher_is_inside_dir_output() {
        let d = def_with_paths("foo", "bar", vec![p_dir("foo/gen", true)]);
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen/sub")), &d),
            MatchResult::MatchYes,
        );
    }

    #[test]
    fn tree_output_to_no_when_codegen_disabled() {
        let d = def_with_paths("foo", "bar", vec![p_dir("foo/gen", false)]);
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen")), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn tree_output_to_no_when_output_in_different_pkg() {
        let d = def_with_paths("foo", "bar", vec![p_dir("foo/gen", true)]);
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("bar")), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn tree_output_to_file_output_strict_prefix_only() {
        let d = def_with_paths("foo", "bar", vec![p_file("foo/gen/file.go", true)]);
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen")), &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen/deeper")), &d),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn tree_output_to_glob_uses_glob_base() {
        let d = def_with_paths("foo", "bar", vec![p_glob("foo/gen/**/*.go", true)]);
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen")), &d),
            MatchResult::MatchYes
        );
        assert_eq!(
            match_target(&Matcher::TreeOutputTo(PkgBuf::from("foo/gen/inner")), &d),
            MatchResult::MatchYes
        );
    }
}
