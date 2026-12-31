use crate::htaddr::Addr;
use crate::htmatcher::ListedFacts;
use crate::htpkg::PkgBuf;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum MatchResult {
    MatchYes,
    MatchNo,
    MatchShrug,
}

impl MatchResult {
    /// The tri-state `Or`: Yes if any term is Yes, else Shrug if any shrugs,
    /// else No. With no terms it is No. Stops at the first Yes, so terms
    /// after it are never evaluated.
    pub fn any(terms: impl IntoIterator<Item = MatchResult>) -> MatchResult {
        let mut shrug = false;
        for term in terms {
            match term {
                MatchResult::MatchYes => return MatchResult::MatchYes,
                MatchResult::MatchShrug => shrug = true,
                MatchResult::MatchNo => {}
            }
        }
        if shrug {
            MatchResult::MatchShrug
        } else {
            MatchResult::MatchNo
        }
    }

    /// The tri-state `And`: No if any term is No, else Shrug if any shrugs,
    /// else Yes. With no terms it is Yes. Stops at the first No, so terms
    /// after it are never evaluated.
    pub fn all(terms: impl IntoIterator<Item = MatchResult>) -> MatchResult {
        let mut shrug = false;
        for term in terms {
            match term {
                MatchResult::MatchNo => return MatchResult::MatchNo,
                MatchResult::MatchShrug => shrug = true,
                MatchResult::MatchYes => {}
            }
        }
        if shrug {
            MatchResult::MatchShrug
        } else {
            MatchResult::MatchYes
        }
    }

    /// The tri-state `Not`: Yes and No swap, a shrug stays a shrug.
    pub fn negate(self) -> MatchResult {
        match self {
            MatchResult::MatchYes => MatchResult::MatchNo,
            MatchResult::MatchNo => MatchResult::MatchYes,
            MatchResult::MatchShrug => MatchResult::MatchShrug,
        }
    }
}

/// How a target's generated files reach the source tree, as `codegen(…)` in a
/// query names it.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum CodegenKind {
    /// Copied beside the sources.
    Copy,
    /// Written back over the tracked files, whether or not a failed run
    /// writes back too (`in_place` and `in_place_on_success`).
    InPlace,
}

impl CodegenKind {
    pub const ALL: [Self; 2] = [Self::Copy, Self::InPlace];

    /// The word a query uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::InPlace => "in_place",
        }
    }

    /// The kind [`as_str`](Self::as_str) spells `word`.
    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == word)
    }
}

impl std::fmt::Display for CodegenKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Matcher predicates over a target. `TreeOutputTo(pkg)` selects targets whose
/// codegen-tree outputs land inside (or contain) the package `pkg`. The
/// argument is a package path (e.g. `cmd/foo/gen`), **not** an output group
/// name. Resolution requires the target's `def` because the output paths and
/// their `codegen_tree` modes are only known after `Driver::parse`.
#[derive(Debug, PartialEq, Eq, Clone)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Matcher {
    Addr(Addr),
    Label(String),
    /// The spec's driver, compared whole and case-sensitively.
    Driver(String),
    Package(PkgBuf),
    PackagePrefix(PkgBuf),
    TreeOutputTo(PkgBuf),
    /// Targets with at least one output of this codegen kind. Needs the def, as
    /// `TreeOutputTo` does. The plugin protocol has no such matcher: a loaded
    /// plugin asks for it in the expression of a query target.
    Codegen(CodegenKind),
    Or(Vec<Matcher>),
    And(Vec<Matcher>),
    Not(Box<Matcher>),
}

impl Matcher {
    /// Whether package `pkg` can hold a match, decided from the package path
    /// alone, with no `list`, no `probe` and no spec or def resolution.
    ///
    /// The tri-state is about the *whole package*, not one target:
    /// - `MatchNo`: no addr in `pkg` can match, so the package can be skipped.
    /// - `MatchYes`: every addr in it matches.
    /// - `MatchShrug`: it depends on the individual target.
    ///
    /// Only `MatchNo` must be exact: callers use it to skip a package. Every
    /// arm that cannot decide shrugs, so an answer that includes too much
    /// costs time and never correctness.
    pub fn matches_pkg(&self, pkg: &PkgBuf) -> MatchResult {
        match self {
            // One addr of the package matches, never all of them.
            Matcher::Addr(a) => {
                if &a.package == pkg {
                    MatchResult::MatchShrug
                } else {
                    MatchResult::MatchNo
                }
            }
            // Labels, drivers and codegen kinds live on the target, not the package.
            Matcher::Label(_) | Matcher::Driver(_) | Matcher::Codegen(_) => MatchResult::MatchShrug,
            // Same reasoning as `matches_addr`: a codegen tree rooted at the
            // target's package can only reach packages on the same root path.
            Matcher::TreeOutputTo(matcher_pkg) => {
                if pkg.has_prefix(matcher_pkg) || matcher_pkg.has_prefix(pkg) {
                    MatchResult::MatchShrug
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::Package(p) => {
                if pkg == p {
                    MatchResult::MatchYes
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::PackagePrefix(prefix) => {
                if pkg.has_prefix(prefix) {
                    MatchResult::MatchYes
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::Or(matchers) => MatchResult::any(matchers.iter().map(|m| m.matches_pkg(pkg))),
            Matcher::And(matchers) => MatchResult::all(matchers.iter().map(|m| m.matches_pkg(pkg))),
            // Sound under the all/none reading: "no addr matches" negates to
            // "every addr matches", and vice versa.
            Matcher::Not(m) => m.matches_pkg(pkg).negate(),
        }
    }

    /// Whether `self` is the whole-graph selector `//...`: a `PackagePrefix`
    /// rooted at the empty package. Decided from the syntax alone: a composite
    /// that also selects everything (`//... || //a/...`) does not count.
    pub fn is_whole_graph(&self) -> bool {
        matches!(self, Matcher::PackagePrefix(p) if p.is_empty())
    }

    pub fn matches_addr(&self, addr: &Addr) -> MatchResult {
        self.matches_listed(addr, &ListedFacts::UNKNOWN)
    }

    /// Whether every node of `self` can be decided from an address alone. Then
    /// [`matches_addr`](Self::matches_addr) never shrugs, and selecting a
    /// target resolves nothing about it.
    ///
    /// [`Matcher::Label`], [`Matcher::Driver`], [`Matcher::TreeOutputTo`] and
    /// [`Matcher::Codegen`] cannot: a label set, a driver and a target's outputs
    /// only exist on its spec or def. Decided by node kind on the whole tree, so
    /// a composite of allowed kinds (`//a/... && !//b/...`) still counts.
    pub fn is_addr_only(&self) -> bool {
        match self {
            Matcher::Label(_)
            | Matcher::Driver(_)
            | Matcher::TreeOutputTo(_)
            | Matcher::Codegen(_) => false,
            Matcher::Or(terms) | Matcher::And(terms) => terms.iter().all(Matcher::is_addr_only),
            Matcher::Not(inner) => inner.is_addr_only(),
            Matcher::Addr(_) | Matcher::Package(_) | Matcher::PackagePrefix(_) => true,
        }
    }

    /// Whether `self` names `addr` outright: some [`Matcher::Addr`] equal to it,
    /// reached through `Or` and `And` but not through `Not`.
    ///
    /// This separates a target that the user asked for by name from one that a
    /// selection found. A named target that does not exist is the caller's
    /// error. A found candidate that does not exist is not an error, because a
    /// provider's listing is only a candidate set. Decided from the syntax
    /// alone: `!!//a:x` selects `//a:x` without naming it.
    pub fn names_addr(&self, addr: &Addr) -> bool {
        match self {
            Matcher::Addr(a) => a == addr,
            Matcher::Or(terms) | Matcher::And(terms) => terms.iter().any(|t| t.names_addr(addr)),
            Matcher::Not(_)
            | Matcher::Label(_)
            | Matcher::Driver(_)
            | Matcher::Package(_)
            | Matcher::PackagePrefix(_)
            | Matcher::TreeOutputTo(_)
            | Matcher::Codegen(_) => false,
        }
    }

    /// Whether `self` can select every target of a package, whatever the
    /// targets are: some branch of it is bounded only by package paths. `heph
    /// run` asks for `--dangerously-allow-all` before running such a selection.
    ///
    /// An address, a label, a driver and a codegen tree each name a deliberate
    /// set of targets, and an intersection with one of them is bounded by it
    /// (`//a/... && label(test)`). A package, a package prefix and a negation
    /// are not: `!label(slow)` is every target but a few. A codegen kind is not
    /// either: it selects every target that writes to the tree in that way, also
    /// one that a plugin adds to each package. A union is bounded
    /// only if each branch is. Decided from the syntax alone, so nothing
    /// resolves: `!!label(x)` and `//a:b || //a/...` count as unbounded.
    pub fn selects_whole_packages(&self) -> bool {
        match self {
            Matcher::Addr(_)
            | Matcher::Label(_)
            | Matcher::Driver(_)
            | Matcher::TreeOutputTo(_) => false,
            Matcher::Package(_)
            | Matcher::PackagePrefix(_)
            | Matcher::Codegen(_)
            | Matcher::Not(_) => true,
            Matcher::Or(terms) => terms.iter().any(Matcher::selects_whole_packages),
            Matcher::And(terms) => terms.iter().all(Matcher::selects_whole_packages),
        }
    }

    /// Whether evaluating `self` can read a listed fact. A walk merges listings
    /// only for such a matcher, because the merge costs an `Addr` clone and a
    /// map entry per candidate.
    pub fn reads_listed_facts(&self) -> bool {
        match self {
            Matcher::Label(_)
            | Matcher::Driver(_)
            | Matcher::TreeOutputTo(_)
            | Matcher::Codegen(_) => true,
            Matcher::Or(ms) | Matcher::And(ms) => ms.iter().any(Matcher::reads_listed_facts),
            Matcher::Not(m) => m.reads_listed_facts(),
            Matcher::Addr(_) | Matcher::Package(_) | Matcher::PackagePrefix(_) => false,
        }
    }

    /// [`matches_addr`](Self::matches_addr), plus the facts the providers'
    /// `list` reported for the target, merged across every lister of its name.
    ///
    /// A known field decides its arm instead of shrugging: `Label` and `Driver`
    /// decide Yes or No. `TreeOutputTo` and `Codegen` decide No from
    /// `has_codegen == false`. `has_copy` alone decides `codegen(copy)`.
    /// `codegen(in_place)` is a Yes when the target has codegen and none of it is
    /// a copy.
    /// With every field unknown it is exactly `matches_addr`. The facts are
    /// conditional on the target existing, so a Yes is a candidate and a No is
    /// final. `Not` needs no special case, since both are exact for this one
    /// target.
    pub fn matches_listed(&self, addr: &Addr, facts: &ListedFacts) -> MatchResult {
        match self {
            Matcher::Addr(a) => {
                if a == addr {
                    MatchResult::MatchYes
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::Label(l) => match facts.labels() {
                Some(labels) if labels.contains(l) => MatchResult::MatchYes,
                Some(_) => MatchResult::MatchNo,
                None => MatchResult::MatchShrug,
            },
            // Whole string, case-sensitive. A listed driver is never empty, so
            // `driver("")` is No against every known one.
            Matcher::Driver(d) => match facts.driver() {
                Some(driver) if driver == d => MatchResult::MatchYes,
                Some(_) => MatchResult::MatchNo,
                None => MatchResult::MatchShrug,
            },
            Matcher::TreeOutputTo(matcher_pkg) => {
                // A target with no codegen output writes no tree anywhere.
                if facts.has_codegen() == Some(false) {
                    return MatchResult::MatchNo;
                }
                // Cheap addr-only reject: the codegen tree of a target at pkg
                // `def_pkg` lands under `def_pkg`, so the matcher's package
                // and the target's package must lie on the same root path.
                // If neither is a prefix of the other, no output can match.
                // Otherwise we need the def to inspect output paths.
                if addr.package.has_prefix(matcher_pkg) || matcher_pkg.has_prefix(&addr.package) {
                    MatchResult::MatchShrug
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::Codegen(kind) => match (kind, facts.has_codegen(), facts.has_copy()) {
                (CodegenKind::Copy, Some(false), None) | (CodegenKind::Copy, _, Some(false)) => {
                    MatchResult::MatchNo
                }
                (CodegenKind::Copy, _, Some(true)) => MatchResult::MatchYes,
                (CodegenKind::InPlace, Some(false), _) => MatchResult::MatchNo,
                (CodegenKind::InPlace, Some(true), Some(false)) => MatchResult::MatchYes,
                // It is not known whether there is codegen of this kind. A target
                // with a copy can have `in_place` outputs too.
                (CodegenKind::Copy, Some(true) | None, None) | (CodegenKind::InPlace, _, _) => {
                    MatchResult::MatchShrug
                }
            },
            Matcher::Package(pkg) => {
                if &addr.package == pkg {
                    MatchResult::MatchYes
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::PackagePrefix(prefix) => {
                if addr.package.has_prefix(prefix) {
                    MatchResult::MatchYes
                } else {
                    MatchResult::MatchNo
                }
            }
            Matcher::Or(matchers) => {
                MatchResult::any(matchers.iter().map(|m| m.matches_listed(addr, facts)))
            }
            Matcher::And(matchers) => {
                MatchResult::all(matchers.iter().map(|m| m.matches_listed(addr, facts)))
            }
            Matcher::Not(m) => m.matches_listed(addr, facts).negate(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn addr(pkg: &str, name: &str) -> Addr {
        Addr::new(PkgBuf::from(pkg), name.to_string(), BTreeMap::new())
    }

    use MatchResult::{MatchNo as No, MatchShrug as Shrug, MatchYes as Yes};

    #[test]
    fn any_is_the_tri_state_or() {
        assert_eq!(MatchResult::any([]), No, "empty Or");
        assert_eq!(MatchResult::any([No, No]), No);
        assert_eq!(MatchResult::any([No, Shrug, No]), Shrug);
        assert_eq!(MatchResult::any([Shrug, Yes]), Yes);
        assert_eq!(MatchResult::any([No, Yes, Shrug]), Yes);
    }

    #[test]
    fn all_is_the_tri_state_and() {
        assert_eq!(MatchResult::all([]), Yes, "empty And");
        assert_eq!(MatchResult::all([Yes, Yes]), Yes);
        assert_eq!(MatchResult::all([Yes, Shrug, Yes]), Shrug);
        assert_eq!(MatchResult::all([Shrug, No]), No);
        assert_eq!(MatchResult::all([Yes, No, Shrug]), No);
    }

    /// `any` stops at the first Yes and `all` at the first No: a term after
    /// it is never evaluated, so a cheap first term can save the costly ones.
    #[test]
    fn any_and_all_short_circuit() {
        let mut evaluated = 0;
        let got = MatchResult::any([Shrug, Yes, No, No].into_iter().inspect(|_| evaluated += 1));
        assert_eq!((got, evaluated), (Yes, 2));

        let mut evaluated = 0;
        let got = MatchResult::all(
            [Shrug, No, Yes, Yes]
                .into_iter()
                .inspect(|_| evaluated += 1),
        );
        assert_eq!((got, evaluated), (No, 2));

        // A shrug never stops the fold: a later term can still decide.
        let mut evaluated = 0;
        let got = MatchResult::any([Shrug, No, Shrug].into_iter().inspect(|_| evaluated += 1));
        assert_eq!((got, evaluated), (Shrug, 3));
    }

    /// Only the literal `//...` is the whole graph; a narrower prefix, an
    /// exact root package, or a composite holding `//...` is not.
    #[test]
    fn is_whole_graph_is_only_the_root_prefix() {
        let root = Matcher::PackagePrefix(PkgBuf::from(""));
        assert!(root.is_whole_graph());
        assert!(!Matcher::PackagePrefix(PkgBuf::from("a")).is_whole_graph());
        assert!(!Matcher::Package(PkgBuf::from("")).is_whole_graph());
        assert!(!Matcher::Or(vec![root.clone()]).is_whole_graph());
        assert!(!Matcher::Not(Box::new(root)).is_whole_graph());
    }

    /// The expressions for which `heph run` asks for `--dangerously-allow-all`.
    /// One bounded only by package paths, or by a negation, selects whole
    /// packages. An address, label, driver or codegen tree anywhere in a
    /// conjunction bounds it.
    #[test]
    fn selects_whole_packages_by_expression() {
        let cases = [
            ("//some/pkg", true),
            ("//some/...", true),
            ("//...", true),
            (".", true),
            ("//a/... && !//a/vendor/...", true),
            ("//a/... && //a/b/...", true),
            ("!label(slow)", true),
            ("//a/... && !label(slow)", true),
            ("//a:b || //c", true),
            ("label(test) || //c/...", true),
            // Decided from the syntax alone: a double negation is not reduced.
            ("!!label(x)", true),
            ("//pkg && !//pkg:x", true),
            // A driver names a class of target, as a label does.
            ("driver(exec)", false),
            ("//a:b", false),
            ("//a:b || //c:d", false),
            ("label(test)", false),
            ("//a/... && label(test)", false),
            ("//... && !//vendor/... && label(test)", false),
            ("//a/... && driver(exec)", false),
            // A codegen kind is as broad as the packages it is looked for in.
            ("codegen(in_place)", true),
            ("codegen(copy)", true),
            ("codegen(in_place) && //a/...", true),
            ("codegen(in_place) && label(gen)", false),
            ("//a/... && !codegen(in_place)", true),
            ("tree_output(gen)", false),
            ("(//a/... || //b/...) && tree_output(gen)", false),
            ("label(test) && !label(slow)", false),
            ("//a/... && (label(x) || //b:c)", false),
        ];
        for (expr, want) in cases {
            let m = crate::htquery::parse(expr, &PkgBuf::from("p")).expect(expr);
            assert_eq!(m.selects_whole_packages(), want, "{expr}");
        }
    }

    #[test]
    fn negate_swaps_yes_and_no_and_keeps_a_shrug() {
        assert_eq!(Yes.negate(), No);
        assert_eq!(No.negate(), Yes);
        assert_eq!(Shrug.negate(), Shrug);
    }

    #[test]
    fn addr_exact_match() {
        let a = addr("foo/bar", "baz");
        assert_eq!(
            Matcher::Addr(a.clone()).matches_addr(&a),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn addr_no_match() {
        let a = addr("foo/bar", "baz");
        let b = addr("foo/bar", "qux");
        assert_eq!(Matcher::Addr(a).matches_addr(&b), MatchResult::MatchNo);
    }

    #[test]
    fn only_label_driver_and_tree_output_are_not_addr_only() {
        // Decided by node kind over the whole tree. `clean` and `labels` rely
        // on this to skip resolution for every matcher made only of addresses
        // and package patterns.
        let everything = Matcher::PackagePrefix(PkgBuf::from(""));
        assert!(everything.is_addr_only());
        assert!(Matcher::Addr(addr("", "t")).is_addr_only());
        assert!(
            Matcher::And(vec![
                everything.clone(),
                Matcher::Not(Box::new(Matcher::PackagePrefix(PkgBuf::from("vendor")))),
            ])
            .is_addr_only()
        );

        assert!(!Matcher::Label("test".to_string()).is_addr_only());
        assert!(!Matcher::TreeOutputTo(PkgBuf::from("gen")).is_addr_only());
        assert!(!Matcher::Driver("bash".to_string()).is_addr_only());
        // Nested under any combinator, it still needs the target.
        assert!(!Matcher::Not(Box::new(Matcher::Label("test".to_string()))).is_addr_only());
        assert!(!Matcher::And(vec![everything, Matcher::Label("test".to_string())]).is_addr_only());
    }

    #[test]
    fn label_always_shrugs() {
        let a = addr("foo/bar", "baz");
        assert_eq!(
            Matcher::Label("my_label".to_string()).matches_addr(&a),
            MatchResult::MatchShrug
        );
    }

    /// Listed labels decide `Label` and every combinator over it; without them
    /// each case shrugs exactly as `matches_addr` does.
    #[test]
    fn label_matcher_decides_from_listed_labels() {
        use MatchResult::{MatchNo as No, MatchShrug as Shrug, MatchYes as Yes};
        let a = addr("foo/bar", "baz");
        let label = |l: &str| Matcher::Label(l.to_string());
        let tree = Matcher::TreeOutputTo(PkgBuf::from("foo"));
        let listed = ListedFacts::default().with_labels(["test", "go-test"]);
        let unknown = ListedFacts::default();
        let empty = ListedFacts::default().with_labels(Vec::<String>::new());

        let cases = [
            (label("test"), Yes, Shrug),
            (label("lint"), No, Shrug),
            // Exact label, not a prefix or substring of one.
            (label("tes"), No, Shrug),
            (label("go-test-race"), No, Shrug),
            (
                Matcher::And(vec![label("test"), label("go-test")]),
                Yes,
                Shrug,
            ),
            (Matcher::And(vec![label("test"), label("lint")]), No, Shrug),
            (
                Matcher::Or(vec![label("lint"), label("go-test")]),
                Yes,
                Shrug,
            ),
            (Matcher::Or(vec![label("lint"), label("fix")]), No, Shrug),
            (Matcher::Not(Box::new(label("test"))), No, Shrug),
            (Matcher::Not(Box::new(label("lint"))), Yes, Shrug),
            // A def-level predicate still shrugs; the label half only decides
            // when it settles the combinator alone.
            (
                Matcher::And(vec![label("test"), tree.clone()]),
                Shrug,
                Shrug,
            ),
            (Matcher::And(vec![label("lint"), tree.clone()]), No, Shrug),
            (Matcher::Or(vec![label("test"), tree]), Yes, Shrug),
            // The addr half still decides on its own.
            (
                Matcher::And(vec![label("test"), Matcher::Package(PkgBuf::from("x"))]),
                No,
                No,
            ),
        ];
        for (m, with, without) in cases {
            assert_eq!(m.matches_listed(&a, &listed), with, "{m:?} listed");
            assert_eq!(m.matches_listed(&a, &unknown), without, "{m:?} unlisted");
            assert_eq!(m.matches_addr(&a), without, "{m:?} addr-only");
        }
        // Known and empty is a decision, not a shrug.
        assert_eq!(label("test").matches_listed(&a, &empty), No);
    }

    fn facts(labels: Option<&[&str]>, driver: Option<&str>, codegen: Option<bool>) -> ListedFacts {
        let mut f = ListedFacts::default();
        if let Some(l) = labels {
            f = f.with_labels(l.iter().copied());
        }
        if let Some(d) = driver {
            f = f.with_driver(d);
        }
        if let Some(c) = codegen {
            f = f.with_has_codegen(c);
        }
        f
    }

    fn driver(d: &str) -> Matcher {
        Matcher::Driver(d.to_string())
    }

    fn label(l: &str) -> Matcher {
        Matcher::Label(l.to_string())
    }

    fn not(m: Matcher) -> Matcher {
        Matcher::Not(Box::new(m))
    }

    /// A driver is compared whole and case-sensitively, never by prefix.
    #[test]
    fn driver_compares_whole_string() {
        use MatchResult::{MatchNo as No, MatchShrug as Shrug, MatchYes as Yes};
        let a = addr("pkg", "lib");
        let f = facts(Some(&[]), Some("go_compile"), Some(false));
        assert_eq!(driver("go_compile").matches_listed(&a, &f), Yes);
        assert_eq!(driver("go").matches_listed(&a, &f), No);
        assert_eq!(driver("GO_COMPILE").matches_listed(&a, &f), No);
        assert_eq!(driver("go_compile_x").matches_listed(&a, &f), No);
        let bash = facts(None, Some("bash"), None);
        assert_eq!(driver("Bash").matches_listed(&a, &bash), No);
        assert_eq!(
            driver("bash").matches_listed(&a, &ListedFacts::UNKNOWN),
            Shrug
        );
        // Labels too: `test` is not a prefix match for `test-race`.
        let race = facts(Some(&["test-race"]), None, None);
        assert_eq!(label("test").matches_listed(&a, &race), No);
    }

    /// A listed `""` is an unknown driver, so `driver("")` shrugs there. It is
    /// No against every known driver.
    #[test]
    fn driver_empty_matches_nothing() {
        use MatchResult::{MatchNo as No, MatchShrug as Shrug};
        let a = addr("pkg", "lib");
        let listed_empty = ListedFacts::default().with_driver("");
        assert_eq!(listed_empty.driver(), None);
        assert_eq!(driver("").matches_listed(&a, &listed_empty), Shrug);
        assert_eq!(
            driver("").matches_listed(&a, &facts(None, Some("bash"), None)),
            No
        );
        // `label("")` is an exact compare: a listed `[""]` has it.
        let empty_label = facts(Some(&[""]), None, None);
        assert_eq!(
            label("").matches_listed(&a, &empty_label),
            MatchResult::MatchYes
        );
        assert_eq!(
            label("").matches_listed(&a, &facts(Some(&[]), None, None)),
            No
        );
    }

    /// `has_codegen == false` is a No. With any other value the addr check
    /// decides, then the def. Never a Yes.
    #[test]
    fn tree_output_to_reads_has_codegen() {
        use MatchResult::{MatchNo as No, MatchShrug as Shrug};
        let a = addr("pkg", "lib");
        let m = Matcher::TreeOutputTo(PkgBuf::from(""));
        assert_eq!(m.matches_listed(&a, &facts(None, None, Some(false))), No);
        assert_eq!(m.matches_listed(&a, &facts(None, None, Some(true))), Shrug);
        assert_eq!(m.matches_listed(&a, &ListedFacts::UNKNOWN), Shrug);
        // The addr check still says No on its own.
        let far = Matcher::TreeOutputTo(PkgBuf::from("other"));
        assert_eq!(far.matches_listed(&a, &facts(None, None, Some(true))), No);
    }

    /// Every row of (kind, `has_codegen`, `has_copy`), and its `Not`.
    #[test]
    fn codegen_reads_has_codegen_and_has_copy() {
        use MatchResult::{MatchNo as No, MatchShrug as Shrug, MatchYes as Yes};
        let a = addr("pkg", "lib");
        for (has_codegen, has_copy, copy, in_place) in [
            (None, None, Shrug, Shrug),
            (None, Some(false), No, Shrug),
            (None, Some(true), Yes, Shrug),
            (Some(false), None, No, No),
            (Some(false), Some(false), No, No),
            // A listing that contradicts itself: `heph validate` reports it.
            (Some(false), Some(true), Yes, No),
            (Some(true), None, Shrug, Shrug),
            (Some(true), Some(false), No, Yes),
            // There may be `in_place` paths beside the copies.
            (Some(true), Some(true), Yes, Shrug),
        ] {
            let mut f = facts(None, None, has_codegen);
            if let Some(has_copy) = has_copy {
                f = f.with_has_copy(has_copy);
            }
            for (kind, want) in [(CodegenKind::Copy, copy), (CodegenKind::InPlace, in_place)] {
                let m = Matcher::Codegen(kind);
                assert_eq!(m.matches_listed(&a, &f), want, "{m:?} {f:?}");
                assert_eq!(not(m).matches_listed(&a, &f), want.negate(), "{f:?}");
            }
        }
    }

    /// `And`, `Or` and `Not` combine the tri-state answers for each entry,
    /// empty combinators included.
    #[test]
    fn boolean_folds_over_listed_facts() {
        use MatchResult::{MatchNo as No, MatchShrug as Shrug, MatchYes as Yes};
        let a = addr("pkg", "x");
        let lib = facts(Some(&[]), Some("go_compile"), Some(false));
        let test = facts(Some(&["test", "go-test"]), Some("exec"), Some(false));
        let format = facts(Some(&["format", "fix"]), Some("go_format"), None);
        let test_labels_unknown = facts(None, Some("exec"), Some(false));
        let lib_driver_unknown = facts(Some(&[]), None, Some(false));

        let c11 = Matcher::And(vec![label("test"), driver("exec")]);
        assert_eq!(c11.matches_listed(&a, &test), Yes);
        assert_eq!(c11.matches_listed(&a, &lib), No);
        assert_eq!(c11.matches_listed(&a, &format), No);
        // The driver matches, but the unknown labels leave the `And` open.
        assert_eq!(c11.matches_listed(&a, &test_labels_unknown), Shrug);
        let c13 = Matcher::Or(vec![label("deploy"), driver("credential")]);
        for f in [&lib, &test, &format] {
            assert_eq!(c13.matches_listed(&a, f), No);
        }
        let c14 = not(label("test"));
        assert_eq!(c14.matches_listed(&a, &lib), Yes);
        assert_eq!(c14.matches_listed(&a, &format), Yes);
        assert_eq!(c14.matches_listed(&a, &test), No);
        let c15 = not(driver("credential"));
        assert_eq!(c15.matches_listed(&a, &lib_driver_unknown), Shrug);
        assert_eq!(c15.matches_listed(&a, &test), Yes);

        assert_eq!(Matcher::And(vec![]).matches_listed(&a, &lib), Yes);
        assert_eq!(Matcher::Or(vec![]).matches_listed(&a, &lib), No);
        assert_eq!(not(Matcher::And(vec![])).matches_listed(&a, &lib), No);
    }

    /// Only an `Addr` naming this very addr, outside any `Not`, names it: a
    /// package selection, a near-miss name and a negation each select without
    /// naming.
    #[test]
    fn names_addr_only_for_an_addr_named_outright() {
        let a = addr("pkg", "x");
        let named = [
            Matcher::Addr(a.clone()),
            Matcher::Or(vec![
                Matcher::PackagePrefix(PkgBuf::from("")),
                Matcher::Addr(a.clone()),
            ]),
            Matcher::And(vec![
                Matcher::Package(PkgBuf::from("pkg")),
                Matcher::Addr(a.clone()),
            ]),
        ];
        for m in named {
            assert!(m.names_addr(&a), "{m:?}");
        }
        let unnamed = [
            Matcher::Package(PkgBuf::from("pkg")),
            Matcher::PackagePrefix(PkgBuf::from("")),
            Matcher::Addr(addr("pkg", "xx")),
            Matcher::Addr(addr("pkg/sub", "x")),
            label("x"),
            not(not(Matcher::Addr(a.clone()))),
            Matcher::Or(vec![]),
        ];
        for m in unnamed {
            assert!(!m.names_addr(&a), "{m:?}");
        }
    }

    /// Only a matcher with an arm that reads facts makes the walk merge
    /// listings.
    #[test]
    fn fact_free_matcher_reads_no_facts() {
        let a = addr("pkg", "x");
        for m in [
            Matcher::PackagePrefix(PkgBuf::from("")),
            Matcher::Package(PkgBuf::from("pkg")),
            Matcher::Addr(a.clone()),
            not(Matcher::And(vec![Matcher::Addr(a.clone())])),
        ] {
            assert!(!m.reads_listed_facts(), "{m:?}");
        }
        for m in [
            label("x"),
            driver("x"),
            Matcher::TreeOutputTo(PkgBuf::from("")),
            not(Matcher::Or(vec![Matcher::Addr(a.clone()), driver("x")])),
        ] {
            assert!(m.reads_listed_facts(), "{m:?}");
        }
    }

    /// The same recursion as `matches_pkg`: a matcher nested 1,000 deep
    /// evaluates without a special bound.
    #[test]
    fn deeply_nested_matcher_evaluates() {
        let a = addr("pkg", "x");
        let mut m = label("test");
        for _ in 0..1_000 {
            m = not(m);
        }
        let f = facts(Some(&["test"]), None, None);
        assert_eq!(m.matches_listed(&a, &f), MatchResult::MatchYes);
        assert_eq!(m.matches_pkg(&PkgBuf::from("pkg")), MatchResult::MatchShrug);
    }

    #[test]
    fn package_match() {
        let a = addr("foo/bar", "baz");
        assert_eq!(
            Matcher::Package(PkgBuf::from("foo/bar")).matches_addr(&a),
            MatchResult::MatchYes
        );
        assert_eq!(
            Matcher::Package(PkgBuf::from("foo")).matches_addr(&a),
            MatchResult::MatchNo
        );
    }

    #[test]
    fn package_prefix_match() {
        let a = addr("foo/bar/baz", "t");
        assert_eq!(
            Matcher::PackagePrefix(PkgBuf::from("foo/bar")).matches_addr(&a),
            MatchResult::MatchYes
        );
        assert_eq!(
            Matcher::PackagePrefix(PkgBuf::from("foo/ba")).matches_addr(&a),
            MatchResult::MatchNo
        );
        assert_eq!(
            Matcher::PackagePrefix(PkgBuf::from("")).matches_addr(&a),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn or_yes_if_any_yes() {
        let a = addr("foo/bar", "t");
        let m = Matcher::Or(vec![
            Matcher::Package(PkgBuf::from("other")),
            Matcher::Package(PkgBuf::from("foo/bar")),
        ]);
        assert_eq!(m.matches_addr(&a), MatchResult::MatchYes);
    }

    #[test]
    fn or_no_if_all_no() {
        let a = addr("foo/bar", "t");
        let m = Matcher::Or(vec![
            Matcher::Package(PkgBuf::from("a")),
            Matcher::Package(PkgBuf::from("b")),
        ]);
        assert_eq!(m.matches_addr(&a), MatchResult::MatchNo);
    }

    #[test]
    fn or_shrug_if_no_yes_but_some_shrug() {
        let a = addr("foo/bar", "t");
        let m = Matcher::Or(vec![
            Matcher::Package(PkgBuf::from("other")),
            Matcher::Label("lbl".to_string()),
        ]);
        assert_eq!(m.matches_addr(&a), MatchResult::MatchShrug);
    }

    #[test]
    fn and_yes_if_all_yes() {
        let a = addr("foo/bar", "t");
        let m = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo/bar")),
            Matcher::PackagePrefix(PkgBuf::from("foo")),
        ]);
        assert_eq!(m.matches_addr(&a), MatchResult::MatchYes);
    }

    #[test]
    fn and_no_if_any_no() {
        let a = addr("foo/bar", "t");
        let m = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo/bar")),
            Matcher::Package(PkgBuf::from("other")),
        ]);
        assert_eq!(m.matches_addr(&a), MatchResult::MatchNo);
    }

    #[test]
    fn and_shrug_if_no_no_but_some_shrug() {
        let a = addr("foo/bar", "t");
        let m = Matcher::And(vec![
            Matcher::Package(PkgBuf::from("foo/bar")),
            Matcher::Label("lbl".to_string()),
        ]);
        assert_eq!(m.matches_addr(&a), MatchResult::MatchShrug);
    }

    #[test]
    fn not_flips() {
        let a = addr("foo/bar", "t");
        assert_eq!(
            Matcher::Not(Box::new(Matcher::Package(PkgBuf::from("foo/bar")))).matches_addr(&a),
            MatchResult::MatchNo
        );
        assert_eq!(
            Matcher::Not(Box::new(Matcher::Package(PkgBuf::from("other")))).matches_addr(&a),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn not_shrug_stays_shrug() {
        let a = addr("foo/bar", "t");
        assert_eq!(
            Matcher::Not(Box::new(Matcher::Label("lbl".to_string()))).matches_addr(&a),
            MatchResult::MatchShrug
        );
    }

    #[test]
    fn exclude_composition_drops_specific_addr_in_package() {
        // Mirrors the CLI -e contract: `And([Package(p), Not(Addr(a))])`
        // includes targets in p but excludes a specifically.
        let pkg = PkgBuf::from("foo");
        let bad = addr("foo", "bad");
        let good = addr("foo", "good");
        let outside = addr("other", "good");

        let m = Matcher::And(vec![
            Matcher::Package(pkg),
            Matcher::Not(Box::new(Matcher::Addr(bad.clone()))),
        ]);

        assert_eq!(m.matches_addr(&bad), MatchResult::MatchNo);
        assert_eq!(m.matches_addr(&good), MatchResult::MatchYes);
        assert_eq!(m.matches_addr(&outside), MatchResult::MatchNo);
    }

    #[test]
    fn tree_output_to_addr_shrugs_when_packages_overlap() {
        // Matcher pkg `foo/gen` and a target at pkg `foo` may or may not
        // match: only the def has the output paths.
        let a = addr("foo", "bar");
        assert_eq!(
            Matcher::TreeOutputTo(PkgBuf::from("foo/gen")).matches_addr(&a),
            MatchResult::MatchShrug
        );
        // matcher pkg under target's pkg: also possible.
        assert_eq!(
            Matcher::TreeOutputTo(PkgBuf::from("foo")).matches_addr(&a),
            MatchResult::MatchShrug
        );
    }

    #[test]
    fn tree_output_to_addr_no_when_packages_unrelated() {
        // matcher pkg `bar` cannot be reached by codegen of target at `foo`.
        let a = addr("foo", "bar");
        assert_eq!(
            Matcher::TreeOutputTo(PkgBuf::from("bar")).matches_addr(&a),
            MatchResult::MatchNo
        );
    }

    fn pkg(s: &str) -> PkgBuf {
        PkgBuf::from(s)
    }

    #[test]
    fn pkg_package_and_prefix_decide_outright() {
        assert_eq!(
            Matcher::Package(pkg("foo/bar")).matches_pkg(&pkg("foo/bar")),
            MatchResult::MatchYes
        );
        assert_eq!(
            Matcher::Package(pkg("foo/bar")).matches_pkg(&pkg("foo")),
            MatchResult::MatchNo
        );
        assert_eq!(
            Matcher::PackagePrefix(pkg("foo")).matches_pkg(&pkg("foo/bar")),
            MatchResult::MatchYes
        );
        assert_eq!(
            Matcher::PackagePrefix(pkg("foo")).matches_pkg(&pkg("foobar")),
            MatchResult::MatchNo
        );
        assert_eq!(
            Matcher::PackagePrefix(pkg("")).matches_pkg(&pkg("anything")),
            MatchResult::MatchYes
        );
    }

    #[test]
    fn pkg_addr_prunes_every_other_package() {
        let m = Matcher::Addr(addr("foo/bar", "baz"));
        // Its own package holds one match out of possibly many targets.
        assert_eq!(m.matches_pkg(&pkg("foo/bar")), MatchResult::MatchShrug);
        // No other package can hold it, not even a parent or child package.
        assert_eq!(m.matches_pkg(&pkg("foo")), MatchResult::MatchNo);
        assert_eq!(m.matches_pkg(&pkg("foo/bar/deep")), MatchResult::MatchNo);
        assert_eq!(m.matches_pkg(&pkg("other")), MatchResult::MatchNo);
    }

    #[test]
    fn pkg_label_shrugs_everywhere() {
        assert_eq!(
            Matcher::Label("lint".to_string()).matches_pkg(&pkg("foo")),
            MatchResult::MatchShrug
        );
    }

    #[test]
    fn pkg_and_prunes_on_the_deciding_arm() {
        // For `label(lint) && //foo/...` the label arm can never prune. The
        // package arm must still prune the whole graph outside `foo`,
        // whichever arm is written first.
        let m = Matcher::And(vec![
            Matcher::Label("lint".to_string()),
            Matcher::PackagePrefix(pkg("foo")),
        ]);
        assert_eq!(m.matches_pkg(&pkg("bar")), MatchResult::MatchNo);
        assert_eq!(m.matches_pkg(&pkg("foo/deep")), MatchResult::MatchShrug);

        let flipped = Matcher::And(vec![
            Matcher::PackagePrefix(pkg("foo")),
            Matcher::Label("lint".to_string()),
        ]);
        assert_eq!(flipped.matches_pkg(&pkg("bar")), MatchResult::MatchNo);
        assert_eq!(
            flipped.matches_pkg(&pkg("foo/deep")),
            MatchResult::MatchShrug
        );
    }

    #[test]
    fn pkg_and_yes_only_when_every_arm_is_yes() {
        let m = Matcher::And(vec![
            Matcher::PackagePrefix(pkg("foo")),
            Matcher::Package(pkg("foo/bar")),
        ]);
        assert_eq!(m.matches_pkg(&pkg("foo/bar")), MatchResult::MatchYes);
        assert_eq!(m.matches_pkg(&pkg("foo/other")), MatchResult::MatchNo);
    }

    #[test]
    fn pkg_or_keeps_the_union() {
        let m = Matcher::Or(vec![
            Matcher::PackagePrefix(pkg("foo")),
            Matcher::PackagePrefix(pkg("bar")),
        ]);
        assert_eq!(m.matches_pkg(&pkg("foo/x")), MatchResult::MatchYes);
        assert_eq!(m.matches_pkg(&pkg("bar/y")), MatchResult::MatchYes);
        assert_eq!(m.matches_pkg(&pkg("baz")), MatchResult::MatchNo);

        // One unknowable arm makes the whole union unknowable, never prunable.
        let with_label = Matcher::Or(vec![
            Matcher::PackagePrefix(pkg("foo")),
            Matcher::Label("lint".to_string()),
        ]);
        assert_eq!(with_label.matches_pkg(&pkg("baz")), MatchResult::MatchShrug);
    }

    #[test]
    fn pkg_not_inverts_all_and_none() {
        // `!//foo/...` prunes exactly the foo subtree.
        let m = Matcher::Not(Box::new(Matcher::PackagePrefix(pkg("foo"))));
        assert_eq!(m.matches_pkg(&pkg("foo/x")), MatchResult::MatchNo);
        assert_eq!(m.matches_pkg(&pkg("bar")), MatchResult::MatchYes);

        // `!label(x)` is still per-target, so it prunes nothing.
        let l = Matcher::Not(Box::new(Matcher::Label("x".to_string())));
        assert_eq!(l.matches_pkg(&pkg("foo")), MatchResult::MatchShrug);

        // `!//foo:bar` must NOT prune `foo`: the package's other targets match.
        let a = Matcher::Not(Box::new(Matcher::Addr(addr("foo", "bar"))));
        assert_eq!(a.matches_pkg(&pkg("foo")), MatchResult::MatchShrug);
        assert_eq!(a.matches_pkg(&pkg("other")), MatchResult::MatchYes);
    }

    #[test]
    fn pkg_tree_output_to_keeps_the_whole_root_path() {
        let m = Matcher::TreeOutputTo(pkg("foo/gen"));
        // A target in an ancestor package can codegen down into `foo/gen`.
        assert_eq!(m.matches_pkg(&pkg("foo")), MatchResult::MatchShrug);
        assert_eq!(m.matches_pkg(&pkg("foo/gen/deep")), MatchResult::MatchShrug);
        assert_eq!(m.matches_pkg(&pkg("bar")), MatchResult::MatchNo);
    }

    #[test]
    fn pkg_never_prunes_a_package_holding_an_addr_level_match() {
        // Exhaustive consistency check: if any addr in a package matches,
        // `matches_pkg` must not answer MatchNo for that package.
        let pkgs = ["", "foo", "foo/bar", "foo/bar/baz", "other"];
        let names = ["a", "b"];
        let matchers = vec![
            Matcher::Addr(addr("foo/bar", "a")),
            Matcher::Label("l".to_string()),
            Matcher::Package(pkg("foo/bar")),
            Matcher::PackagePrefix(pkg("foo")),
            Matcher::TreeOutputTo(pkg("foo/bar")),
            Matcher::And(vec![
                Matcher::Label("l".to_string()),
                Matcher::PackagePrefix(pkg("foo")),
            ]),
            Matcher::Or(vec![
                Matcher::Package(pkg("other")),
                Matcher::Addr(addr("foo", "b")),
            ]),
            Matcher::Not(Box::new(Matcher::Addr(addr("foo", "a")))),
            Matcher::Not(Box::new(Matcher::PackagePrefix(pkg("foo")))),
            Matcher::And(vec![
                Matcher::PackagePrefix(pkg("foo")),
                Matcher::Not(Box::new(Matcher::Package(pkg("foo/bar")))),
            ]),
        ];

        for m in &matchers {
            for p in pkgs {
                if m.matches_pkg(&pkg(p)) != MatchResult::MatchNo {
                    continue;
                }
                for n in names {
                    assert_eq!(
                        m.matches_addr(&addr(p, n)),
                        MatchResult::MatchNo,
                        "matcher {m:?} pruned package {p:?} but //{p}:{n} is not a definite non-match",
                    );
                }
            }
        }
    }
}
