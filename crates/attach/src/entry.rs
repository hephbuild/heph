//! One `attach` entry: a file or glob, a fixed line, or a pattern, and what
//! each match binds.

use crate::path::{AttachGlob, InvalidAttachPath};
use crate::pattern::{AttachPattern, InvalidAttachPattern};
use crate::template::{BindTemplate, InvalidBindTemplate};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

/// An entry as declared, before any check: what a BUILD file's string or
/// `heph.core.attach(...)` call, or a plugin's response, says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct AttachDecl {
    pub files: Vec<String>,
    pub line: Option<u32>,
    pub pattern: Option<String>,
    /// Param name to template. Keys are checked against the target's params
    /// by [`TargetMeta`](crate::TargetMeta)'s validation.
    pub bind: BTreeMap<String, String>,
}

impl AttachDecl {
    /// The plain string form: a file or a glob, never `path:line` (D19).
    pub fn file(path: impl Into<String>) -> Self {
        Self {
            files: vec![path.into()],
            ..Self::default()
        }
    }

    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.files = files;
        self
    }

    pub fn with_line(mut self, line: u32) -> Self {
        self.line = Some(line);
        self
    }

    pub fn with_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.pattern = Some(pattern.into());
        self
    }

    pub fn with_bind(mut self, bind: BTreeMap<String, String>) -> Self {
        self.bind = bind;
        self
    }
}

/// A checked entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttachEntry {
    files: Arc<[AttachGlob]>,
    kind: EntryKind,
    /// Param name to template, keys as declared; [`TargetMeta`]'s validation
    /// holds them to the declared params.
    ///
    /// [`TargetMeta`]: crate::TargetMeta
    bind: Arc<[(Arc<str>, BindTemplate)]>,
}

/// Where an entry places its rows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum EntryKind {
    /// One `file` row per matching file.
    File,
    /// One `line` row at this 1-based line of one file.
    Line(NonZeroU32),
    /// A row on every line the pattern matches: one `symbol` row each, or one
    /// `file` row per file when a bind reads `{symbols}`.
    Pattern(AttachPattern),
}

/// The rule an entry broke, beyond its paths, pattern and templates.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EntryRule {
    #[error("names no file")]
    NoFiles,
    #[error("`line` is 1-based; 0 is not a line")]
    LineZero,
    #[error("`line` needs exactly one file, not a glob: `{0}`")]
    LineOnGlob(String),
    #[error("`line` needs exactly one file, not {0}")]
    LineManyFiles(usize),
    #[error("`line` and `pattern` are exclusive")]
    LineWithPattern,
    #[error("`line` cannot bind a param")]
    LineWithBind,
    #[error(
        "bind `{key}` reads the match's capture, but {}",
        if *.no_pattern { "the entry has no `pattern`" } else { "its pattern has no capture group" }
    )]
    NeedsCapture { key: String, no_pattern: bool },
    #[error(
        "binds both `{{symbol}}` (a row per match) and `{{symbols}}` (a row per file); one entry \
         does one or the other"
    )]
    MixedSymbolSymbols,
}

/// Why an [`AttachDecl`] is not an [`AttachEntry`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidAttachEntry {
    #[error(transparent)]
    Path(#[from] InvalidAttachPath),
    #[error(transparent)]
    Pattern(#[from] InvalidAttachPattern),
    #[error("bind `{key}`: {error}")]
    Template {
        key: String,
        error: InvalidBindTemplate,
    },
    #[error("attach entry {0}")]
    Entry(EntryRule),
}

impl AttachEntry {
    pub fn new(decl: &AttachDecl) -> Result<Self, InvalidAttachEntry> {
        let entry = |r| InvalidAttachEntry::Entry(r);
        if decl.files.is_empty() {
            return Err(entry(EntryRule::NoFiles));
        }
        let files = decl
            .files
            .iter()
            .map(|f| AttachGlob::new(f))
            .collect::<Result<Arc<[_]>, _>>()?;
        let bind: Arc<[(Arc<str>, BindTemplate)]> = decl
            .bind
            .iter()
            .map(|(k, t)| {
                BindTemplate::new(t)
                    .map(|t| (Arc::from(k.as_str()), t))
                    .map_err(|error| InvalidAttachEntry::Template {
                        key: k.clone(),
                        error,
                    })
            })
            .collect::<Result<_, _>>()?;
        let kind = match (decl.line, &decl.pattern) {
            (Some(_), Some(_)) => return Err(entry(EntryRule::LineWithPattern)),
            (Some(line), None) => {
                let line = NonZeroU32::new(line).ok_or(entry(EntryRule::LineZero))?;
                match &*files {
                    [one] if one.is_literal() => {}
                    [one] => return Err(entry(EntryRule::LineOnGlob(one.to_string()))),
                    many => return Err(entry(EntryRule::LineManyFiles(many.len()))),
                }
                if !bind.is_empty() {
                    return Err(entry(EntryRule::LineWithBind));
                }
                EntryKind::Line(line)
            }
            (None, Some(p)) => EntryKind::Pattern(AttachPattern::new(p)?),
            (None, None) => EntryKind::File,
        };
        let has_capture = matches!(&kind, EntryKind::Pattern(p) if p.has_capture());
        for (key, t) in bind.iter() {
            if (t.uses_symbol() || t.uses_symbols()) && !has_capture {
                return Err(entry(EntryRule::NeedsCapture {
                    key: key.to_string(),
                    no_pattern: !matches!(kind, EntryKind::Pattern(_)),
                }));
            }
        }
        if bind.iter().any(|(_, t)| t.uses_symbol()) && bind.iter().any(|(_, t)| t.uses_symbols()) {
            return Err(entry(EntryRule::MixedSymbolSymbols));
        }
        Ok(Self { files, kind, bind })
    }

    /// The declaration [`AttachEntry::new`] turns back into this entry.
    pub fn to_decl(&self) -> AttachDecl {
        let (line, pattern) = match &self.kind {
            EntryKind::File => (None, None),
            EntryKind::Line(n) => (Some(n.get()), None),
            EntryKind::Pattern(p) => (None, Some(p.source().to_string())),
        };
        AttachDecl {
            files: self.files.iter().map(|g| g.as_str().to_owned()).collect(),
            line,
            pattern,
            bind: self
                .bind
                .iter()
                .map(|(k, t)| (k.to_string(), t.source().to_string()))
                .collect(),
        }
    }

    /// The entry's paths and globs, normalized.
    pub fn files(&self) -> &[AttachGlob] {
        &self.files
    }

    pub fn kind(&self) -> &EntryKind {
        &self.kind
    }

    pub fn pattern(&self) -> Option<&AttachPattern> {
        match &self.kind {
            EntryKind::Pattern(p) => Some(p),
            EntryKind::File | EntryKind::Line(_) => None,
        }
    }

    /// Param name to template, sorted by name.
    pub fn bind(&self) -> &[(Arc<str>, BindTemplate)] {
        &self.bind
    }

    /// Whether a match yields one row per file (a bind reads `{symbols}`, or
    /// the entry has no pattern and no line) rather than one per line.
    pub fn rows_per_file(&self) -> bool {
        match &self.kind {
            EntryKind::File => true,
            EntryKind::Line(_) => false,
            EntryKind::Pattern(_) => self.bind.iter().any(|(_, t)| t.uses_symbols()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(files: &[&str]) -> AttachDecl {
        AttachDecl {
            files: files.iter().map(|f| (*f).to_owned()).collect(),
            ..AttachDecl::default()
        }
    }

    fn bind(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const GO_TEST: &str = r"^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(";

    /// `attach_forms`: each form yields its row kind; `line` on a glob is
    /// refused; a string is never `path:line`.
    #[test]
    fn attach_forms() {
        // A string: a file or glob, one file row.
        let e = AttachEntry::new(&AttachDecl::file("migrations/*.sql")).expect("ok");
        assert_eq!(e.kind(), &EntryKind::File);
        assert!(e.rows_per_file());
        // `a:1` is never line 1 of `a`: a string is a path or a glob, and wax
        // reserves `:`, so it is refused as a glob.
        assert!(matches!(
            AttachEntry::new(&AttachDecl::file("a:1")),
            Err(InvalidAttachEntry::Path(InvalidAttachPath {
                rule: crate::path::PathRule::Glob(_),
                ..
            }))
        ));

        // A fixed line of one file.
        let e = AttachEntry::new(&AttachDecl {
            line: Some(12),
            ..decl(&["fixtures.yaml"])
        })
        .expect("ok");
        assert_eq!(e.kind(), &EntryKind::Line(NonZeroU32::new(12).expect("12")));
        assert!(!e.rows_per_file());

        // A pattern: symbol rows; with `{symbols}`: file rows.
        let p = AttachEntry::new(&AttachDecl {
            pattern: Some(GO_TEST.into()),
            bind: bind(&[("test", "{symbol}")]),
            ..decl(&["a_test.go", "b_test.go"])
        })
        .expect("ok");
        assert!(matches!(p.kind(), EntryKind::Pattern(_)));
        assert!(!p.rows_per_file());
        let s = AttachEntry::new(&AttachDecl {
            pattern: Some(GO_TEST.into()),
            bind: bind(&[("test", "{symbols}")]),
            ..decl(&["a_test.go"])
        })
        .expect("ok");
        assert!(s.rows_per_file());
        // A bind with no pattern reads `{file}` only.
        let f = AttachEntry::new(&AttachDecl {
            bind: bind(&[("file", "{file}")]),
            ..decl(&["**/*.py"])
        })
        .expect("ok");
        assert!(f.rows_per_file());

        let refused = |d: AttachDecl| match AttachEntry::new(&d) {
            Err(InvalidAttachEntry::Entry(r)) => r,
            other => panic!("{d:?}: {other:?}"),
        };
        assert_eq!(
            refused(AttachDecl {
                line: Some(1),
                ..decl(&["*.sql"])
            }),
            EntryRule::LineOnGlob("*.sql".into())
        );
        assert_eq!(
            refused(AttachDecl {
                line: Some(1),
                ..decl(&["a", "b"])
            }),
            EntryRule::LineManyFiles(2)
        );
        assert_eq!(
            refused(AttachDecl {
                line: Some(0),
                ..decl(&["a"])
            }),
            EntryRule::LineZero
        );
        assert_eq!(
            refused(AttachDecl {
                line: Some(1),
                pattern: Some("x".into()),
                ..decl(&["a"])
            }),
            EntryRule::LineWithPattern
        );
        assert_eq!(
            refused(AttachDecl {
                line: Some(1),
                bind: bind(&[("f", "{file}")]),
                ..decl(&["a"])
            }),
            EntryRule::LineWithBind
        );
        assert_eq!(refused(decl(&[])), EntryRule::NoFiles);
        assert_eq!(
            refused(AttachDecl {
                bind: bind(&[("test", "{symbol}")]),
                ..decl(&["a"])
            }),
            EntryRule::NeedsCapture {
                key: "test".into(),
                no_pattern: true
            }
        );
        assert_eq!(
            refused(AttachDecl {
                pattern: Some("^func main".into()),
                bind: bind(&[("test", "{symbols}")]),
                ..decl(&["a"])
            }),
            EntryRule::NeedsCapture {
                key: "test".into(),
                no_pattern: false
            }
        );
        assert_eq!(
            refused(AttachDecl {
                pattern: Some(GO_TEST.into()),
                bind: bind(&[("a", "{symbol}"), ("b", "{symbols}")]),
                ..decl(&["a"])
            }),
            EntryRule::MixedSymbolSymbols
        );
        // A bad path, pattern or template is named as such.
        assert!(matches!(
            AttachEntry::new(&decl(&["ok", "../x"])),
            Err(InvalidAttachEntry::Path(_))
        ));
        assert!(matches!(
            AttachEntry::new(&AttachDecl {
                pattern: Some(r"\p{Bogus}".into()),
                ..decl(&["a"])
            }),
            Err(InvalidAttachEntry::Pattern(_))
        ));
        assert!(matches!(
            AttachEntry::new(&AttachDecl {
                pattern: Some(GO_TEST.into()),
                bind: bind(&[("t", "{line}")]),
                ..decl(&["a"])
            }),
            Err(InvalidAttachEntry::Template { .. })
        ));
    }
}
