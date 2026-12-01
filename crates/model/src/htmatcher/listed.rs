use std::sync::Arc;

/// The longest driver name a listing may carry. A longer one is stored as
/// unknown: no real driver name is anywhere near it, and a value that large in
/// every entry of every package is not "cheap or absent".
pub const MAX_LISTED_DRIVER_LEN: usize = 256;

/// What `get` (labels, driver, the keys of the annotations beside the spec)
/// and the def's `parse` (`has_codegen`) give an addr, **if it resolves**,
/// under the `states` the `list` call received.
///
/// Every field is `None` (unknown) or `Some` (exact). There are no bounds: a
/// provider that cannot name a field exactly leaves it unknown, and that entry
/// takes the resolve-the-spec path.
///
/// A listing is a candidate set, so the facts are conditional on existence: a
/// provider may put facts on an entry `get` later declines. The engine trusts a
/// listed **No** (it drops the candidate without `get`) and treats a listed
/// **Yes** as a candidate whose existence is confirmed exactly as for any other.
/// One reader does not confirm it: listed labels also feed `heph inspect
/// labels` (unless `--exact`), which prints them without checking that the
/// target exists.
///
/// Normalized at construction — labels and annotation keys sorted and
/// deduplicated, an empty or
/// oversized driver stored as unknown — so equality is set equality and no
/// illegal value exists.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ListedFacts {
    labels: Option<Arc<[String]>>,
    driver: Option<Arc<str>>,
    has_codegen: Option<bool>,
    annotation_keys: Option<Arc<[String]>>,
}

/// Sorted and deduplicated, so equality is set equality.
fn string_set(values: impl IntoIterator<Item = impl Into<String>>) -> Arc<[String]> {
    let mut values: Vec<String> = values.into_iter().map(Into::into).collect();
    values.sort_unstable();
    values.dedup();
    values.into()
}

impl ListedFacts {
    /// Every field unknown.
    pub const UNKNOWN: Self = Self {
        labels: None,
        driver: None,
        has_codegen: None,
        annotation_keys: None,
    };

    /// The labels `get` returns for this addr, exactly. An empty set is "no
    /// labels", never unknown.
    pub fn with_labels(mut self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.labels = Some(string_set(labels));
        self
    }

    /// The keys of the annotations `get` returns beside this addr's spec,
    /// exactly. An empty set is "no annotations", never unknown.
    pub fn with_annotation_keys(
        mut self,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.annotation_keys = Some(string_set(keys));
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

    /// Sorted and deduplicated, when known.
    pub fn annotation_keys(&self) -> Option<&[String]> {
        self.annotation_keys.as_deref()
    }

    /// Whether every field is unknown. Destructured, so a new field cannot be
    /// left out.
    pub fn is_unknown(&self) -> bool {
        let Self {
            labels,
            driver,
            has_codegen,
            annotation_keys,
        } = self;
        labels.is_none() && driver.is_none() && has_codegen.is_none() && annotation_keys.is_none()
    }

    /// Two listings of one target reconciled: per field, the value when both
    /// know it and agree, unknown otherwise. Commutative and associative, so a
    /// fold over any number of listings is independent of their order.
    /// Destructured, so a new field cannot be left out.
    pub fn agree(&mut self, other: &Self) {
        let Self {
            labels,
            driver,
            has_codegen,
            annotation_keys,
        } = self;
        if *labels != other.labels {
            *labels = None;
        }
        if *driver != other.driver {
            *driver = None;
        }
        if *has_codegen != other.has_codegen {
            *has_codegen = None;
        }
        if *annotation_keys != other.annotation_keys {
            *annotation_keys = None;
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

    /// Annotation keys are a set whose empty value is known, and two listings
    /// with differing key sets agree to unknown.
    #[test]
    fn annotation_keys_are_a_known_set_and_merge() {
        let a = ListedFacts::default().with_annotation_keys(["heph.source", "a", "a"]);
        assert_eq!(
            a.annotation_keys(),
            Some(&["a".to_string(), "heph.source".to_string()][..])
        );
        let none = ListedFacts::default().with_annotation_keys(Vec::<String>::new());
        assert_eq!(none.annotation_keys(), Some(&[][..]));
        assert!(!none.is_unknown(), "known-empty is not unknown");
        assert_eq!(ListedFacts::default().annotation_keys(), None);

        let mut same = a.clone();
        same.agree(&ListedFacts::default().with_annotation_keys(["heph.source", "a"]));
        assert_eq!(same, a);
        let mut differ = a.clone();
        differ.agree(&ListedFacts::default().with_annotation_keys(["a"]));
        assert_eq!(differ.annotation_keys(), None);
        let mut with_unknown = a;
        with_unknown.agree(&ListedFacts::default());
        assert!(with_unknown.is_unknown());
    }

    /// C19: `has_codegen` merges like the other fields.
    #[test]
    fn has_codegen_merge() {
        let f = |c: Option<bool>| match c {
            Some(c) => ListedFacts::default().with_has_codegen(c),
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
        }
    }
}
