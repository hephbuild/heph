//! The provider's [`SourceIndex`]. It parses a BUILD or `.bzl` file again,
//! without evaluating it, to find one keyword argument of the `target()` call
//! that a spec's [`SpecSource`] names. This runs only on the error path, for a
//! diagnostic.
//!
//! The spec's [`Evaluated`] carries the digest of the text that was evaluated,
//! and the file is parsed again only when the text on disk has that digest. The
//! parse is then of the same text, so the call at the spec's span is the call
//! that declared it, and an option's span is exact. Any other text is
//! [`Located::Changed`].

use crate::pluginbuildfile::ast::walk_expr;
use hcore::diagnostic::Span;
use hplugin::provider::{CallArgs, Evaluated, Located, SourceIndex, SpecSource};
use starlark::syntax::AstModule;
use starlark::syntax::ast::{Argument, Expr};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// The digest of a file's whole text. Evaluation records it for each file it
/// declares a target in ([`Evaluated::content`]), and the index compares that
/// record with the file on disk. Both must use this function.
pub(crate) fn content_digest(text: &str) -> [u8; 16] {
    xxhash_rust::xxh3::xxh3_128(text.as_bytes()).to_le_bytes()
}

/// `file` (workspace-relative, under `root`) as it is on disk now: its digest
/// and its text. The text is parsed when a spec evaluated from the same text
/// asks for an option. When the file is gone or cannot be read, every call in it
/// counts as changed since it was evaluated ([`Gone`]).
pub(crate) fn index(root: &Path, file: &str) -> Arc<dyn SourceIndex> {
    let path = root.join(file);
    match std::fs::read_to_string(&path) {
        Ok(text) => Arc::new(OnDisk {
            content: content_digest(&text),
            name: path.to_string_lossy().into_owned(),
            text,
            parsed: OnceLock::new(),
        }),
        Err(e) => {
            tracing::debug!(file, error = %e, "reading a file again for a diagnostic");
            Arc::new(Gone)
        }
    }
}

/// A file that is gone or cannot be read: every call in it counts as changed.
struct Gone;

impl SourceIndex for Gone {
    fn locate(&self, _source: &SpecSource, _field: Option<&str>) -> Located {
        Located::Changed
    }
}

/// A file as it is on disk: its digest, and its calls ([`Parsed`]). The calls
/// are built once, when a spec whose recorded digest matches first asks for an
/// option. A file whose text changed is never parsed.
struct OnDisk {
    content: [u8; 16],
    /// The path, as the parse names the file.
    name: String,
    text: String,
    /// `None` when the text does not parse. Text that was evaluated always
    /// parses.
    parsed: OnceLock<Option<Parsed>>,
}

impl OnDisk {
    fn parsed(&self) -> Option<&Parsed> {
        self.parsed
            .get_or_init(|| {
                crate::pluginbuildfile::run_file::parse_build_source(&self.name, self.text.clone())
                    .inspect_err(|e| {
                        tracing::debug!(file = self.name, error = %e, "re-parsing for a diagnostic");
                    })
                    .ok()
                    .map(Parsed::new)
            })
            .as_ref()
    }
}

/// A parsed file and its calls by their whole span. The file is walked once,
/// when it is parsed, so each [`locate`](SourceIndex::locate) is a lookup,
/// however many calls the file holds. The key is the whole span and not the
/// start, because a call and the call of its callee (`f(x)(y)`) start at the
/// same place. They never end at the same place.
struct Parsed {
    ast: AstModule,
    /// Each call's keyword arguments, each with the span of `key = value`, by
    /// the call's [`SpanKey`]. [`Span`] cannot be the key: it has no `Hash`, so
    /// that a source position never reaches a def hash or a cache key.
    calls: HashMap<SpanKey, Vec<(String, starlark::codemap::Span)>>,
}

/// A span's start and end line:col, as a map key.
type SpanKey = (u32, u32, u32, u32);

fn key(s: Span) -> SpanKey {
    (s.start_line, s.start_col, s.end_line, s.end_col)
}

impl Parsed {
    fn new(ast: AstModule) -> Self {
        let mut calls = HashMap::new();
        ast.statement().visit_expr(|top| {
            walk_expr(top, &mut |e| {
                let Expr::Call(_, args) = &e.node else {
                    return;
                };
                #[cfg(test)]
                tests::CALLS_VISITED.with(|n| n.set(n.get() + 1));
                let kwargs = args
                    .args
                    .iter()
                    .filter_map(|arg| match &arg.node {
                        Argument::Named(key, value) => {
                            Some((key.node.clone(), key.span.merge(value.span)))
                        }
                        _ => None,
                    })
                    .collect();
                calls.insert(key(to_span(&ast, e.span)), kwargs);
            });
        });
        Self { ast, calls }
    }
}

/// A codemap span as heph's: 1-based lines and columns.
fn to_span(ast: &AstModule, span: starlark::codemap::Span) -> Span {
    let rs = ast.file_span(span).resolve_span();
    let one_based = |n: usize| u32::try_from(n).unwrap_or(u32::MAX - 1).saturating_add(1);
    Span {
        start_line: one_based(rs.begin.line),
        start_col: one_based(rs.begin.column),
        end_line: one_based(rs.end.line),
        end_col: one_based(rs.end.column),
    }
}

impl SourceIndex for OnDisk {
    fn locate(&self, source: &SpecSource, field: Option<&str>) -> Located {
        // This provider did not make the source, so there is no record of the
        // text that was evaluated. The file on disk may be another text.
        let Some(Evaluated { content, args }) = source.evaluated() else {
            return Located::Changed;
        };
        if content != self.content {
            return Located::Changed;
        }
        // The file is the text that was evaluated, so the call at the source's
        // span is the call that declared the target. Only the keyword arguments
        // of a `target()` call are options of the target. Those of a plugin
        // function belong to the function.
        let (Some(field), CallArgs::Options) = (field, args) else {
            return Located::Call;
        };
        self.parsed()
            .and_then(|p| {
                let (_, span) = p
                    .calls
                    .get(&key(source.call()))?
                    .iter()
                    .find(|(key, _)| key == field)?;
                Some(Located::Field(to_span(&p.ast, *span)))
            })
            // An option the call does not spell out (`**kwargs`, a default).
            .unwrap_or(Located::Call)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How many calls [`Parsed::new`] visited on this thread.
        pub(super) static CALLS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The call with the span `call` (start line:col, end line:col exclusive) in
    /// `BUILD`, evaluated from the text `evaluated`, with the arguments `args`.
    fn source(evaluated: &str, call: SpanKey, args: CallArgs) -> SpecSource {
        let (start_line, start_col, end_line, end_col) = call;
        SpecSource::checked(
            Arc::from("BUILD"),
            Span {
                start_line,
                start_col,
                end_line,
                end_col,
            },
        )
        .expect("source")
        .with_evaluated(Evaluated {
            content: content_digest(evaluated),
            args,
        })
    }

    /// The span of the call that is all of `src`'s line `line`.
    fn whole_line(src: &str, line: u32) -> SpanKey {
        let text = src
            .lines()
            .nth(usize::try_from(line - 1).expect("line"))
            .expect("the line");
        let end = u32::try_from(text.chars().count()).expect("cols") + 1;
        (line, 1, line, end)
    }

    /// `BUILD` holding `on_disk`; `field` of the `target()` call at `call`,
    /// for a spec evaluated from `evaluated`.
    fn located_in(evaluated: &str, on_disk: &str, call: SpanKey, field: Option<&str>) -> Located {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("BUILD"), on_disk).expect("write");
        index(dir.path(), "BUILD").locate(&source(evaluated, call, CallArgs::Options), field)
    }

    /// `field` of the `target()` call at `call`, in a file unchanged since
    /// it evaluated as `src`.
    fn located(src: &str, call: SpanKey, field: &str) -> Located {
        located_in(src, src, call, Some(field))
    }

    fn field(l: Located) -> Span {
        match l {
            Located::Field(span) => span,
            other => panic!("an option's span, got {other:?}"),
        }
    }

    const SRC: &str = "\
target(name = \"a\", driver = \"bash\")
target(
    name = \"b\",
    deps = [\"//x\"],
)
";

    /// `b`'s call in [`SRC`].
    const B: SpanKey = (2, 1, 5, 2);

    #[test]
    fn finds_the_kwarg_of_the_call_at_the_source() {
        let deps = field(located(SRC, B, "deps"));
        assert_eq!(
            key(deps),
            (4, 5, 4, 19),
            "`deps = [\"//x\"]`, its end exclusive"
        );
        let driver = field(located(SRC, whole_line(SRC, 1), "driver"));
        assert_eq!((driver.start_line, driver.start_col), (1, 20));
    }

    #[test]
    fn the_call_alone_in_an_unchanged_file() {
        assert_eq!(
            located(SRC, B, "driver"),
            Located::Call,
            "an option not set"
        );
        assert_eq!(
            located_in(SRC, SRC, B, None),
            Located::Call,
            "no option asked for"
        );
        assert_eq!(
            located(SRC, (3, 5, 3, 15), "deps"),
            Located::Call,
            "a span no call has: the file is unchanged, so the call as evaluated"
        );
    }

    /// The file changed after it was evaluated, but the call's start and its
    /// literal `name=` stayed the same. An option before `deps` on the same line
    /// got shorter, so `deps` moved. Only the content shows this change.
    #[test]
    fn an_edit_that_keeps_the_call_and_its_name_changed() {
        let evaluated = "target(name = \"a\", driver = \"bash\", deps = [])\n";
        let call = whole_line(evaluated, 1);
        field(located(evaluated, call, "deps"));
        let edited = evaluated.replace("\"bash\"", "\"sh\"");
        for f in [Some("deps"), Some("driver"), None] {
            assert_eq!(
                located_in(evaluated, &edited, call, f),
                Located::Changed,
                "{f:?}"
            );
        }
        assert_eq!(
            located_in(
                evaluated,
                &format!("{evaluated}# later\n"),
                call,
                Some("deps")
            ),
            Located::Changed,
            "an edit on another line"
        );
    }

    /// A source with no record of the text it was evaluated from counts as
    /// changed, because the file on disk may be another text.
    #[test]
    fn a_source_with_no_record_is_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("BUILD"), SRC).expect("write");
        let (start_line, start_col, end_line, end_col) = B;
        let bare = SpecSource::checked(
            Arc::from("BUILD"),
            Span {
                start_line,
                start_col,
                end_line,
                end_col,
            },
        )
        .expect("source");
        assert_eq!(
            index(dir.path(), "BUILD").locate(&bare, Some("deps")),
            Located::Changed
        );
    }

    /// Only the arguments of a `target()` call are options of a spec. What
    /// evaluation recorded of the call decides this, not the name of the callee.
    /// So the `deps` of a plugin function is not searched, and a call of `target`
    /// under another name is.
    #[test]
    fn only_a_target_call_is_searched() {
        let src =
            "heph.go.library(name = \"b\", deps = [])\nt = target\nt(name = \"c\", deps = [])\n";
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("BUILD"), src).expect("write");
        let index = index(dir.path(), "BUILD");
        assert_eq!(
            index.locate(
                &source(src, whole_line(src, 1), CallArgs::Other),
                Some("deps")
            ),
            Located::Call,
            "a plugin function"
        );
        let deps = field(index.locate(
            &source(src, whole_line(src, 3), CallArgs::Options),
            Some("deps"),
        ));
        assert_eq!(
            (deps.start_line, deps.start_col),
            (3, 15),
            "`target` as `t`"
        );
    }

    /// A call and the call of its callee start at the same place, so each is
    /// found by its whole span.
    #[test]
    fn a_call_is_found_by_its_whole_span() {
        let src = "f(1)(name = \"b\", deps = [])\n";
        let outer = field(located(src, whole_line(src, 1), "deps"));
        assert_eq!((outer.start_line, outer.start_col), (1, 18));
        assert_eq!(
            located(src, (1, 1, 1, 5), "deps"),
            Located::Call,
            "`f(1)` spells no `deps`"
        );
    }

    /// The file is walked once, on the first locate that needs it. With 2,000
    /// calls located 2,000 times, the walk visits each call once. A file whose
    /// text changed is never walked.
    #[test]
    fn locate_is_a_lookup() {
        let n = 2_000u32;
        let src: String = (0..n)
            .map(|i| format!("target(name = \"t{i}\", deps = [])\n"))
            .collect();
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("BUILD"), &src).expect("write");
        let visited = || CALLS_VISITED.with(std::cell::Cell::get);
        let before = visited();
        let index = index(dir.path(), "BUILD");
        assert_eq!(
            index.locate(
                &source("# another text\n", whole_line(&src, 1), CallArgs::Options),
                Some("deps")
            ),
            Located::Changed
        );
        assert_eq!(visited() - before, 0, "a changed file is not parsed");
        for (i, text) in (0..n).zip(src.lines()) {
            let line = i + 1;
            let col = u32::try_from(text.find("deps").expect("deps") + 1).expect("col");
            let deps = field(index.locate(
                &source(&src, whole_line(&src, line), CallArgs::Options),
                Some("deps"),
            ));
            assert_eq!((deps.start_line, deps.start_col), (line, col));
        }
        assert_eq!(visited() - before, 2_000, "one visit per call, once");
    }

    /// A file that does not parse, or is gone, still has an index. Every call in
    /// it counts as changed since evaluation, so the diagnostic can say so.
    #[test]
    fn a_file_that_no_longer_parses_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("BUILD"), "target(").expect("write");
        for file in ["BUILD", "gone"] {
            assert_eq!(
                index(dir.path(), file).locate(&source(SRC, B, CallArgs::Options), Some("deps")),
                Located::Changed,
                "{file}"
            );
        }
    }

    /// Columns count chars, not bytes: a multibyte char or a tab is one column.
    /// This holds before an option and in the call's own span, which is the key
    /// of the call. CRLF line ends do not change a column.
    #[test]
    fn columns_count_chars() {
        let span = |l: Located| key(field(l));
        // `é` is two bytes: `driver` is at char 20, byte 21.
        let multibyte = "target(name = \"é\", driver = \"bash\")\n";
        assert_eq!(
            span(located(multibyte, whole_line(multibyte, 1), "driver")),
            (1, 20, 1, 35)
        );
        // The call itself spans chars 10 to 45, bytes 11 to 46.
        let before_call = "X = \"é\"; target(name = \"t\", driver = \"bash\")\n";
        assert_eq!(
            span(located(before_call, (1, 10, 1, 45), "driver")).1,
            29,
            "found by its char columns"
        );
        assert_eq!(
            located(before_call, (1, 11, 1, 46), "driver"),
            Located::Call,
            "byte columns name no call"
        );
        // Starlark refuses a tab outside a string. So in a file that evaluated,
        // a tab before an option can only be inside a string.
        let tab = "target(name = \"\t\", driver = \"bash\")\n";
        assert_eq!(span(located(tab, whole_line(tab, 1), "driver")).1, 20);
        let crlf = SRC.replace('\n', "\r\n");
        assert_eq!(
            span(located(&crlf, B, "deps")),
            (4, 5, 4, 19),
            "as with LF ends"
        );
    }
}
