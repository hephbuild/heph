use crate::engine::spec::EngineTargetSpec;
use hmodel::htmatcher::{MatchResult, Matcher};

/// Resolve a matcher against an unparsed [`TargetSpec`] and the annotations
/// `get` returned beside it. Lives in the engine (not `htmatcher`) because it
/// reads `TargetSpec`, an engine/provider type. `TreeOutputTo` shrugs here —
/// output paths are only known post-`parse` (see
/// [`crate::engine::matcher_target::match_target`]).
///
/// [`TargetSpec`]: crate::engine::provider::TargetSpec
pub fn match_spec(m: &Matcher, spec: &EngineTargetSpec) -> MatchResult {
    match m {
        Matcher::Addr(_) | Matcher::Package(_) | Matcher::PackagePrefix(_) => {
            m.matches_addr(&spec.addr)
        }
        Matcher::Label(label) => {
            if spec.labels.contains(label) {
                MatchResult::MatchYes
            } else {
                MatchResult::MatchNo
            }
        }
        // Whole string, case-sensitive. No spec has an empty driver, so
        // `driver("")` is No here.
        Matcher::Driver(driver) => {
            if spec.driver == *driver {
                MatchResult::MatchYes
            } else {
                MatchResult::MatchNo
            }
        }
        // Presence of the key, compared whole; the value is never read.
        Matcher::Annotation(key) => {
            if spec.annotations.contains_key(key) {
                MatchResult::MatchYes
            } else {
                MatchResult::MatchNo
            }
        }
        Matcher::Or(matchers) => MatchResult::any(matchers.iter().map(|m| match_spec(m, spec))),
        Matcher::And(matchers) => MatchResult::all(matchers.iter().map(|m| match_spec(m, spec))),
        Matcher::TreeOutputTo(_) => MatchResult::MatchShrug,
        Matcher::Not(m) => match_spec(m, spec).negate(),
    }
}

#[cfg(test)]
mod tests {
    use super::match_spec;
    use crate::engine::provider::{Annotations, TargetSpec};
    use crate::engine::spec::EngineTargetSpec;
    use hmodel::htaddr::Addr;
    use hmodel::htmatcher::{MatchResult, Matcher};
    use hmodel::htpkg::PkgBuf;
    use hcore::htvalue::Value;
    use std::collections::BTreeMap;

    fn spec(pkg: &str, name: &str, labels: &[&str]) -> EngineTargetSpec {
        spec_with_annotations(pkg, name, labels, &[])
    }

    fn spec_with_annotations(
        pkg: &str,
        name: &str,
        labels: &[&str],
        keys: &[&str],
    ) -> EngineTargetSpec {
        let annotations: Annotations = keys
            .iter()
            .map(|k| ((*k).to_string(), Value::Bool(true)))
            .collect();
        EngineTargetSpec::unregistered(
            TargetSpec {
                addr: Addr::new(PkgBuf::from(pkg), name.to_string(), BTreeMap::new()),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            annotations,
        )
    }

    /// `annotation_matcher`: presence of the whole key only — a prefix of a
    /// key, a longer key and a label of that name do not match.
    #[test]
    fn annotation_matcher() {
        let ann = |k: &str| Matcher::Annotation(k.to_string());
        let s = spec_with_annotations("p", "t", &["heph.source"], &["heph.source", "owner"]);
        assert_eq!(match_spec(&ann("heph.source"), &s), MatchResult::MatchYes);
        assert_eq!(match_spec(&ann("owner"), &s), MatchResult::MatchYes);
        assert_eq!(match_spec(&ann("heph.sourc"), &s), MatchResult::MatchNo);
        assert_eq!(match_spec(&ann("heph.source.x"), &s), MatchResult::MatchNo);
        assert_eq!(match_spec(&ann("HEPH.SOURCE"), &s), MatchResult::MatchNo);
        let bare = spec_with_annotations("p", "t", &["heph.source"], &[]);
        assert_eq!(match_spec(&ann("heph.source"), &bare), MatchResult::MatchNo);
        assert_eq!(
            match_spec(&Matcher::Not(Box::new(ann("heph.source"))), &bare),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn addr_yes() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Addr(s.addr.clone());
        assert_eq!(match_spec(&m, &s), MatchResult::MatchYes);
    }

    #[test]
    fn addr_no() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Addr(Addr::new(
            PkgBuf::from("foo/bar"),
            "other".to_string(),
            BTreeMap::new(),
        ));
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);
    }

    #[test]
    fn package_yes() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Package(PkgBuf::from("foo/bar"));
        assert_eq!(match_spec(&m, &s), MatchResult::MatchYes);
    }

    #[test]
    fn package_no() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Package(PkgBuf::from("foo/other"));
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);
    }

    #[test]
    fn package_prefix_yes() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::PackagePrefix(PkgBuf::from("foo"));
        assert_eq!(match_spec(&m, &s), MatchResult::MatchYes);
    }

    #[test]
    fn package_prefix_no() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::PackagePrefix(PkgBuf::from("other"));
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);
    }

    #[test]
    fn label_yes() {
        let s = spec("foo/bar", "baz", &["release"]);
        let m = Matcher::Label("release".to_string());
        assert_eq!(match_spec(&m, &s), MatchResult::MatchYes);
    }

    #[test]
    fn label_no() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Label("release".to_string());
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);
    }

    #[test]
    fn or_yes_short_circuits() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Or(vec![
            Matcher::Package(PkgBuf::from("foo/bar")),
            Matcher::Package(PkgBuf::from("other")),
        ]);
        assert_eq!(match_spec(&m, &s), MatchResult::MatchYes);
    }

    #[test]
    fn or_all_no() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Or(vec![
            Matcher::Package(PkgBuf::from("a")),
            Matcher::Package(PkgBuf::from("b")),
        ]);
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);
    }

    #[test]
    fn and_yes() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo/bar")),
            Matcher::PackagePrefix(PkgBuf::from("foo")),
        ]);
        assert_eq!(match_spec(&m, &s), MatchResult::MatchYes);
    }

    #[test]
    fn and_no_short_circuits() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo/bar")),
            Matcher::Package(PkgBuf::from("other")),
        ]);
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);
    }

    #[test]
    fn not_inverts() {
        let s = spec("foo/bar", "baz", &[]);
        let m = Matcher::Not(Box::new(Matcher::Package(PkgBuf::from("foo/bar"))));
        assert_eq!(match_spec(&m, &s), MatchResult::MatchNo);

        let m2 = Matcher::Not(Box::new(Matcher::Package(PkgBuf::from("other"))));
        assert_eq!(match_spec(&m2, &s), MatchResult::MatchYes);
    }

    #[test]
    fn tree_output_to_shrugs_on_spec() {
        let s = spec("foo/bar", "baz", &[]);
        assert_eq!(
            match_spec(&Matcher::TreeOutputTo(PkgBuf::from("foo/bar/gen")), &s),
            MatchResult::MatchShrug
        );
    }
}
