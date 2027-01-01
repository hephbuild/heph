use std::sync::{Arc, LazyLock};

/// The longest driver name that a listing may carry. A longer one is stored as
/// unknown. No real driver name is close to this limit, and a value that large in
/// every entry of every package would be expensive.
pub const MAX_LISTED_DRIVER_LEN: usize = 256;

/// What `get` (labels, driver) and the def's `parse` (`has_codegen`, `has_copy`) give an
/// addr, **if it resolves**, under the `states` the `list` call received.
///
/// Every field is `None` (unknown) or `Some` (exact). No field holds an
/// approximate value. A provider that does not know a field exactly leaves it
/// unknown, and the engine then resolves the spec of that entry.
///
/// A listing is a set of candidates, so a provider may put facts on an entry that
/// `get` later declines. The engine trusts a listed **No**: it drops the candidate
/// without `get`. After a listed **Yes**, it confirms that the target exists, as
/// for any other candidate. One reader does not confirm it: `heph inspect labels`
/// (unless `--exact`) prints listed labels without checking that the target
/// exists.
///
/// The `with_*` methods normalize the values. Labels are sorted and deduplicated, so
/// equality is set equality. An empty or oversized driver is stored as unknown,
/// so no illegal value exists.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ListedFacts {
    labels: Option<Arc<[String]>>,
    driver: Option<Arc<str>>,
    has_codegen: Option<bool>,
    has_copy: Option<bool>,
    attach_hint: Option<Arc<[String]>>,
    family: Option<bool>,
}

impl ListedFacts {
    /// Every field unknown.
    pub const UNKNOWN: Self = Self {
        labels: None,
        driver: None,
        has_codegen: None,
        has_copy: None,
        attach_hint: None,
        family: None,
    };

    /// The labels `get` returns for this addr, exactly. An empty set is "no
    /// labels", never unknown.
    pub fn with_labels(self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let mut labels: Vec<String> = labels.into_iter().map(Into::into).collect();
        labels.sort_unstable();
        labels.dedup();
        self.with_label_set(labels.into())
    }

    fn with_label_set(mut self, labels: Arc<[String]>) -> Self {
        self.labels = Some(labels);
        self
    }

    /// The driver `get` returns for this addr, exactly. An empty or oversized
    /// name is stored as unknown.
    pub fn with_driver(mut self, driver: impl Into<Arc<str>>) -> Self {
        let driver = driver.into();
        self.driver =
            (!driver.is_empty() && driver.len() <= MAX_LISTED_DRIVER_LEN).then_some(driver);
        self
    }

    /// Whether any path in the def's outputs has a codegen mode other than
    /// none. `support_files` don't count.
    pub fn with_has_codegen(mut self, has_codegen: bool) -> Self {
        self.has_codegen = Some(has_codegen);
        self
    }

    /// Whether any path in the def's outputs has the codegen mode `copy`. It
    /// adds something where `has_codegen` is unknown or true. A target that may
    /// rewrite tracked files but never writes a copy lists false. A target that
    /// does both lists true. Leave it out beside `has_codegen == false`, which
    /// already says that there is no copy. `support_files` don't count.
    pub fn with_has_copy(mut self, has_copy: bool) -> Self {
        self.has_copy = Some(has_copy);
        self
    }

    /// A set of globs that covers every file the target's `attach` entries can
    /// match. The engine trusts it: a file that no glob matches is never attached
    /// to this target. An empty set is "no attach entries", never unknown.
    ///
    /// Most targets in a listing have the empty set, so it is one shared `Arc`
    /// and allocates nothing per entry.
    pub fn with_attach_hint(mut self, hint: impl IntoIterator<Item = impl Into<String>>) -> Self {
        static NO_ATTACH_HINT: LazyLock<Arc<[String]>> = LazyLock::new(|| Arc::from([]));
        let mut hint: Vec<String> = hint.into_iter().map(Into::into).collect();
        self.attach_hint = Some(if hint.is_empty() {
            Arc::clone(&NO_ATTACH_HINT)
        } else {
            hint.sort_unstable();
            hint.dedup();
            hint.into()
        });
        self
    }

    /// Whether the target declares a required param. Such a target is a family,
    /// and a selection of several targets never runs it.
    pub fn with_family(mut self, family: bool) -> Self {
        self.family = Some(family);
        self
    }

    /// Sorted and deduplicated, when known.
    pub fn labels(&self) -> Option<&[String]> {
        self.labels.as_deref()
    }

    pub fn driver(&self) -> Option<&str> {
        self.driver.as_deref()
    }

    pub fn has_codegen(&self) -> Option<bool> {
        self.has_codegen
    }

    pub fn has_copy(&self) -> Option<bool> {
        self.has_copy
    }

    /// Sorted and deduplicated, when known.
    pub fn attach_hint(&self) -> Option<&[String]> {
        self.attach_hint.as_deref()
    }

    pub fn family(&self) -> Option<bool> {
        self.family
    }

    /// Whether any field is known.
    pub fn is_unknown(&self) -> bool {
        self.labels.is_none()
            && self.driver.is_none()
            && self.has_codegen.is_none()
            && self.has_copy.is_none()
            && self.attach_hint.is_none()
            && self.family.is_none()
    }

    /// Merge another listing of the same target into this one. A field keeps its
    /// value when both listings know it and agree, and is unknown otherwise. The
    /// merge is commutative and associative, so the order of the listings does
    /// not matter.
    pub fn agree(&mut self, other: &Self) {
        if self.labels != other.labels {
            self.labels = None;
        }
        if self.driver != other.driver {
            self.driver = None;
        }
        if self.has_codegen != other.has_codegen {
            self.has_codegen = None;
        }
        if self.has_copy != other.has_copy {
            self.has_copy = None;
        }
        if self.attach_hint != other.attach_hint {
            self.attach_hint = None;
        }
        if self.family != other.family {
            self.family = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_normalized_and_compared_as_a_set() {
        let a = ListedFacts::default().with_labels(["b", "a", "b"]);
        let b = ListedFacts::default().with_labels(["a", "b"]);
        assert_eq!(a, b);
        assert_eq!(a.labels(), Some(&["a".to_string(), "b".to_string()][..]));
    }

    #[test]
    fn empty_label_set_is_known() {
        let f = ListedFacts::default().with_labels(Vec::<String>::new());
        assert_eq!(f.labels(), Some(&[][..]));
        let one_empty = ListedFacts::default().with_labels([""]);
        assert_eq!(one_empty.labels(), Some(&[String::new()][..]));
    }

    #[test]
    fn empty_or_oversized_driver_is_unknown() {
        assert_eq!(ListedFacts::default().with_driver("").driver(), None);
        let long = "x".repeat(MAX_LISTED_DRIVER_LEN + 1);
        assert_eq!(ListedFacts::default().with_driver(long).driver(), None);
        let max = "x".repeat(MAX_LISTED_DRIVER_LEN);
        assert_eq!(
            ListedFacts::default().with_driver(max.as_str()).driver(),
            Some(max.as_str())
        );
    }

    /// `has_codegen` and `has_copy` merge like the other fields.
    #[test]
    fn has_codegen_and_has_copy_merge() {
        let f = |c: Option<bool>| match c {
            Some(c) => ListedFacts::default().with_has_codegen(c),
            None => ListedFacts::default(),
        };
        let copy = |c: Option<bool>| match c {
            Some(c) => ListedFacts::default().with_has_copy(c),
            None => ListedFacts::default(),
        };
        for (a, b, want) in [
            (Some(false), Some(false), Some(false)),
            (Some(true), Some(true), Some(true)),
            (Some(false), Some(true), None),
            (Some(false), None, None),
            (None, None, None),
        ] {
            let mut m = f(a);
            m.agree(&f(b));
            assert_eq!(m.has_codegen(), want, "{a:?} + {b:?}");
            let mut m = copy(a);
            m.agree(&copy(b));
            assert_eq!(m.has_copy(), want, "{a:?} + {b:?}");
            assert_eq!(m.has_codegen(), None);
        }
        assert!(!copy(Some(false)).is_unknown());
    }

    #[test]
    fn attach_hint_is_normalized_and_empty_is_known() {
        let a = ListedFacts::default().with_attach_hint(["b.go", "*.go", "b.go"]);
        assert_eq!(
            a.attach_hint(),
            Some(&["*.go".to_string(), "b.go".to_string()][..])
        );
        assert_eq!(a, ListedFacts::default().with_attach_hint(["*.go", "b.go"]));
        let none = ListedFacts::default().with_attach_hint(Vec::<String>::new());
        assert_eq!(none.attach_hint(), Some(&[][..]));
        assert!(!none.is_unknown());
        assert!(!ListedFacts::default().with_family(false).is_unknown());
    }

    /// Most targets in a listing have the empty hint, so it must not allocate for
    /// each entry.
    #[test]
    fn empty_attach_hint_is_shared() {
        let hint = |f: &ListedFacts| f.attach_hint.clone().expect("known");
        let a = ListedFacts::default().with_attach_hint(Vec::<String>::new());
        let b = ListedFacts::default().with_attach_hint(std::iter::empty::<&str>());
        assert!(Arc::ptr_eq(&hint(&a), &hint(&b)));
        let c = ListedFacts::default().with_attach_hint(["*.go"]);
        assert!(!Arc::ptr_eq(&hint(&a), &hint(&c)));
    }

    #[test]
    fn attach_hint_and_family_merge() {
        let mut m = ListedFacts::default()
            .with_attach_hint(["a.go"])
            .with_family(true);
        m.agree(
            &ListedFacts::default()
                .with_attach_hint(["a.go"])
                .with_family(true),
        );
        assert_eq!(m.attach_hint(), Some(&["a.go".to_string()][..]));
        assert_eq!(m.family(), Some(true));
        m.agree(
            &ListedFacts::default()
                .with_attach_hint(["b.go"])
                .with_family(false),
        );
        assert_eq!(m.attach_hint(), None);
        assert_eq!(m.family(), None);
        assert!(m.is_unknown());
    }
}
