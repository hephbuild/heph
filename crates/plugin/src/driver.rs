use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync;
use hcore::htvalue::Value;
use hcore::template::Substituted;
use hmodel::htaddr;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use itertools::Itertools as _;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::fmt::Display;
use std::path::PathBuf;

pub mod input_facts;
mod run_def;
pub use run_def::{RunDef, RunDefInput, RunDefOutput, RunDefPath};

#[derive(Default, Clone, Hash, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct TargetAddr {
    pub r#ref: Addr,
    pub output: Option<String>,
    /// If non-empty, only files matching these paths are exposed from the dep's outputs.
    pub filters: Vec<String>,
}

impl Serialize for TargetAddr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for TargetAddr {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        TargetAddr::parse(&s, &PkgBuf::from("")).map_err(serde::de::Error::custom)
    }
}

impl Display for TargetAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(output) = &self.output {
            write!(f, "{}|{}", self.r#ref, output)?;
        } else {
            write!(f, "{}", self.r#ref)?;
        }
        if !self.filters.is_empty() {
            write!(f, "[{}]", self.filters.join(","))?;
        }
        Ok(())
    }
}

/// Split a `[…]` filter list on commas, ignoring commas nested inside `{}`.
///
/// The patterns of the list are globs, and glob alternation also uses commas
/// (`src/{a,b}.go`). A plain `split(',')` would split `{a,b}` into `{a` and
/// `b}`. Neither half compiles as a glob, so both would become literal matches
/// and silently select nothing.
///
/// This function only decides where the commas are. It leaves unbalanced
/// braces to the glob compiler, which rejects them. `PathFilter` then treats
/// the pattern as a literal.
fn split_filters(rest: &str) -> Vec<String> {
    if rest.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut cur = String::new();
    for c in rest.chars() {
        match c {
            '{' => {
                depth += 1;
                cur.push(c);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                cur.push(c);
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// The byte offset of the `[` that opens `v`'s trailing filter list, if it
/// has one.
///
/// A filter list follows the target name, and an address always names its
/// target after a `:` (`//pkg:name`, `:name`, `./pkg:name`). So a `[` before
/// the first `:` is part of the package (`//app/[slug]:page`) and never
/// opens one. Nor does a `[` escaped with `\`, which is how an fs glob's addr
/// carries a literal bracket (`//@heph/fs:glob@p=app/\[slug\]/*.txt`).
fn filter_list_start(v: &str) -> Option<usize> {
    let name_start = v.find(':')?;
    let bracket = unquoted(v).filter(|&(_, b)| b == b'[').last()?.0;
    if bracket < name_start {
        return None;
    }
    #[expect(
        clippy::string_slice,
        reason = "bracket is the byte offset of an ASCII '[', always a char boundary"
    )]
    let escaped = v[..bracket].ends_with('\\');
    (!escaped).then_some(bracket)
}

/// The `|` and `[` bytes of `v` outside a quoted arg value, with their byte
/// offsets. A value is quoted exactly when a `"` follows its `=`
/// (`@test="A|B"`, `@i="arr[0]"`); its separators are its own, never the
/// address's output selector or filter list.
fn unquoted(v: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    let bytes = v.as_bytes();
    let mut i = 0usize;
    std::iter::from_fn(move || {
        while let Some(&b) = bytes.get(i) {
            let at = i;
            i += 1;
            match b {
                b'"' if at > 0 && bytes.get(at - 1) == Some(&b'=') => {
                    // An unclosed quote runs to the end: the address parser
                    // reports it.
                    i = htaddr::quoted_span_end(v, at).unwrap_or(bytes.len());
                }
                b'|' | b'[' => return Some((at, b)),
                _ => {}
            }
        }
        None
    })
}

/// The whole target: no `|group`, no filters.
impl From<Addr> for TargetAddr {
    fn from(r#ref: Addr) -> Self {
        Self {
            r#ref,
            output: None,
            filters: Vec::new(),
        }
    }
}

impl TargetAddr {
    pub fn with_output(mut self, output: Option<String>) -> Self {
        self.output = output;
        self
    }

    pub fn with_filters(mut self, filters: Vec<String>) -> Self {
        self.filters = filters;
        self
    }

    pub fn parse(v: &str, base: &PkgBuf) -> anyhow::Result<Self> {
        // Strip optional trailing [filter1,filter2] suffix.
        // `bracket` is the byte offset of an ASCII `[`: a char boundary.
        let (v, filters) = if let Some(bracket) = filter_list_start(v) {
            let (addr_part, bracket_part) = v.split_at(bracket);
            let rest = bracket_part
                .strip_prefix('[')
                .expect("split_at(rfind('[')) guarantees '['");
            let rest = rest
                .strip_suffix(']')
                .ok_or_else(|| anyhow::anyhow!("unclosed '[' in target addr: {v}"))?;
            let filters = split_filters(rest);
            (addr_part, filters)
        } else {
            (v, vec![])
        };

        let mut pipes = unquoted(v).filter(|&(_, b)| b == b'|').map(|(at, _)| at);
        match (pipes.next(), pipes.next()) {
            (None, _) => Ok(TargetAddr {
                r#ref: htaddr::parse_addr_with_base(v, base)?,
                output: None,
                filters,
            }),
            (Some(pipe), None) => {
                // `pipe` is the offset of an ASCII `|`: a char boundary.
                let (addr, out) = v.split_at(pipe);
                Ok(TargetAddr {
                    r#ref: htaddr::parse_addr_with_base(addr, base)?,
                    output: Some(out.get(1..).unwrap_or_default().to_owned()),
                    filters,
                })
            }
            (Some(_), Some(_)) => anyhow::bail!("invalid address"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;

    fn base() -> PkgBuf {
        PkgBuf::from("")
    }

    #[test]
    fn parse_no_output_no_filters() {
        let t = TargetAddr::parse("//foo/bar:baz", &base()).unwrap();
        assert_eq!(t.r#ref.package.as_str(), "foo/bar");
        assert_eq!(t.r#ref.name, "baz");
        assert!(t.output.is_none());
        assert!(t.filters.is_empty());
    }

    /// A `[` in the package, or an escaped one, never opens a filter list; a
    /// `[` after the name does.
    #[test]
    fn parse_brackets_outside_the_filter_list() {
        let t = TargetAddr::parse("//app/[slug]:page", &base()).unwrap();
        assert_eq!(t.r#ref.package.as_str(), "app/[slug]");
        assert_eq!(t.r#ref.name, "page");
        assert!(t.filters.is_empty());

        let t = TargetAddr::parse("//app/[slug]:page[*.txt,b]", &base()).unwrap();
        assert_eq!(t.r#ref.package.as_str(), "app/[slug]");
        assert_eq!(t.filters, vec!["*.txt".to_string(), "b".to_string()]);

        let t = TargetAddr::parse("//app/[slug]:page|out[x]", &base()).unwrap();
        assert_eq!(t.output.as_deref(), Some("out"));
        assert_eq!(t.filters, vec!["x".to_string()]);

        let t = TargetAddr::parse(r"//@heph/fs:glob@p=app/\[slug\]/*.txt", &base()).unwrap();
        assert!(t.filters.is_empty(), "{:?}", t.filters);

        let t = TargetAddr::parse(r"//@heph/fs:glob@p=app/\[slug\]", &base()).unwrap();
        assert!(t.filters.is_empty(), "{:?}", t.filters);

        let err = TargetAddr::parse("//a:b[x", &base()).unwrap_err();
        assert!(format!("{err:#}").contains("unclosed '['"), "{err:#}");
    }

    #[test]
    fn parse_with_output_no_filters() {
        let t = TargetAddr::parse("//foo:bar|out", &base()).unwrap();
        assert_eq!(t.output.as_deref(), Some("out"));
        assert!(t.filters.is_empty());
    }

    #[test]
    fn parse_with_filters_no_output() {
        let t = TargetAddr::parse("//foo:bar[a.go,b.go]", &base()).unwrap();
        assert!(t.output.is_none());
        assert_eq!(t.filters, vec!["a.go", "b.go"]);
    }

    #[test]
    fn parse_with_output_and_filters() {
        let t = TargetAddr::parse("//foo:bar|src[pkg/a.go]", &base()).unwrap();
        assert_eq!(t.output.as_deref(), Some("src"));
        assert_eq!(t.filters, vec!["pkg/a.go"]);
    }

    #[test]
    fn parse_empty_filters() {
        let t = TargetAddr::parse("//foo:bar[]", &base()).unwrap();
        assert!(t.filters.is_empty());
    }

    #[test]
    fn parse_unclosed_bracket_errors() {
        assert!(TargetAddr::parse("//foo:bar[a.go", &base()).is_err());
    }

    #[test]
    fn parse_glob_filters() {
        let t = TargetAddr::parse("//foo:bar[**/*.go,bin/**]", &base()).unwrap();
        assert_eq!(t.filters, vec!["**/*.go", "bin/**"]);
    }

    /// Glob alternation also uses commas. A filter split that ignores braces
    /// cuts `{a,b}` in half, and it silently matches nothing.
    #[test]
    fn parse_keeps_brace_alternation_intact() {
        let t = TargetAddr::parse("//foo:bar[src/{a,b}.go,README.md]", &base()).unwrap();
        assert_eq!(t.filters, vec!["src/{a,b}.go", "README.md"]);
    }

    #[test]
    fn parse_nested_braces_are_balanced_correctly() {
        let t = TargetAddr::parse("//foo:bar[{a,{b,c}},d]", &base()).unwrap();
        assert_eq!(t.filters, vec!["{a,{b,c}}", "d"]);
    }

    /// Each value prints quoted where it must. `TargetAddr::parse` (deps) and
    /// a `${src://…}` reference both read it back whole, with and without an
    /// output selector and a filter list.
    #[test]
    fn param_value_roundtrips_all_parsers() {
        for v in [
            "TestCharge",
            "a\\b",
            "a,b",
            "a b",
            "A|B",
            "a@b",
            "a=b",
            "arr[0]",
            "[",
            "]",
            "{",
            "}",
            "a}b{c",
            "x\\",
        ] {
            hmodel::htaddr::ParamValue::new(v).expect("a valid value");
            let a = Addr::new(
                PkgBuf::from("p"),
                "t".to_owned(),
                std::collections::BTreeMap::from([("test".to_owned(), v.to_owned())]),
            );
            for (suffix, output, filters) in [
                ("", None, vec![]),
                ("|bin", Some("bin"), vec![]),
                // No filter here has a brace: it would close a `${src://…}`.
                // Only a value's braces are quoted.
                ("[a.go,b.go]", None, vec!["a.go", "b.go"]),
                ("|bin[x]", Some("bin"), vec!["x"]),
            ] {
                let text = format!("{a}{suffix}");
                let t = TargetAddr::parse(&text, &base()).expect(&text);
                assert_eq!(t.r#ref, a, "{text}");
                assert_eq!(t.output.as_deref(), output, "{text}");
                assert_eq!(t.filters, filters, "{text}");
                assert_eq!(t.to_string(), text);

                // Every reference kind that names an address reads the
                // quoted value whole, `${runtime_read://…}` included.
                for kind in [
                    hcore::template::SRC_KIND,
                    hcore::template::READ_KIND,
                    hcore::template::RUNTIME_READ_KIND,
                ] {
                    let tmpl = format!("x ${{{kind}:{text}}} y");
                    let pieces = hcore::template::parse(&tmpl).expect(&tmpl);
                    let arg = pieces
                        .iter()
                        .find_map(|p| match p {
                            hcore::template::Piece::Ref(r) => Some(r.arg),
                            _ => None,
                        })
                        .expect("one reference");
                    assert_eq!(arg, text, "{tmpl}");
                    assert_eq!(TargetAddr::parse(arg, &base()).expect(arg), t);
                }
            }
        }
    }

    #[test]
    fn display_roundtrip_with_glob_filters() {
        let t = TargetAddr::parse("//foo:bar[src/{a,b}.go,bin/**]", &base()).unwrap();
        assert_eq!(t.to_string(), "//foo:bar[src/{a,b}.go,bin/**]");
    }

    #[test]
    fn display_roundtrip_with_filters() {
        let t = TargetAddr::parse("//foo:bar[a.go,b.go]", &base()).unwrap();
        assert_eq!(t.to_string(), "//foo:bar[a.go,b.go]");
    }

    #[test]
    fn display_roundtrip_output_and_filters() {
        let t = TargetAddr::parse("//foo:bar|src[pkg/a.go]", &base()).unwrap();
        assert_eq!(t.to_string(), "//foo:bar|src[pkg/a.go]");
    }
}

pub mod sandbox {
    use crate::driver::TargetAddr;
    use serde::{Deserialize, Serialize};
    use smart_default::SmartDefault;
    use std::collections::btree_map::Entry;
    use std::collections::{BTreeMap, HashMap};

    #[derive(Default, Clone, Debug, Serialize, Deserialize)]
    pub struct Sandbox {
        // Read by driver plugins (pluginexec consumes these to build inputs).
        // Append via `push_tool`/`push_dep` to keep the dedup indexes in sync;
        // direct mutation bypasses them.
        pub tools: Vec<Tool>,
        pub deps: Vec<Dep>,
        pub env: HashMap<String, Env>,
        // Where each entry is in tools/deps, for O(log n) dedup. Derived from
        // them, so not serialized: neither the wire format nor the hashin
        // holds them.
        #[serde(skip)]
        tool_keys: BTreeMap<String, usize>,
        #[serde(skip)]
        dep_keys: BTreeMap<String, usize>,
    }

    fn tool_key(t: &Tool) -> String {
        // \x1f (unit separator) keeps fields unambiguous even if a value
        // contains characters from the other field.
        format!("{}\x1f{}", t.r#ref, t.group)
    }

    fn dep_key(d: &Dep) -> String {
        format!("{}\x1f{}\x1f{:?}", d.r#ref, d.group, d.mode)
    }

    impl Sandbox {
        /// Append a tool, deduped by `(r#ref, group)`. Returns true if inserted.
        ///
        /// A duplicate leaves the first one where it is, under its id, and
        /// makes it hashed if either is: an unhashed entry never keeps a
        /// hashed one out of the key.
        pub fn push_tool(&mut self, t: Tool) -> bool {
            match self.tool_keys.entry(tool_key(&t)) {
                Entry::Vacant(e) => {
                    e.insert(self.tools.len());
                    self.tools.push(t);
                    true
                }
                Entry::Occupied(e) => {
                    if let Some(kept) = self.tools.get_mut(*e.get()) {
                        kept.hash |= t.hash;
                    }
                    false
                }
            }
        }

        /// Append a dep, deduped by `(r#ref, group, mode)`. Returns true if
        /// inserted. A duplicate is merged as [`push_tool`](Self::push_tool)
        /// does, `runtime` too.
        pub fn push_dep(&mut self, d: Dep) -> bool {
            match self.dep_keys.entry(dep_key(&d)) {
                Entry::Vacant(e) => {
                    e.insert(self.deps.len());
                    self.deps.push(d);
                    true
                }
                Entry::Occupied(e) => {
                    if let Some(kept) = self.deps.get_mut(*e.get()) {
                        kept.hash |= d.hash;
                        kept.runtime |= d.runtime;
                    }
                    false
                }
            }
        }

        pub fn tools(&self) -> &[Tool] {
            &self.tools
        }

        pub fn deps(&self) -> &[Dep] {
            &self.deps
        }

        pub fn merge_sandbox(&mut self, inbound: Sandbox, id: String) {
            self.merge_sandbox_noting(inbound, &id, |_, _| {});
        }

        /// [`merge_sandbox`](Self::merge_sandbox), calling `note` with each
        /// entry it inserts: which list it joined, and its reference. An entry
        /// deduped against one already here is not inserted, and not noted.
        pub fn merge_sandbox_noting(
            &mut self,
            inbound: Sandbox,
            id: &str,
            mut note: impl FnMut(SandboxEntry, &TargetAddr),
        ) {
            for t in inbound.tools {
                let merged = Tool {
                    id: format!("{}_tool_{}", id, t.id),
                    ..t
                };
                if self.push_tool(merged)
                    && let Some(merged) = self.tools.last()
                {
                    note(SandboxEntry::Tool, &merged.r#ref);
                }
            }

            for d in inbound.deps {
                let merged = Dep {
                    id: format!("{}_dep_{}", id, d.id),
                    ..d
                };
                if self.push_dep(merged)
                    && let Some(merged) = self.deps.last()
                {
                    note(SandboxEntry::Dep, &merged.r#ref);
                }
            }

            // The last value of a variable wins, hashed if either entry is: the
            // run gets it in place of a hashed one, so a key must hold it.
            for (name, mut env) in inbound.env {
                env.hash |= self.env.get(&name).is_some_and(|e| e.hash);
                self.env.insert(name, env);
            }
        }
    }

    /// Which list of a [`Sandbox`] an entry is in.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SandboxEntry {
        Tool,
        Dep,
    }

    impl Sandbox {
        pub fn empty(&self) -> bool {
            self.tools.is_empty() && self.deps.is_empty() && self.env.is_empty()
        }

        /// What was declared: every field but the dedup indexes derived from
        /// them. Destructured without `..`, so a new field fails to compile
        /// here, and then in every caller that destructures the parts, until
        /// it is decided whether it is declared.
        pub fn parts(&self) -> SandboxParts<'_> {
            let Sandbox {
                tools,
                deps,
                env,
                tool_keys: _,
                dep_keys: _,
            } = self;
            SandboxParts { tools, deps, env }
        }
    }

    /// The declared fields of a [`Sandbox`], from [`Sandbox::parts`].
    #[derive(Debug, Clone, Copy)]
    pub struct SandboxParts<'a> {
        pub tools: &'a [Tool],
        pub deps: &'a [Dep],
        pub env: &'a HashMap<String, Env>,
    }

    #[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct Tool {
        pub r#ref: TargetAddr,
        pub group: String,
        pub hash: bool,
        pub id: String,
    }

    impl Tool {
        /// A hashed tool in no group. `id` is its own in the sandbox.
        pub fn new(r#ref: TargetAddr, id: impl Into<String>) -> Self {
            Self {
                r#ref,
                group: String::new(),
                hash: true,
                id: id.into(),
            }
        }

        pub fn with_group(mut self, group: impl Into<String>) -> Self {
            self.group = group.into();
            self
        }

        pub fn with_hash(mut self, hash: bool) -> Self {
            self.hash = hash;
            self
        }
    }

    #[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct Dep {
        pub r#ref: TargetAddr,
        pub mode: Mode,
        pub group: String,
        pub runtime: bool,
        pub hash: bool,
        pub id: String,
    }

    impl Dep {
        /// A hashed dep in no group, which the run sees. `id` is its own in
        /// the sandbox.
        pub fn new(r#ref: TargetAddr, id: impl Into<String>) -> Self {
            Self {
                r#ref,
                mode: Mode::None,
                group: String::new(),
                runtime: true,
                hash: true,
                id: id.into(),
            }
        }

        pub fn with_mode(mut self, mode: Mode) -> Self {
            self.mode = mode;
            self
        }

        pub fn with_group(mut self, group: impl Into<String>) -> Self {
            self.group = group.into();
            self
        }

        pub fn with_runtime(mut self, runtime: bool) -> Self {
            self.runtime = runtime;
            self
        }

        pub fn with_hash(mut self, hash: bool) -> Self {
            self.hash = hash;
            self
        }
    }

    #[derive(Clone, SmartDefault, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum Mode {
        #[default]
        None,
        Link,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct Env {
        pub value: EnvValue,
        pub hash: bool,
        pub append: bool,
        pub append_prefix: String,
    }

    impl Env {
        /// Hashed, and not appended.
        pub fn new(value: EnvValue) -> Self {
            Self {
                value,
                hash: true,
                append: false,
                append_prefix: String::new(),
            }
        }

        pub fn with_hash(mut self, hash: bool) -> Self {
            self.hash = hash;
            self
        }

        pub fn with_append(mut self, append: bool) -> Self {
            self.append = append;
            self
        }

        pub fn with_append_prefix(mut self, append_prefix: impl Into<String>) -> Self {
            self.append_prefix = append_prefix.into();
            self
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum EnvValue {
        Literal(String),
        Pass,
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use hmodel::htpkg::PkgBuf;

        fn tool(addr: &str, group: &str, id: &str) -> Tool {
            Tool {
                r#ref: TargetAddr::parse(addr, &PkgBuf::from("")).expect("parse addr"),
                group: group.to_string(),
                hash: true,
                id: id.to_string(),
            }
        }

        fn dep(addr: &str, group: &str, mode: Mode, id: &str) -> Dep {
            Dep {
                r#ref: TargetAddr::parse(addr, &PkgBuf::from("")).expect("parse addr"),
                mode,
                group: group.to_string(),
                runtime: true,
                hash: true,
                id: id.to_string(),
            }
        }

        #[test]
        fn push_tool_dedupes_by_ref_and_group() {
            let mut sb = Sandbox::default();
            assert!(sb.push_tool(tool("//pkg:t", "", "a")));
            assert!(!sb.push_tool(tool("//pkg:t", "", "b")));
            assert_eq!(sb.tools().len(), 1);
            // The first push wins (id "a" preserved).
            assert_eq!(sb.tools()[0].id, "a");
        }

        #[test]
        fn push_tool_allows_same_ref_different_group() {
            let mut sb = Sandbox::default();
            assert!(sb.push_tool(tool("//pkg:t", "g1", "a")));
            assert!(sb.push_tool(tool("//pkg:t", "g2", "b")));
            assert_eq!(sb.tools().len(), 2);
        }

        #[test]
        fn push_dep_dedupes_by_ref_group_mode() {
            let mut sb = Sandbox::default();
            assert!(sb.push_dep(dep("//pkg:d", "", Mode::None, "a")));
            assert!(!sb.push_dep(dep("//pkg:d", "", Mode::None, "b")));
            assert_eq!(sb.deps().len(), 1);
        }

        #[test]
        fn push_dep_allows_same_ref_different_mode() {
            let mut sb = Sandbox::default();
            assert!(sb.push_dep(dep("//pkg:d", "", Mode::None, "a")));
            assert!(sb.push_dep(dep("//pkg:d", "", Mode::Link, "b")));
            assert_eq!(sb.deps().len(), 2);
        }

        /// One entry declared twice does all that either asks for, whichever
        /// comes first: an unhashed one never hides a hashed one. It keeps the
        /// place and the id of the first, and is noted once.
        #[test]
        fn a_duplicate_adds_what_it_asks_for() {
            let flags = [(true, false), (false, true)];
            for (first, second) in [(flags[0], flags[1]), (flags[1], flags[0])] {
                let mut sb = Sandbox::default();
                let mut noted = Vec::new();
                for (id, (hash, runtime)) in [("a", first), ("b", second)] {
                    let mut inbound = Sandbox::default();
                    inbound.push_tool(Tool {
                        hash,
                        ..tool("//pkg:t", "", "t")
                    });
                    inbound.push_dep(Dep {
                        hash,
                        runtime,
                        ..dep("//pkg:d", "", Mode::None, "d")
                    });
                    inbound.push_dep(Dep {
                        hash: false,
                        runtime: false,
                        ..dep("//pkg:other", "", Mode::None, "o")
                    });
                    sb.merge_sandbox_noting(inbound, id, |entry, r| {
                        noted.push((entry, r.to_string()));
                    });
                }
                assert_eq!(sb.tools(), [tool("//pkg:t", "", "a_tool_t")], "{first:?}");
                assert_eq!(
                    sb.deps(),
                    [
                        dep("//pkg:d", "", Mode::None, "a_dep_d"),
                        Dep {
                            hash: false,
                            runtime: false,
                            ..dep("//pkg:other", "", Mode::None, "a_dep_o")
                        },
                    ],
                    "{first:?}"
                );
                assert_eq!(
                    noted,
                    [
                        (SandboxEntry::Tool, "//pkg:t".to_string()),
                        (SandboxEntry::Dep, "//pkg:d".to_string()),
                        (SandboxEntry::Dep, "//pkg:other".to_string()),
                    ]
                );
            }
        }

        /// Two entries of one variable: the last value wins, and it is hashed if
        /// either is, so the run never sees a value in place of a hashed one
        /// that no key holds.
        #[test]
        fn a_variable_set_twice_keeps_the_last_value_and_is_hashed_if_either_is() {
            let env = |value: &EnvValue, hash| Env {
                value: value.clone(),
                hash,
                append: false,
                append_prefix: String::new(),
            };
            let literal = |s: &str| EnvValue::Literal(s.to_owned());
            for (first, second) in [
                (literal("1"), literal("2")),
                (literal("1"), EnvValue::Pass),
                (EnvValue::Pass, literal("2")),
            ] {
                for hash in [(true, false), (false, true), (true, true), (false, false)] {
                    let mut sb = Sandbox::default();
                    for (id, entry) in [("a", env(&first, hash.0)), ("b", env(&second, hash.1))] {
                        let mut inbound = Sandbox::default();
                        inbound.env.insert("V".to_owned(), entry);
                        sb.merge_sandbox(inbound, id.to_owned());
                    }
                    assert_eq!(
                        sb.env,
                        HashMap::from([("V".to_owned(), env(&second, hash.0 || hash.1))]),
                        "{first:?} then {second:?}, hashed: {hash:?}"
                    );
                }
            }
        }

        // Without the dedup, two direct deps that declare the same transitive
        // tool give duplicate `Input`s. Those unpack twice, and pluginexec's
        // symlink loop fails with EEXIST.
        #[test]
        fn merge_sandbox_dedupes_same_tool_across_transitives() {
            let mut sb = Sandbox::default();

            let mut from_a = Sandbox::default();
            from_a.push_tool(tool("//heph:node", "", "tool||0"));

            let mut from_b = Sandbox::default();
            from_b.push_tool(tool("//heph:node", "", "tool||0"));

            sb.merge_sandbox(from_a, "_transitive_aaaa_0".to_string());
            sb.merge_sandbox(from_b, "_transitive_bbbb_1".to_string());

            assert_eq!(
                sb.tools().len(),
                1,
                "same (ref, group) must appear once across merges; got: {:?}",
                sb.tools()
            );
            // The first merger's prefixed id wins.
            assert_eq!(sb.tools()[0].id, "_transitive_aaaa_0_tool_tool||0");
        }

        /// Each inserted entry is noted with its list and its reference; one
        /// deduped against an earlier merge is not.
        #[test]
        fn merge_sandbox_noting_notes_what_it_inserts() {
            let mut sb = Sandbox::default();
            let mut from_a = Sandbox::default();
            from_a.push_tool(tool("//heph:node", "", "tool||0"));
            from_a.push_dep(dep("//pkg:d", "", Mode::None, "dep||0"));
            let mut from_b = Sandbox::default();
            from_b.push_tool(tool("//heph:node", "", "tool||1"));

            let mut noted = Vec::new();
            for (inbound, id) in [(from_a, "a"), (from_b, "b")] {
                sb.merge_sandbox_noting(inbound, id, |entry, r| {
                    noted.push((entry, r.to_string()));
                });
            }
            assert_eq!(
                noted,
                [
                    (SandboxEntry::Tool, "//heph:node".to_owned()),
                    (SandboxEntry::Dep, "//pkg:d".to_owned()),
                ]
            );
        }

        #[test]
        fn merge_sandbox_dedupes_same_dep_across_transitives() {
            let mut sb = Sandbox::default();
            let mut a = Sandbox::default();
            a.push_dep(dep("//lib:l", "", Mode::None, "dep||0"));
            let mut b = Sandbox::default();
            b.push_dep(dep("//lib:l", "", Mode::None, "dep||0"));

            sb.merge_sandbox(a, "x".to_string());
            sb.merge_sandbox(b, "y".to_string());

            assert_eq!(sb.deps().len(), 1);
        }
    }
}

#[derive(Default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ConfigRequest {}

impl ConfigRequest {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ConfigResponse {
    pub name: String,
}

impl ConfigResponse {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ParseRequest {
    pub request_id: String,
    pub target_spec: std::sync::Arc<crate::provider::TargetSpec>,
}

impl ParseRequest {
    pub fn new(
        request_id: impl Into<String>,
        target_spec: std::sync::Arc<crate::provider::TargetSpec>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            target_spec,
        }
    }
}

pub mod targetdef {
    use crate::driver::TargetAddr;
    use hmodel::htaddr::Addr;
    use itertools::Itertools;
    use serde::Serialize;
    use std::any::Any;
    use std::sync::Arc;

    fn serialize_hash<S: serde::Serializer>(h: &[u8], s: S) -> Result<S::Ok, S::Error> {
        use std::fmt::Write;
        let mut out = String::with_capacity(h.len() * 2);
        for b in h {
            write!(out, "{:02x}", b).map_err(serde::ser::Error::custom)?;
        }
        s.serialize_str(&out)
    }

    pub trait RawDef: erased_serde::Serialize + Any + Send + Sync {
        fn as_any(&self) -> &(dyn Any + Send + Sync);
    }

    impl<T: erased_serde::Serialize + Any + Send + Sync> RawDef for T {
        fn as_any(&self) -> &(dyn Any + Send + Sync) {
            self
        }
    }

    erased_serde::serialize_trait_object!(RawDef);

    fn serialize_raw_def<S: serde::Serializer>(
        d: &Arc<dyn RawDef>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        erased_serde::serialize(&**d, s)
    }

    /// A `RawDef` carried as serialized bytes rather than a concrete value.
    ///
    /// `RawDef` can only be serialized (its type is erased), but a driver's
    /// `run` and `apply_transitive` need the concrete config type back. This
    /// type holds the serialized value and deserializes it into the requested
    /// type on the first [`TargetDef::def_de`] call. It caches the result, so
    /// that call can return a `&T`, as the in-process downcast does.
    ///
    /// This is how a `TargetDef` crosses the plugin boundary and comes back:
    /// the host wraps the blob in a `RawDefBytes`, and the driver reads it with
    /// `def_de::<ConcreteDef>()`.
    ///
    /// The blob stays the validated JSON text it arrived as. The host only
    /// carries a driver's def and never looks inside it, so nothing would read
    /// a value tree built from it.
    pub struct RawDefBytes {
        json: Box<serde_json::value::RawValue>,
        cell: std::sync::OnceLock<Box<dyn Any + Send + Sync>>,
    }

    impl RawDefBytes {
        /// Wrap a JSON-encoded raw-def blob (as produced by serializing a
        /// `RawDef`). The blob must be one well-formed JSON value.
        pub fn from_json_slice(bytes: &[u8]) -> anyhow::Result<Self> {
            Ok(Self {
                json: serde_json::from_slice(bytes)?,
                cell: std::sync::OnceLock::new(),
            })
        }

        /// The blob exactly as it arrived, for forwarding it unchanged.
        pub fn json(&self) -> &str {
            self.json.get()
        }

        fn materialize<T>(&self) -> &T
        where
            T: serde::de::DeserializeOwned + Send + Sync + 'static,
        {
            let boxed = self.cell.get_or_init(|| {
                // Through a `Value`, not straight from the text. With serde_json's
                // `arbitrary_precision`, which the starlark fork enables for the
                // whole workspace, a type receives numbers from a `Value` and
                // from text by different paths.
                let v: T = serde_json::from_str::<serde_json::Value>(self.json.get())
                    .and_then(serde_json::from_value)
                    .expect("RawDefBytes: deserialize into requested raw_def type");
                Box::new(v) as Box<dyn Any + Send + Sync>
            });
            boxed
                .downcast_ref::<T>()
                .expect("RawDefBytes: materialized raw_def type mismatch")
        }
    }

    // Serialize as the wrapped value, so re-serializing a round-tripped
    // `TargetDef` yields the original value. This is the display path
    // (`inspect def`): it goes through a `Value` so object keys come out
    // sorted. Forwarding the blob to a plugin copies [`RawDefBytes::json`]
    // instead.
    impl serde::Serialize for RawDefBytes {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            serde_json::from_str::<serde_json::Value>(self.json.get())
                .map_err(serde::ser::Error::custom)?
                .serialize(s)
        }
    }

    /// Per-target cache configuration.
    ///
    /// `enabled` gates local caching; `remote_enabled` gates the remote cache
    /// (only meaningful when `enabled`). `history` is how many cache revisions
    /// (distinct input hashes) to retain for this target: GC trims older ones.
    /// `max_age_local` bounds how old a local entry may be and still hit (see
    /// [`MaxAgeLocal`](super::MaxAgeLocal)); none of it reaches any hash.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct CacheConfig {
        pub enabled: bool,
        pub remote_enabled: bool,
        pub history: u32,
        /// Absent from `inspect def` when unset.
        #[serde(rename = "max_age_local_ms", skip_serializing_if = "Option::is_none")]
        pub max_age_local: Option<super::MaxAgeLocal>,
        /// What the target's dependents are keyed on. Read it through
        /// [`TargetDef::dependents_key`]. Never in the target's own hash.
        /// Absent from `inspect def` at its default.
        #[serde(rename = "key_on", skip_serializing_if = "DependentsKey::is_default")]
        pub dependents_key: DependentsKey,
    }

    /// What the dependents of a target are keyed on. Printed as a BUILD file
    /// writes it.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
    #[serde(rename_all = "snake_case")]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum DependentsKey {
        /// The hashes of its real output: it must have run, or be a cache
        /// hit, before a dependent has a key.
        #[default]
        #[serde(rename = "output")]
        Hashout,
        /// Its own `hashin`, standing in for its output hashes
        /// (`cache.key_on = "inputs"`): a dependent has a key without it. The
        /// target says that its output is a function of its `hashin` alone,
        /// and nothing checks that.
        #[serde(rename = "inputs")]
        Hashin,
    }

    impl DependentsKey {
        fn is_default(&self) -> bool {
            *self == Self::default()
        }
    }

    impl CacheConfig {
        /// Default number of cache revisions kept per target.
        pub const DEFAULT_HISTORY: u32 = 1;

        /// Caching enabled, with the given remote-cache toggle and default history.
        pub fn on(remote_enabled: bool) -> Self {
            Self {
                enabled: true,
                remote_enabled,
                history: Self::DEFAULT_HISTORY,
                max_age_local: None,
                dependents_key: DependentsKey::Hashout,
            }
        }

        /// Caching fully disabled (local and remote).
        pub fn off() -> Self {
            Self {
                enabled: false,
                remote_enabled: false,
                history: 0,
                max_age_local: None,
                dependents_key: DependentsKey::Hashout,
            }
        }

        pub fn with_history(mut self, history: u32) -> Self {
            self.history = history;
            self
        }

        pub fn with_max_age_local(mut self, max_age_local: Option<super::MaxAgeLocal>) -> Self {
            self.max_age_local = max_age_local;
            self
        }

        pub fn with_dependents_key(mut self, dependents_key: DependentsKey) -> Self {
            self.dependents_key = dependents_key;
            self
        }

        /// Whether the remote cache may be read or written for this target:
        /// `remote_enabled`, and no `max_age_local`. The remote keeps no write
        /// time, so a remote hit could give back an entry older than the max
        /// age. The engine asks only this function; `remote_enabled` alone is
        /// what the driver declared.
        pub fn remote(&self) -> bool {
            self.remote_enabled && self.max_age_local.is_none()
        }
    }

    /// What an entrypoint target declares to the engine: the one thing the
    /// engine needs to know about it beyond the def ([`TargetDef::entrypoint`]).
    ///
    /// `#[non_exhaustive]` in a plugin author's build, so a driver there builds
    /// it with [`Entrypoint::new`]. A new field then does not break the source
    /// of every declaring driver.
    // `Hash` covers `offers_pty`, which is no part of what a driver may hash: it
    // says what the driver's code can do, not what the target is. A def hash takes
    // the fields it means, by name, and never this whole struct.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct Entrypoint {
        /// The target takes the caller's trailing args (`heph run //x -- a b`).
        /// When `false`, the engine refuses any arg before a dep builds; when
        /// `true`, the run gets `RunOptions.args = Some(..)`, even when empty.
        pub accepts_args: bool,
        /// Where the tool runs.
        pub workdir: Workdir,
        /// This driver can spawn the tool on a PTY slave the host opened
        /// ([`RunStdio::Pty`](super::RunStdio::Pty)). Off unless the driver
        /// says so, and never turned on for it: a driver's wildcard arm on
        /// `RunStdio` must not read `Pty` as `Captured`. Without it a default
        /// run inherits the caller's fds. Not in `inspect`'s output.
        #[serde(skip)]
        pub offers_pty: bool,
    }

    impl Entrypoint {
        pub fn new(accepts_args: bool, workdir: Workdir) -> Self {
            Self {
                accepts_args,
                workdir,
                offers_pty: false,
            }
        }

        /// Offer the PTY path ([`Entrypoint::offers_pty`]).
        pub fn with_pty(mut self) -> Self {
            self.offers_pty = true;
            self
        }
    }

    /// An entrypoint's working directory, resolved by the engine into
    /// `RunOptions.cwd`.
    ///
    /// Exhaustive inside heph's tree: the host's matches (the engine's cwd
    /// resolution, the ABI converter) must break at compile time when a mode is
    /// added, rather than fall into a wildcard. A driver only constructs it.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
    #[serde(rename_all = "snake_case")]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum Workdir {
        /// The caller's cwd, captured raw at startup. May be outside the
        /// workspace.
        #[default]
        Caller,
        /// The real workspace root.
        TreeRoot,
        /// The invocation's own sandbox package dir, as a build would run in.
        Sandbox,
        /// The target's package dir in the real tree (not the sandbox).
        TreePackage,
    }

    #[derive(Clone, Serialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct TargetDef {
        pub addr: Addr,
        pub labels: Vec<String>,
        #[serde(serialize_with = "serialize_raw_def")]
        pub raw_def: Arc<dyn RawDef>,
        pub inputs: Vec<Input>,
        pub outputs: Vec<Output>,
        /// What a run that fails with a process exit leaves behind for its
        /// diagnosis (exec's `failure_out`), workspace-relative.
        ///
        /// **Never part of a def hash, never an output, never an input**: a
        /// passing run collects nothing from it, and what a failure keeps goes
        /// to the failure slot, never into a cache entry. A driver keeps it off
        /// its own def (and its def hash) and never merges it into
        /// [`outputs`](Self::outputs). It crosses the plugin ABI as
        /// `pb::TargetDef.failure_outputs`; a def from a plugin that predates
        /// the field decodes empty. `inspect def --json` leaves it out when
        /// empty.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        pub failure_outputs: Vec<FailureOutput>,
        pub support_files: Vec<path::Path>,
        pub cache: CacheConfig,
        /// `Some` when the target is an entrypoint (`entrypoint = True` on
        /// exec/bash, or any driver's equivalent): it is *invoked* in its
        /// caller's place, never built. The engine reads this, not the
        /// driver's name. It forces `cache` off, refuses the target as anyone's
        /// input or as one of a selection, refuses undeclared args before any
        /// dep builds, and resolves the run's cwd from
        /// [`workdir`](Entrypoint::workdir).
        ///
        /// Set by the declaring driver's `parse`. It crosses the plugin ABI
        /// (`pb::TargetDef.entrypoint`); a def from a plugin that predates the
        /// field decodes to `None`, so it is never an entrypoint and never
        /// receives [`RunOptions`](super::RunOptions). `inspect def --json`
        /// leaves it out when `None`.
        ///
        /// Concurrency: an entrypoint's `run` may be called many times at once
        /// for the same addr, as when two terminals run the same tool. Each
        /// call has a `sandbox_dir` of its own, and no execute lock is held
        /// around it. A declaring driver keeps per-run state inside that
        /// `sandbox_dir`. Anything it keys by addr outside it (a fixed scratch
        /// path, a pid file, a per-addr lock held for the run) breaks
        /// concurrent invocations.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub entrypoint: Option<Entrypoint>,
        pub pty: bool,
        #[serde(serialize_with = "serialize_hash")]
        pub hash: Vec<u8>,
        pub transparent: bool,
        /// What the target declares it reserves from the engine's pools while
        /// it runs, as written: only the pools it declared.
        ///
        /// Set by the driver's `parse` from the `resources` config key through
        /// [`Resources::from_config`](super::Resources::from_config). **Never
        /// part of a def hash**: a target's outputs must not depend on what it
        /// reserved. It crosses the plugin ABI as
        /// `pb::TargetDef.resources`; a def from a plugin that predates the
        /// field decodes empty. `inspect def --json` leaves it out when empty.
        #[serde(skip_serializing_if = "super::Resources::is_empty")]
        pub resources: super::Resources,
        /// [`resources`](Self::resources) parsed against the configured pool
        /// units: what admission reserves. Set by the engine when it links the
        /// def; a driver leaves it default. Not serialised, never hashed, and
        /// never crosses the plugin ABI.
        #[serde(skip)]
        pub demand: super::Demand,
        /// How long the run may take, from the moment the driver's `run` is
        /// called. `None` is no limit.
        ///
        /// Set by the driver's `parse` from the `timeout` config key (a
        /// `timeout: Option<Timeout>` field on its spec). **The engine enforces
        /// it**, never the driver: past it the engine cancels the run's token,
        /// waits a grace period, then abandons the run and fails the target.
        /// **Never part of a def hash**: a limit does not change what a run
        /// that finishes within it produces. It crosses the plugin ABI as
        /// `pb::TargetDef.timeout_ms`; a def from a plugin that predates
        /// the field decodes to `None`. Serialized as `timeout_ms`, exact, as
        /// the protocol does. `inspect def --json` leaves it out when `None`.
        #[serde(rename = "timeout_ms", skip_serializing_if = "Option::is_none")]
        pub timeout: Option<super::Timeout>,
        /// The driver declares, for this target, that a `${word://…}` in its
        /// options with a word heph does not know is a mistake. heph then
        /// refuses the target once it is parsed, before anything runs. With
        /// `false`, heph leaves such a reference as text.
        ///
        /// Set by the driver's `parse`; heph ignores the value that
        /// `apply_transitive` returns. It is for a driver whose run cannot mean
        /// anything else by that text, such as one that runs a shell.
        /// `docs/DEFERRED_VALUES.md` has the rule. **Never part of a def
        /// hash**: it only refuses. `inspect def --json` leaves it out when
        /// `false`.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        pub strict_references: bool,
    }

    /// What [`TargetDef::new`] starts from; `raw_def` is a unit placeholder,
    /// caching is off.
    impl Default for TargetDef {
        fn default() -> Self {
            // One for all: each def that crosses the plugin interface starts from here.
            static UNIT: std::sync::LazyLock<Arc<dyn RawDef>> =
                std::sync::LazyLock::new(|| Arc::new(()));
            Self {
                addr: Addr::default(),
                labels: Vec::new(),
                raw_def: Arc::clone(&UNIT),
                inputs: Vec::new(),
                outputs: Vec::new(),
                failure_outputs: Vec::new(),
                support_files: Vec::new(),
                cache: CacheConfig::off(),
                entrypoint: None,
                pty: false,
                hash: Vec::new(),
                transparent: false,
                resources: super::Resources::default(),
                demand: super::Demand::default(),
                timeout: None,
                strict_references: false,
            }
        }
    }

    impl TargetDef {
        /// With no inputs, no outputs, and caching off.
        pub fn new(addr: Addr) -> Self {
            Self {
                addr,
                ..Self::default()
            }
        }

        pub fn with_labels(mut self, labels: Vec<String>) -> Self {
            self.labels = labels;
            self
        }

        /// The driver's own def, which [`def`](Self::def) and
        /// [`def_de`](Self::def_de) give back.
        pub fn with_def<T: serde::Serialize + Send + Sync + 'static>(mut self, def: T) -> Self {
            self.set_def(def);
            self
        }

        pub fn with_inputs(mut self, inputs: Vec<Input>) -> Self {
            self.inputs = inputs;
            self
        }

        pub fn with_outputs(mut self, outputs: Vec<Output>) -> Self {
            self.outputs = outputs;
            self
        }

        pub fn with_failure_outputs(mut self, failure_outputs: Vec<FailureOutput>) -> Self {
            self.failure_outputs = failure_outputs;
            self
        }

        pub fn with_support_files(mut self, support_files: Vec<path::Path>) -> Self {
            self.support_files = support_files;
            self
        }

        pub fn with_cache(mut self, cache: CacheConfig) -> Self {
            self.cache = cache;
            self
        }

        pub fn with_entrypoint(mut self, entrypoint: Option<Entrypoint>) -> Self {
            self.entrypoint = entrypoint;
            self
        }

        pub fn with_pty(mut self, pty: bool) -> Self {
            self.pty = pty;
            self
        }

        pub fn with_hash(mut self, hash: impl Into<Vec<u8>>) -> Self {
            self.hash = hash.into();
            self
        }

        pub fn with_transparent(mut self, transparent: bool) -> Self {
            self.transparent = transparent;
            self
        }

        pub fn with_resources(mut self, resources: super::Resources) -> Self {
            self.resources = resources;
            self
        }

        pub fn with_timeout(mut self, timeout: Option<super::Timeout>) -> Self {
            self.timeout = timeout;
            self
        }

        pub fn with_strict_references(mut self, strict_references: bool) -> Self {
            self.strict_references = strict_references;
            self
        }

        /// What this target's dependents are keyed on. Every place that makes a
        /// key asks this function, so a run, a hit and a target that never ran
        /// on this machine give the same key.
        pub fn dependents_key(&self) -> DependentsKey {
            self.cache.dependents_key
        }

        /// Refuses [`DependentsKey::Hashin`] where it cannot hold, for any
        /// driver. The caller names the target.
        pub fn check_dependents_key(&self) -> anyhow::Result<()> {
            if self.cache.dependents_key != DependentsKey::Hashin {
                return Ok(());
            }
            let why = if !self.cache.enabled {
                "local caching is off for it, so its output is never kept here"
            } else if self.cache.max_age_local.is_some() {
                "`max_age_local` says its output changes with time, and nothing would tell its \
                 dependents"
            } else if self
                .outputs
                .iter()
                .flat_map(|o| &o.paths)
                .any(|p| p.codegen_tree != path::CodegenMode::None)
            {
                "it has a codegen output, which is written to the tree"
            } else {
                return Ok(());
            };
            anyhow::bail!("`cache.key_on = \"inputs\"` cannot be used here: {why}")
        }

        pub fn def<T: 'static>(&self) -> &T {
            // Deref to `&dyn RawDef` before `as_any`. The blanket `RawDef` impl
            // also covers `Arc<dyn RawDef>` itself, since `dyn RawDef: Serialize`.
            // On a bare `self.raw_def`, method resolution would pick that impl
            // and return the Arc's own type, not the stored value's.
            RawDef::as_any(self.raw_def.as_ref())
                .downcast_ref::<T>()
                .expect("TargetDef raw_def type mismatch: wrong type T requested")
        }

        /// Like [`def`](Self::def), but also works when the raw_def crossed the
        /// plugin boundary and arrived as a serialized [`RawDefBytes`]. It
        /// downcasts an in-process value at no cost, or deserializes the blob
        /// into `T` on first use and caches it. A driver that can run in a
        /// plugin reads its config with this instead of `def`, and its def type
        /// must be `Serialize + DeserializeOwned`.
        pub fn def_de<T>(&self) -> &T
        where
            T: serde::de::DeserializeOwned + Send + Sync + 'static,
        {
            let any = RawDef::as_any(self.raw_def.as_ref());
            if let Some(v) = any.downcast_ref::<T>() {
                return v;
            }
            any.downcast_ref::<RawDefBytes>()
                .expect("TargetDef raw_def: neither the concrete type nor a serialized RawDefBytes")
                .materialize::<T>()
        }

        pub fn set_def<T: serde::Serialize + Send + Sync + 'static>(&mut self, def: T) {
            self.raw_def = Arc::new(def);
        }
        pub fn output_names(&self) -> Vec<String> {
            self.outputs
                .iter()
                .map(|o| &o.group)
                .unique()
                .cloned()
                .collect()
        }
    }

    #[cfg(test)]
    mod raw_def_tests {
        use super::*;
        use hmodel::htpkg::PkgBuf;

        #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
        struct MyDef {
            name: String,
            n: u32,
        }

        fn td(raw: Arc<dyn RawDef>) -> TargetDef {
            TargetDef {
                addr: Addr::new(PkgBuf::from("//x"), "y".to_string(), Default::default()),
                raw_def: raw,
                ..Default::default()
            }
        }

        #[test]
        fn def_de_downcasts_in_process() {
            let t = td(Arc::new(MyDef {
                name: "a".to_string(),
                n: 7,
            }));
            assert_eq!(
                t.def_de::<MyDef>(),
                &MyDef {
                    name: "a".to_string(),
                    n: 7
                }
            );
        }

        #[test]
        fn def_de_materializes_serialized_blob() {
            let original = MyDef {
                name: "a".to_string(),
                n: 7,
            };
            // Serialize as a RawDef would cross the wire, then wrap as bytes.
            let bytes = serde_json::to_vec(&original).expect("serialize");
            let t = td(Arc::new(
                RawDefBytes::from_json_slice(&bytes).expect("wrap"),
            ));
            assert_eq!(t.def_de::<MyDef>(), &original);
        }

        #[test]
        fn raw_def_bytes_reserializes_to_original() {
            let original = MyDef {
                name: "a".to_string(),
                n: 7,
            };
            let bytes = serde_json::to_vec(&original).expect("serialize");
            let t = td(Arc::new(
                RawDefBytes::from_json_slice(&bytes).expect("wrap"),
            ));
            // Re-serializing the (round-tripped) raw_def yields the original.
            let reser = serde_json::to_value(&*t.raw_def).expect("reserialize");
            assert_eq!(reser, serde_json::json!({"name": "a", "n": 7}));
        }

        #[test]
        fn raw_def_bytes_carries_the_blob_verbatim() {
            // Key order, whitespace and number text are the producer's own.
            let blob = br#"{"z": 1, "a": [1.50, {"y": 2, "b": 3}]}"#;
            let raw = RawDefBytes::from_json_slice(blob).expect("wrap");
            assert_eq!(raw.json().as_bytes(), blob);
        }

        #[test]
        fn raw_def_bytes_serializes_with_sorted_keys() {
            // `inspect def` prints a round-tripped def with sorted keys.
            let raw =
                RawDefBytes::from_json_slice(br#"{"z": 1, "a": {"y": 2, "b": 3}}"#).expect("wrap");
            assert_eq!(
                serde_json::to_string(&raw).expect("serialize"),
                r#"{"a":{"b":3,"y":2},"z":1}"#
            );
        }

        #[test]
        fn raw_def_bytes_rejects_malformed_json() {
            assert!(RawDefBytes::from_json_slice(b"").is_err());
            assert!(RawDefBytes::from_json_slice(b"{\"a\":").is_err());
            assert!(RawDefBytes::from_json_slice(b"{} {}").is_err());
        }
    }

    /// Input annotation on an [`InputMode::Tool`] input. When the tool does not
    /// produce exactly one file, the engine fails the consumer and appends this
    /// text to the error. The engine's own advice is generic; a consumer that
    /// knows how its tools are declared can say how to fix one.
    ///
    /// The text is diagnostic, so it is **off every hash**: [`Input`]'s
    /// [`Hash`] leaves this key out, so changing the wording re-keys nothing.
    pub const TOOL_HINT_ANNOTATION: &str = "tool_hint";

    /// Input annotation opting a dep into the sandbox's `source_map.json`,
    /// which names the producer of each of its files. The value must be the
    /// string `"true"`; absent (the default), the input is left out of it.
    ///
    /// It is how a run is told a producer's address, so the consumer's cache
    /// key holds the whole address of an input carrying it, a group's members
    /// included: see [`Input::origin_id`].
    pub const SOURCE_MAP_ANNOTATION: &str = "source_map";

    /// Whether an input with `annotations` opted into the source map
    /// ([`SOURCE_MAP_ANNOTATION`]).
    pub fn wants_source_map(annotations: &std::collections::BTreeMap<String, String>) -> bool {
        annotations
            .get(SOURCE_MAP_ANNOTATION)
            .is_some_and(|v| v == "true")
    }

    #[derive(Clone, Serialize, serde::Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct Input {
        pub r#ref: TargetAddr,
        pub mode: InputMode,
        /// Where the run reads this input: the driver's own value, opaque to
        /// everything else. The host compares it for equality and binds its
        /// bytes in the target's cache key; nothing splits it, matches a
        /// prefix of it or shows it as something the author wrote.
        ///
        /// What a driver must hold to, since a wrong id is a stale result:
        ///
        /// 1. It names where the run reads the input, not which entry of a
        ///    list the input is.
        /// 2. Inputs the run treats as one unordered set share one id. The
        ///    key then holds neither their order nor the order of the files
        ///    inside one of them, so the driver sorts what the run is shown,
        ///    or refuses more than one; it never picks the first of several.
        ///    A position goes in the id only when the order changes the
        ///    result.
        /// 3. It holds no producer's address: renaming a dep that produces
        ///    the same bytes must not move a consumer's key.
        /// 4. A driver whose result holds producers' addresses annotates the
        ///    input [`SOURCE_MAP_ANNOTATION`]`=true`, the way to get them. The
        ///    key then holds the address as well.
        /// 5. An input merged from a `transitive` gets an id the driver makes
        ///    for the place it joins, distinct from every id of the target's
        ///    own inputs. A sandbox `Dep.id` or `Tool.id` is not one.
        pub origin_id: String,
        pub annotations: std::collections::BTreeMap<String, String>,
        /// Contributes its hashout to the parent's hashin. Default true.
        /// Set false for inputs that materialize at runtime but must not
        /// alter the parent's cache key (e.g. `runtime_deps`).
        pub hashed: bool,
        /// Materialized into the sandbox and surfaced through link routing
        /// (SRC_*/LIST_*/tools/etc). Default true. Set false for inputs that
        /// only contribute their hashout to the parent (e.g. `hash_deps`).
        pub runtime: bool,
        /// Where the target declared this input, for a failure of it to name
        /// ([`InputOrigin::label`]). Set by whoever builds the input, beside
        /// the `origin_id` it formats; nothing ever reads it back out of
        /// `origin_id`.
        ///
        /// **Off every hash and off the serialized def**: the [`Hash`] impl
        /// below leaves it out, and serde skips it, so a def's hash, its
        /// `raw_def` bytes and every cache key are the same whatever it holds.
        /// It crosses the plugin seam on its own proto field.
        #[serde(skip)]
        pub origin: InputOrigin,
        /// The name the target's author gave this dep (`deps = {"lib":
        /// [...]}`), or the name of the driver's own option it is in (`src`).
        /// Empty for a dep with no name, which goes by the option
        /// [`origin`](Self::origin) gives, if any (`deps`).
        ///
        /// An approval notice shows an input by it, or by that option when it
        /// is empty. Expansion of a transparent def selects by it: such a def
        /// names every dep or none. A member that expansion places in a
        /// consumer's inputs carries the consumer's name for the group, not
        /// the group's own name for the member. It is not in the cache key's
        /// record of the input: where the run reads the input is
        /// [`Input::origin_id`]'s to say.
        ///
        /// It crosses the plugin protocol. The interface before that one has no
        /// field for it, and refuses a def that names an input rather than
        /// drop the name.
        ///
        /// Hashed and serialized **only when non-empty**. A def that names no
        /// dep then has the same bytes and hash as in a heph that predates the
        /// field, so recorded keys stay valid.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub dep_name: String,
    }

    /// Every field but [`Input::origin`], in declaration order: the bytes a
    /// derived impl writes without that field. Recorded def hashes hold these
    /// bytes, so they must not change. Destructured, so whoever adds a field
    /// must decide here whether it reaches a hash.
    impl std::hash::Hash for Input {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            let Self {
                r#ref,
                mode,
                origin_id,
                annotations,
                hashed,
                runtime,
                origin: _,
                dep_name,
            } = self;
            r#ref.hash(state);
            mode.hash(state);
            origin_id.hash(state);
            // Every annotation but the diagnostic tool hint. This writes what
            // `BTreeMap`'s own impl writes (the length, then each pair in key
            // order), so a map without the hint has the hash of the plain map,
            // which recorded def hashes hold.
            let kept = annotations
                .iter()
                .filter(|(key, _)| key.as_str() != TOOL_HINT_ANNOTATION);
            state.write_usize(kept.clone().count());
            for pair in kept {
                pair.hash(state);
            }
            hashed.hash(state);
            runtime.hash(state);
            // Only a named dep writes anything here, so an unnamed one keeps
            // the hash that a heph without this field recorded. The tag starts
            // with a NUL, which no `Addr` hash (the next element of a stream of
            // inputs) can start with, so the stream stays unambiguous.
            if !dep_name.is_empty() {
                state.write(DEP_NAME_HASH_TAG);
                dep_name.hash(state);
            }
        }
    }

    /// Written before a non-empty [`Input::dep_name`] in [`Input`]'s hash.
    const DEP_NAME_HASH_TAG: &[u8] = b"\0dep_name\0";

    impl Input {
        /// Default flags: contributes to both hash and runtime.
        pub fn standard(
            r#ref: TargetAddr,
            mode: InputMode,
            origin_id: String,
            annotations: std::collections::BTreeMap<String, String>,
        ) -> Self {
            Self {
                r#ref,
                mode,
                origin_id,
                annotations,
                hashed: true,
                runtime: true,
                origin: InputOrigin::Unspecified,
                dep_name: String::new(),
            }
        }

        pub fn with_hashed(mut self, hashed: bool) -> Self {
            self.hashed = hashed;
            self
        }

        pub fn with_runtime(mut self, runtime: bool) -> Self {
            self.runtime = runtime;
            self
        }

        pub fn with_origin(mut self, origin: InputOrigin) -> Self {
            self.origin = origin;
            self
        }

        pub fn with_dep_name(mut self, dep_name: impl Into<String>) -> Self {
            self.dep_name = dep_name.into();
            self
        }
    }

    /// Where a target declared one of its inputs: the option it is listed in,
    /// or the deferred reference it came from. A failure of the input shows it
    /// as what the author wrote. Never part of a hash.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum InputOrigin {
        /// Not said: a driver that does not set it. A failure names no
        /// option, and never shows the `origin_id` in its place.
        #[default]
        Unspecified,
        /// `deps`.
        Deps,
        /// `runtime_deps`.
        RuntimeDeps,
        /// `hash_deps`.
        HashDeps,
        /// `tools`.
        Tools,
        /// `scratch`.
        Scratch,
        /// `credentials`.
        Credentials,
        /// A `${read://…}` reference in the target's config.
        Read,
        /// A `${src://…}` reference in the target's config.
        Src,
        /// `runner`: the exec runner the target's command runs inside, named
        /// on the target or by the driver's workspace-wide `runner:` option.
        ///
        /// The host reads this origin for more than a failure's text. A run
        /// whose presented credential files qualify for a rewrite resolves its
        /// `Runner` inputs to tell whether the target will see one. See
        /// `docs/EXEC_RUNNERS.md`. Still never part of a hash.
        Runner,
        /// A `${runtime_read://…}` reference in the target's config: read at
        /// run like `${read://…}`, but never hashed.
        RuntimeRead,
        /// The driver's own: it adds this input itself, and nothing in the
        /// target's config names it (the nix driver's `nix`).
        ///
        /// The host reads this one too. An unhashed input of a target with
        /// `cache.key_on = "inputs"` is refused unless it has this origin, by
        /// which the driver states that the output does not depend on it.
        /// Still never part of a hash.
        Driver,
    }

    impl InputOrigin {
        /// How the declaration reads to its author; `None` when not said.
        pub fn label(self) -> Option<&'static str> {
            Some(match self {
                Self::Unspecified | Self::Driver => return None,
                Self::Deps => "deps",
                Self::RuntimeDeps => "runtime_deps",
                Self::HashDeps => "hash_deps",
                Self::Tools => "tools",
                Self::Scratch => "scratch",
                Self::Credentials => "credentials",
                Self::Read => "${read://}",
                Self::Src => "${src://}",
                Self::Runner => "runner",
                Self::RuntimeRead => "${runtime_read://}",
            })
        }

        /// The option of the declaring call the input is listed in, as the
        /// call spells it: what a diagnostic about the input points at.
        /// `None` when it names no option, and the diagnostic then points at
        /// the call. A `${read://}`, `${runtime_read://}` or `${src://}`
        /// reference can be in any config field, so it names none. Nor does an
        /// input whose builder did not say.
        pub fn field(self) -> Option<&'static str> {
            match self {
                Self::Unspecified | Self::Read | Self::RuntimeRead | Self::Src | Self::Driver => {
                    None
                }
                Self::Deps => Some("deps"),
                Self::RuntimeDeps => Some("runtime_deps"),
                Self::HashDeps => Some("hash_deps"),
                Self::Tools => Some("tools"),
                Self::Scratch => Some("scratch"),
                Self::Credentials => Some("credentials"),
                // A runner the driver's `runner:` default named is in no
                // option of the call, which is then pointed at instead.
                Self::Runner => Some("runner"),
            }
        }
    }

    #[derive(Clone, Hash, PartialEq, Serialize, serde::Deserialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum InputMode {
        Standard,
        Link,
        Tool,
    }

    #[derive(Clone, Serialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct Output {
        pub group: String,
        pub paths: Vec<path::Path>,
    }

    impl Output {
        pub fn new(group: impl Into<String>, paths: Vec<path::Path>) -> Self {
            Self {
                group: group.into(),
                paths,
            }
        }
    }

    /// A group of paths a failed run leaves behind for the human fixing it
    /// (exec's `failure_out`), copied into the target's failure slot.
    ///
    /// Plain [`path::Content`], not [`path::Path`]: `collect` and the codegen
    /// mode mean nothing for a file that is never an output. The group only
    /// labels the failure box's line; the slot layout is workspace-relative.
    #[derive(Clone, Debug, Serialize)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct FailureOutput {
        pub group: String,
        pub paths: Vec<path::Content>,
    }

    impl FailureOutput {
        pub fn new(group: impl Into<String>, paths: Vec<path::Content>) -> Self {
            Self {
                group: group.into(),
                paths,
            }
        }
    }

    pub mod path {
        use serde::Serialize;
        use std::fmt::Display;

        #[derive(Clone, Debug, Hash, Serialize)]
        #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
        pub struct Path {
            pub content: Content,
            pub codegen_tree: CodegenMode,
            pub collect: bool,
        }

        impl Path {
            /// Collected from the sandbox, and not written to the tree.
            pub fn new(content: Content) -> Self {
                Self {
                    content,
                    codegen_tree: CodegenMode::None,
                    collect: true,
                }
            }

            pub fn with_codegen_tree(mut self, codegen_tree: CodegenMode) -> Self {
                self.codegen_tree = codegen_tree;
                self
            }

            pub fn with_collect(mut self, collect: bool) -> Self {
                self.collect = collect;
                self
            }
        }

        /// A declared output path, workspace-root-relative.
        ///
        /// `Glob` is pattern text in the dialect of the `glob` crate, which
        /// the output collector compiles: `?`, `*`, `**` as a whole
        /// component, `[...]` / `[!...]`, and no backslash escape. Pass every
        /// literal part of it, the package directory included, through
        /// [`escape_glob_literal`]. Otherwise a package like `app/[slug]`
        /// reads as a character class and the pattern matches nothing.
        ///
        /// That dialect binds the globs the collector expands (`collect:
        /// true`) and every consumer of them. Two drivers declare
        /// `collect: false` globs in another dialect, describing rather than
        /// collecting: the fs driver's glob output is its `wax` pattern
        /// (`pluginfs`), and the `relocate` driver's is `**`, whatever its
        /// options (`pluginrelocate`). The only reader of those is query
        /// selection (`matcher_target::glob_split`, which takes the leading
        /// literal components as the output's package); nothing collects,
        /// matches or ignores by them.
        #[derive(Clone, Debug, Hash, Serialize)]
        #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
        pub enum Content {
            FilePath(String),
            DirPath(String),
            Glob(String),
        }

        /// `literal` as `Content::Glob` pattern text matching exactly itself:
        /// each of `? * [ ]` becomes a one-character class (`[[]`). A path
        /// with none of them comes back unchanged. [`glob_literal_escape_at`]
        /// reads one back.
        pub fn escape_glob_literal(literal: &str) -> String {
            glob::Pattern::escape(literal)
        }

        /// The character an [`escape_glob_literal`] class at the start of
        /// `pattern` stands for: `[[]`, `[]]`, `[*]` or `[?]`, each three
        /// bytes long. `None` for anything else, a real class included:
        /// `[[x]` and `[!]]` are patterns, not escapes.
        pub fn glob_literal_escape_at(pattern: &str) -> Option<char> {
            match pattern.as_bytes() {
                [b'[', m @ (b'[' | b']' | b'*' | b'?'), b']', ..] => Some(char::from(*m)),
                _ => None,
            }
        }

        /// `pattern` with every [`escape_glob_literal`] class replaced by the
        /// character it stands for; everything else, a real class included,
        /// is left as it is. Borrows when there is nothing to replace. The
        /// inverse of `escape_glob_literal` on text that is all literal.
        pub fn unescape_glob_literal(pattern: &str) -> std::borrow::Cow<'_, str> {
            if !pattern
                .match_indices('[')
                .any(|(i, _)| pattern.get(i..).and_then(glob_literal_escape_at).is_some())
            {
                return std::borrow::Cow::Borrowed(pattern);
            }
            let mut out = String::with_capacity(pattern.len());
            let mut rest = pattern;
            while let Some(at) = rest.find('[') {
                let (literal, from) = rest.split_at(at);
                out.push_str(literal);
                let (c, len) = match glob_literal_escape_at(from) {
                    Some(m) => (m, 3),
                    None => ('[', 1),
                };
                out.push(c);
                rest = from.get(len..).unwrap_or_default();
            }
            out.push_str(rest);
            std::borrow::Cow::Owned(out)
        }

        impl Display for Content {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Content::FilePath(path) => write!(f, "FilePath({})", path),
                    Content::DirPath(path) => write!(f, "DirPath({})", path),
                    Content::Glob(pattern) => write!(f, "Glob({})", pattern),
                }
            }
        }

        /// What happens to the tree after a run: an output path's codegen mode.
        /// A driver sets it from its own config (exec's `codegen` attribute).
        #[derive(Clone, Debug, Default, Hash, PartialEq, Eq)]
        #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
        pub enum CodegenMode {
            /// A plain output: nothing reaches the tree.
            #[default]
            None,
            /// Copied into the tree, beside the sources.
            Copy,
            /// Written back over the tracked files it was produced from.
            ///
            /// `write_on_failure`: also write back what a run that exited with
            /// a code from 1 to 127 left behind, while the target still fails.
            /// exec's `in_place` sets it; `in_place_on_success` does not.
            #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
            InPlace { write_on_failure: bool },
        }

        impl CodegenMode {
            /// [`CodegenMode::InPlace`].
            pub fn in_place(write_on_failure: bool) -> Self {
                Self::InPlace { write_on_failure }
            }
        }

        /// Spelled as unit variants, because readers of `inspect def --json`
        /// expect the plain string `"InPlace"` for exec's `in_place`.
        /// `in_place_on_success` is `"InPlaceOnSuccess"`.
        impl Serialize for CodegenMode {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let (index, name) = match self {
                    CodegenMode::None => (0, "None"),
                    CodegenMode::Copy => (1, "Copy"),
                    CodegenMode::InPlace {
                        write_on_failure: true,
                    } => (2, "InPlace"),
                    CodegenMode::InPlace {
                        write_on_failure: false,
                    } => (3, "InPlaceOnSuccess"),
                };
                s.serialize_unit_variant("CodegenMode", index, name)
            }
        }
    }
}

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ParseResponse {
    pub target_def: targetdef::TargetDef,
}

impl ParseResponse {
    pub fn new(target_def: targetdef::TargetDef) -> Self {
        Self { target_def }
    }
}

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ApplyTransitiveRequest {
    pub request_id: String,
    pub target_def: targetdef::TargetDef,
    pub sandbox: sandbox::Sandbox,
}

impl ApplyTransitiveRequest {
    pub fn new(
        request_id: impl Into<String>,
        target_def: targetdef::TargetDef,
        sandbox: sandbox::Sandbox,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            target_def,
            sandbox,
        }
    }
}

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ApplyTransitiveResponse {
    pub target_def: targetdef::TargetDef,
}

impl ApplyTransitiveResponse {
    pub fn new(target_def: targetdef::TargetDef) -> Self {
        Self { target_def }
    }
}

pub mod inputartifact {
    use hcore::hartifactcontent::Content;
    use std::sync::Arc;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum Type {
        Dep,
        Support,
    }

    /// `Clone` is a second handle on the same content, not a copy of it.
    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct InputArtifact {
        pub r#type: Type,
        pub origin_id: String,
        pub content: Arc<dyn Content>,
    }

    impl InputArtifact {
        pub fn new(r#type: Type, origin_id: impl Into<String>, content: Arc<dyn Content>) -> Self {
            Self {
                r#type,
                origin_id: origin_id.into(),
                content,
            }
        }
    }

    impl std::fmt::Debug for InputArtifact {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("InputArtifact")
                .field("type", &self.r#type)
                .field("origin_id", &self.origin_id)
                .finish_non_exhaustive()
        }
    }
}

/// Whether a driver is told the hash of an input's content, and why not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum InputHash {
    /// It is: the content knows it.
    #[default]
    OfContent,
    /// It isn't: the input's target has `cache.key_on = "inputs"`, so the key
    /// of the target that runs covers this text in the hash's place, and two
    /// contents can have one key. What is ordered by the hash is ordered by
    /// this instead. It is not a hash of the content, and a driver must not
    /// use it.
    KeyedOnInputs(std::sync::Arc<str>),
    /// It isn't: the target that runs doesn't hash the input
    /// (`Input.hashed`), so its key says nothing of it.
    Unhashed,
    /// It isn't, as a plugin sees it: heph sent no hash, and not the reason.
    NotSent,
}

#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RunInput {
    /// Its content is for heph's own staging too, so it knows its hash
    /// whatever `hash` says. A driver asks [`RunInput::hashout`].
    pub artifact: inputartifact::InputArtifact,
    pub hash: InputHash,
    pub origin_id: String,
    /// The target that produced this artifact, used for source map generation.
    pub source_addr: Addr,
    /// If non-empty, only these file paths are exposed from this input's unpacked artifacts.
    pub filters: Vec<String>,
    pub annotations: std::collections::BTreeMap<String, String>,
}

impl RunInput {
    /// With the `origin_id` of `artifact`, its hash known, and neither filters
    /// nor annotations.
    pub fn new(artifact: inputartifact::InputArtifact, source_addr: Addr) -> Self {
        Self {
            origin_id: artifact.origin_id.clone(),
            artifact,
            hash: InputHash::OfContent,
            source_addr,
            filters: Vec::new(),
            annotations: std::collections::BTreeMap::new(),
        }
    }

    /// The hash of the input's content, for a driver whose output may depend
    /// on it. `None`: the key of the target that runs doesn't cover it, since
    /// the input's target has `cache.key_on = "inputs"`, or the input isn't
    /// hashed. An output made from it would then differ under one key.
    ///
    /// Fails for a content that has no hash.
    pub fn hashout(&self) -> anyhow::Result<Option<String>> {
        match self.hash {
            InputHash::OfContent => {
                let from = || format!("the hash of the content of {}", self.source_addr);
                let hashout = self.artifact.content.hashout().with_context(from)?;
                anyhow::ensure!(!hashout.is_empty(), "{} is not known", from());
                Ok(Some(hashout))
            }
            InputHash::KeyedOnInputs(_) | InputHash::Unhashed | InputHash::NotSent => Ok(None),
        }
    }
}

pub mod outputartifact {
    use hcore::hartifactcontent::{Content as HContent, WalkEntry, WalkEntryKind};
    use std::fs::File;
    use std::io;
    use std::io::Read;
    use std::path::PathBuf;

    #[derive(Clone, Debug, PartialEq, Eq)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum Type {
        Output,
        Log,
        SupportFile,
    }

    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct ContentRaw {
        pub data: Vec<u8>,
        pub path: String,
        pub x: bool,
    }

    impl ContentRaw {
        /// Not executable.
        pub fn new(data: impl Into<Vec<u8>>, path: impl Into<String>) -> Self {
            Self {
                data: data.into(),
                path: path.into(),
                x: false,
            }
        }

        pub fn with_x(mut self, x: bool) -> Self {
            self.x = x;
            self
        }
    }

    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct ContentFile {
        pub source_path: String,
        pub out_path: String,
        pub x: bool,
        /// When true, `source_path` is a durable workspace source file (not a
        /// sandbox-produced output) and is safe to reference by path for the
        /// whole build. The engine's local-cache write skips tar-packing such
        /// an artifact on the *uncached* (tmp) path, and a consumer reads the
        /// source directly: see [`Engine::cache_locally`]. Only set by source
        /// providers (e.g. `@heph/fs:file`). A driver whose output lives in a
        /// sandbox that is cleaned after caching MUST leave this false, or the
        /// file is gone before the consumer reads it.
        ///
        /// [`Engine::cache_locally`]: ../../../../engine/index.html
        pub passthrough: bool,
    }

    impl ContentFile {
        /// Not executable, and no [`passthrough`](Self::passthrough).
        pub fn new(source_path: impl Into<String>, out_path: impl Into<String>) -> Self {
            Self {
                source_path: source_path.into(),
                out_path: out_path.into(),
                x: false,
                passthrough: false,
            }
        }

        pub fn with_x(mut self, x: bool) -> Self {
            self.x = x;
            self
        }

        pub fn with_passthrough(mut self, passthrough: bool) -> Self {
            self.passthrough = passthrough;
            self
        }
    }

    /// A container (tar/cpio) the driver already wrote to disk.
    #[derive(Clone, Debug)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct ContentPath {
        pub path: String,
        /// True when `path` is a temp file the driver produced for the engine
        /// and will never read again. For a sandbox-collected output tar, the
        /// cache write may then hand the file over whole (a rename, no bytes
        /// copied) instead of streaming it, and `path` is gone once the write
        /// returns. For a `failure_out` tar, the engine frees it once it is
        /// unpacked into the failure slot.
        ///
        /// Leave false for anything the producer still owns: the engine copies
        /// out of it and the file is untouched. Like
        /// [`ContentFile::passthrough`], this does not cross the plugin ABI (no
        /// proto field), so an out-of-process driver's containers are always
        /// copied.
        pub owned: bool,
    }

    impl ContentPath {
        /// A file the engine may consume: see [`ContentPath::owned`].
        pub fn owned(path: impl Into<String>) -> Self {
            Self {
                path: path.into(),
                owned: true,
            }
        }

        /// A file the producer keeps: the engine reads it and leaves it alone.
        pub fn borrowed(path: impl Into<String>) -> Self {
            Self {
                path: path.into(),
                owned: false,
            }
        }
    }

    /// A zero-copy, path-rewritten view over an artifact the driver received as
    /// an *input*: see [`hcore::hartifactcontent::view`].
    ///
    /// This is how a target relocates or filters another target's outputs
    /// without copying them: no sandbox, no subprocess, and no second copy of
    /// the bytes in the cache. The target that returns it must declare itself
    /// uncacheable, because the view has no durable bytes of its own. It
    /// borrows those of its source, as [`ContentFile::passthrough`] borrows
    /// those of a workspace file. The engine does not enforce this: it packs
    /// and stores a view from a *cacheable* target, which is wasteful but not
    /// wrong.
    ///
    /// Host-only: a view holds a live `Arc<dyn Content>` into the host's cache,
    /// so it cannot cross the plugin ABI (see
    /// [`output_artifact_to_pb`](../../../plugin_abi/convert/run/artifact/fn.output_artifact_to_pb.html)).
    /// Only in-process built-in drivers construct one.
    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct ContentView {
        pub view: std::sync::Arc<hcore::hartifactcontent::ViewContent>,
    }

    impl ContentView {
        pub fn new(view: std::sync::Arc<hcore::hartifactcontent::ViewContent>) -> Self {
            Self { view }
        }
    }

    /// A content an in-process engine component produced and owns, handed
    /// to consumers as is: a plugin asset target's file, read from the
    /// plugin store once fetched (see [`HContent::pending`]).
    ///
    /// Like a view it owns no bytes the heph cache should keep, so on the
    /// uncached path it is a passthrough and is never written to the cache;
    /// and like a view it is host-only, refused at the plugin ABI.
    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct ContentInProcess {
        pub content: std::sync::Arc<dyn HContent>,
    }

    impl ContentInProcess {
        pub fn new(content: std::sync::Arc<dyn HContent>) -> Self {
            Self { content }
        }
    }

    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub enum Content {
        File(ContentFile),
        Raw(ContentRaw),
        TarPath(ContentPath),
        CpioPath(ContentPath),
        View(ContentView),
        InProcess(ContentInProcess),
    }

    #[derive(Clone)]
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    pub struct OutputArtifact {
        pub group: String,
        pub name: String,
        pub r#type: Type,
        pub content: Content,
        pub hashout: String,
    }

    impl OutputArtifact {
        /// With no name, in the output group with no name.
        pub fn new(r#type: Type, content: Content, hashout: impl Into<String>) -> Self {
            Self {
                group: String::new(),
                name: String::new(),
                r#type,
                content,
                hashout: hashout.into(),
            }
        }

        pub fn with_group(mut self, group: impl Into<String>) -> Self {
            self.group = group.into();
            self
        }

        pub fn with_name(mut self, name: impl Into<String>) -> Self {
            self.name = name.into();
            self
        }
    }

    impl HContent for OutputArtifact {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            Ok(match &self.content {
                Content::Raw(raw) => Box::new(io::Cursor::new(raw.data.clone())),
                Content::File(file) => Box::new(File::open(&file.source_path)?),
                Content::TarPath(p) => Box::new(File::open(&p.path)?),
                Content::CpioPath(p) => Box::new(File::open(&p.path)?),
                Content::View(v) => v.view.reader()?,
                Content::InProcess(c) => c.content.reader()?,
            })
        }

        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(match &self.content {
                Content::Raw(raw) => Box::new(std::iter::once(Ok(WalkEntry {
                    path: PathBuf::from(&raw.path),
                    kind: WalkEntryKind::File {
                        size: raw.data.len() as u64,
                        data: Box::new(io::Cursor::new(raw.data.clone())),
                        x: raw.x,
                    },
                }))),
                Content::File(file) => Box::new(std::iter::once((|| {
                    // An open and an `fstat` resolve the path once; a `stat`
                    // by path and an open resolve it twice.
                    let f = File::open(&file.source_path)?;
                    let size = f.metadata()?.len();
                    Ok(WalkEntry {
                        path: PathBuf::from(&file.out_path),
                        kind: WalkEntryKind::File {
                            data: Box::new(f),
                            x: file.x,
                            size,
                        },
                    })
                })())),
                Content::TarPath(p) => Box::new(hcore::hartifactcontent::tar::TarWalker::new(
                    File::open(&p.path)?,
                )?),
                #[expect(clippy::unimplemented, reason = "cpio format is not yet implemented")]
                Content::CpioPath(_) => unimplemented!("cpio is not implemented"),
                Content::View(v) => v.view.walk()?,
                Content::InProcess(c) => c.content.walk()?,
            })
        }

        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.hashout.clone())
        }

        /// Delegated for a view so the path set comes from the source's
        /// header-only scan rather than the default walk-and-discard.
        fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
            match &self.content {
                Content::View(v) => v.view.entry_paths(),
                Content::InProcess(c) => c.content.entry_paths(),
                _ => self.walk()?.map(|r| r.map(|e| e.path)).collect(),
            }
        }

        fn byte_size(&self) -> Option<u64> {
            match &self.content {
                Content::View(v) => v.view.byte_size(),
                Content::InProcess(c) => c.content.byte_size(),
                _ => None,
            }
        }

        fn pending(&self) -> Option<futures::future::BoxFuture<'static, anyhow::Result<()>>> {
            match &self.content {
                Content::View(v) => v.view.pending(),
                Content::InProcess(c) => c.content.pending(),
                _ => None,
            }
        }
    }
}

/// A scratch cache the host has resolved, locked and created for this run.
///
/// The driver only symlinks `path` (relative to the target's cwd) to `dir`, and
/// sets `env` to `dir`. The host handles the rest, which is deliberately not
/// visible here: which declaration this came from, how the slot was keyed, and
/// which lock is held.
///
/// `dir` is the *canonical* slot path, not the mount in the sandbox. Tools write
/// absolute paths into their cache entries, so every consumer must see the same
/// string for the same cache. Otherwise the cache is there but never hits.
#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ScratchMount {
    /// The declaring target, for diagnostics.
    pub addr: Addr,
    /// Mount point relative to the target's cwd. Empty: it is linked nowhere, and
    /// only `env` says where the directory is. Otherwise as the scratch target's
    /// author wrote it (`./cache`, `cache/`), never absolute and never leading
    /// out of the sandbox.
    pub path: String,
    /// Environment variable that carries `dir`.
    pub env: String,
    /// Canonical slot directory. Already created; the mount points here.
    pub dir: PathBuf,
}

impl ScratchMount {
    pub fn new(
        addr: Addr,
        path: impl Into<String>,
        env: impl Into<String>,
        dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            addr,
            path: path.into(),
            env: env.into(),
            dir: dir.into(),
        }
    }
}

/// The largest a single presented environment value may be.
///
/// An environment value holds the material itself, unlike a presentation file,
/// which is passed by path. So it counts towards `execve`'s `ARG_MAX`. Without
/// this limit, a value that is too large shows up only as a spawn failure.
/// Present anything larger with `files`.
///
/// The limit is far above every real credential (a session token is a few
/// kilobytes, a JWT rarely more) and far below the smallest `ARG_MAX` on any
/// supported target.
pub const CREDENTIAL_ENV_MAX_BYTES: usize = 32 * 1024;

/// A credential the host resolved, acquired and materialized for this run.
///
/// It deliberately holds as little as possible. The chain that produced the
/// credential, which source won and when it expires stay with the host: a driver
/// only gives its child an environment.
///
/// Presentation **files** are not in this type. The host wrote them under the
/// run's `sandbox_dir` at `0600`, and deletes them when the run ends, whatever
/// its outcome. The `env` values that point at them already hold their paths. So
/// a driver that only applies `env` and `path_prefix` is a complete
/// implementation.
///
/// `Debug` is hand-written: of `env` it shows the names, of `redact` how many
/// there are, and never a value.
#[derive(Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct CredentialMount {
    /// The declaring target, for diagnostics.
    pub addr: Addr,
    /// Runtime environment for the target. Never hashed and never `pass_env`, so
    /// it cannot reach a def hash.
    pub env: std::collections::BTreeMap<String, String>,
    /// Directories to put on `PATH` right after the target's own tools, so a
    /// declared tool of the same name wins, and ahead of everything else.
    ///
    /// Only a credential-helper protocol that resolves its helper by
    /// executable name needs this: nothing else would find a credential's
    /// `<tool>-credential-heph-<id>` shim. Each credential's mount lists the
    /// directory holding its own shim, while the tool's config variable names
    /// the target's one merged config.
    pub path_prefix: Vec<std::path::PathBuf>,
    /// Every material value this target's output must be scrubbed of.
    ///
    /// Redact at the **output tee**, before bytes reach disk, not where the log
    /// is displayed. The captured log is packed into the cache as an artifact,
    /// and copied into the failure event, the JSON output and the CI report.
    ///
    /// Best effort: a value shorter than [`REDACT_MIN_LEN`] is not scrubbed,
    /// because that would corrupt ordinary output.
    pub redact: Vec<String>,
    /// This credential's own netrc file, holding only its entries, when it
    /// presents as `heph.auth.netrc`.
    ///
    /// `env["NETRC"]` is the consumer's **merged** netrc: every netrc
    /// credential of one target shares one file, because `NETRC` names one
    /// file. So a driver that needs to know which credential covers a host
    /// (`http_fetch`, for its messages) reads this one instead. A path, never
    /// material, and never hashed.
    pub netrc: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for CredentialMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            addr,
            env,
            path_prefix,
            redact,
            netrc,
        } = self;
        f.debug_struct("CredentialMount")
            .field("addr", addr)
            .field("env_names", &env.keys().collect::<Vec<_>>())
            .field("path_prefix", path_prefix)
            .field("redact_count", &redact.len())
            .field("netrc", netrc)
            .finish()
    }
}

#[cfg(test)]
mod credential_mount_tests {
    use super::CredentialMount;

    #[test]
    fn debug_shows_no_secret() {
        let mount = CredentialMount {
            env: [("TOKEN".to_owned(), "sup3r-secret".to_owned())].into(),
            redact: vec!["sup3r-secret".to_owned()],
            ..Default::default()
        };
        let shown = format!("{mount:?}");
        assert!(shown.contains("TOKEN"), "{shown}");
        assert!(!shown.contains("sup3r"), "{shown}");
    }
}

/// The shortest material value worth scrubbing from a target's output.
///
/// Redaction replaces substrings in a byte stream, so redacting a short secret
/// also corrupts ordinary output that contains the same bytes: `"1"` would
/// rewrite every number a build prints. Eight bytes is short enough to cover
/// every real token, and long enough that ordinary output almost never matches.
///
/// A credential whose material is shorter than this is **not** redacted.
pub const REDACT_MIN_LEN: usize = 8;

/// How long a target's run may take: the `timeout` attribute, e.g.
/// `timeout = "10m"`, `"1h30m"`, or `90` (a bare number is seconds, the same
/// grammar as every other duration heph reads, [`hcore::units::parse_duration`]).
///
/// A driver carries it as a `timeout: Option<Timeout>` field on its spec and
/// moves it onto [`TargetDef::timeout`](targetdef::TargetDef::timeout); the
/// **engine** enforces it, so a driver does nothing else with it. It is never
/// hashed, and has no `Hash` impl, so nothing can start hashing it by
/// accident.
///
/// Stored as a non-zero whole number of milliseconds, which is exactly what
/// crosses the plugin ABI (`TargetDef.timeout_ms`): zero and a sub-millisecond
/// remainder are unrepresentable rather than checked for. "No limit" is
/// `None`, never a zero timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeout(std::num::NonZeroU64);

impl Timeout {
    /// A timeout of `d`; refuses zero, a sub-millisecond remainder, and
    /// anything over `u64::MAX` milliseconds.
    pub fn new(d: std::time::Duration) -> anyhow::Result<Self> {
        if !d.subsec_nanos().is_multiple_of(1_000_000) {
            anyhow::bail!("`timeout` {d:?} is not a whole number of milliseconds");
        }
        let ms = u64::try_from(d.as_millis())
            .map_err(|_overflow| anyhow::anyhow!("`timeout` {d:?} is too long"))?;
        Self::from_millis(ms)
    }

    /// From the wire's `timeout_ms`; refuses zero.
    pub fn from_millis(ms: u64) -> anyhow::Result<Self> {
        std::num::NonZeroU64::new(ms).map(Self).ok_or_else(|| {
            anyhow::anyhow!(
                "`timeout` must be above zero; leave it out for no limit, or write e.g. \"10m\""
            )
        })
    }

    /// For the wire's `timeout_ms`: exactly what is stored.
    pub fn as_millis(self) -> u64 {
        self.0.get()
    }

    pub fn duration(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.0.get())
    }

    /// Read a `timeout` value: a whole number of seconds above zero, or a
    /// duration string (`"30s"`, `"10m"`, `"1h30m"`).
    pub fn from_value(v: &Value) -> anyhow::Result<Self> {
        let d = match v {
            Value::String(s) => {
                hcore::units::parse_duration(s).with_context(|| format!("`timeout` {s:?}"))?
            }
            Value::Int(n) => {
                std::time::Duration::from_secs(u64::try_from(*n).map_err(|_negative| {
                    anyhow::anyhow!("`timeout` must be above zero, got {n}")
                })?)
            }
            Value::Uint(n) => std::time::Duration::from_secs(*n),
            other => anyhow::bail!(
                "`timeout` must be a duration such as \"10m\" or a number of seconds, got {other:?}"
            ),
        };
        Self::new(d)
    }
}

/// Exact, as declared ([`hcore::units::format_duration`]): `10m`, `1m30s`,
/// `1h5s`. A declared limit must read back as written, which the TUI's padded,
/// two-unit format does not do past an hour.
impl Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hcore::units::format_duration(self.duration()))
    }
}

/// Whole milliseconds, exact (the field is named `timeout_ms`).
impl Serialize for Timeout {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.as_millis())
    }
}

/// How old a target's **local** cache entry may get before it stops being a
/// hit: `cache = {"max_age_local": "24h"}`. An entry older than this is a miss,
/// and the target re-runs and replaces it. For a target that reads slowly
/// changing live state, such as a cluster's connection file.
///
/// Setting it also turns the remote cache off for the target, read and write
/// ([`CacheConfig::remote`](targetdef::CacheConfig::remote)): the remote keeps
/// no write time, so a remote hit would bring the stale entry back.
///
/// The engine measures it (from the entry's write time in the local cache, at
/// the root request's start), so a driver only carries it. It is never hashed,
/// and has no `Hash` impl, so nothing can start hashing it by accident:
/// changing it re-uses nothing and invalidates nothing.
///
/// Stored as a non-zero whole number of milliseconds, which is what crosses the
/// plugin ABI (`CacheConfig.max_age_local_ms`), like [`Timeout`]. Zero is
/// refused: a target that should never reuse its entry says `cache = False`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxAgeLocal(std::num::NonZeroU64);

impl MaxAgeLocal {
    /// A max age of `d`; refuses zero, a sub-millisecond remainder, and
    /// anything over `u64::MAX` milliseconds.
    pub fn new(d: std::time::Duration) -> anyhow::Result<Self> {
        if !d.subsec_nanos().is_multiple_of(1_000_000) {
            anyhow::bail!("`cache.max_age_local` {d:?} is not a whole number of milliseconds");
        }
        let ms = u64::try_from(d.as_millis())
            .map_err(|_overflow| anyhow::anyhow!("`cache.max_age_local` {d:?} is too long"))?;
        Self::from_millis(ms)
    }

    /// From the wire's `max_age_local_ms`; refuses zero.
    pub fn from_millis(ms: u64) -> anyhow::Result<Self> {
        std::num::NonZeroU64::new(ms).map(Self).ok_or_else(|| {
            anyhow::anyhow!(
                "`cache.max_age_local` must be above zero; a target that should never reuse \
                 its entry says `cache = False`"
            )
        })
    }

    /// For the wire's `max_age_local_ms`: exactly what is stored.
    pub fn as_millis(self) -> u64 {
        self.0.get()
    }

    pub fn duration(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.0.get())
    }

    /// Read a `max_age_local` value: a duration string (`"1h"`, `"24h"`,
    /// `"1h30m"`) or a whole number of seconds above zero. This is the grammar
    /// of every duration heph reads ([`hcore::units::parse_duration`]).
    pub fn from_value(v: &Value) -> anyhow::Result<Self> {
        let d = match v {
            Value::String(s) => hcore::units::parse_duration(s)
                .with_context(|| format!("`cache.max_age_local` {s:?}"))?,
            Value::Int(n) => {
                std::time::Duration::from_secs(u64::try_from(*n).map_err(|_negative| {
                    anyhow::anyhow!("`cache.max_age_local` must be above zero, got {n}")
                })?)
            }
            Value::Uint(n) => std::time::Duration::from_secs(*n),
            other => anyhow::bail!(
                "`cache.max_age_local` must be a duration such as \"24h\" or a number of \
                 seconds, got {other:?}"
            ),
        };
        Self::new(d)
    }
}

/// Exact, as declared ([`hcore::units::format_duration`]), like [`Timeout`].
impl Display for MaxAgeLocal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hcore::units::format_duration(self.duration()))
    }
}

/// Whole milliseconds, exact (the field is named `max_age_local_ms`).
impl Serialize for MaxAgeLocal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.as_millis())
    }
}

/// What a target declares it reserves from the engine's resource pools, **as
/// written**: each declared pool's amount as text (`"0.5"`, `"2G"`, `"1"`).
///
/// A pool's unit is in the engine's config, which a driver never sees. So a
/// driver only checks the shape: a dict of pool name to a number or a string.
/// The engine parses each amount against its pool's unit when it links the def
/// ([`parse`](Self::parse) → [`Demand`]), where an error still names the target.
///
/// A driver builds it with [`from_config`](Self::from_config) in its `parse`
/// and sets [`TargetDef::resources`](targetdef::TargetDef::resources). A
/// driver whose targets cost something other than the engine's default
/// advertises it as an ordinary entry ([`advertise`](Self::advertise)), which
/// the target's own declaration of that pool overrides. It is never hashed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Resources {
    declared: std::collections::BTreeMap<crate::provider::PoolName, String>,
}

/// `2^53`: an `f64` holds every integer up to here exactly, and none above it
/// reliably. A float that is an exact integer up to here, as a computed amount
/// may be (`4 * 0.5`), is read as that integer.
const MAX_EXACT_INT_FLOAT: f64 = 9_007_199_254_740_992.0;

impl Resources {
    /// The `target()` config key a declaration rides on.
    pub const CONFIG_KEY: &'static str = "resources";
    /// The most pools one target may name.
    pub const MAX_POOLS: usize = 16;
    /// Micro-CPUs in one CPU: the `cpu` pool's unit.
    pub const MICROS_PER_CPU: u64 = hcore::capacity::MICROS_PER_CPU;
    /// What a target that declares no `cpu` reserves: one CPU.
    pub const DEFAULT_CPU_MICROS: u64 = Self::MICROS_PER_CPU;
    /// The `cpu` the `fs` and `relocate` drivers advertise for a target that
    /// declares none: 0, so it reserves nothing and is admitted at once, never
    /// queueing behind a cpu request.
    pub const VIEW_CPU: &'static str = "0";
    /// The `cpu` an IO-bound driver (`http`, an image plugin's pull, push, load, index,
    /// image and `compress = False` layer, `go.download`) advertises for a
    /// target that declares none: 0.1 CPU, so ten downloads share one CPU instead of each taking a
    /// whole one while it waits on the network.
    pub const IO_CPU: &'static str = "0.1";

    pub fn new() -> Self {
        Self::default()
    }

    /// Parse the `resources` key of a target's config. Absent or `None` is
    /// no declaration.
    ///
    /// The only parser of the key. Errors describe the value, not the target:
    /// the caller (the driver's `parse`) adds which target it was.
    pub fn from_config(config: &HashMap<String, Value>) -> anyhow::Result<Self> {
        match config.get(Self::CONFIG_KEY) {
            None => Ok(Self::default()),
            Some(v) => Self::from_value(v),
        }
    }

    /// Read a `resources` value: `None`, or a dict of pool name to amount,
    /// each amount a number ≥ 0 or a string. Only the shape is checked here;
    /// what an amount means is its pool's unit's, which the engine applies
    /// ([`parse`](Self::parse)).
    ///
    /// A number is kept as its decimal text. A float that is an exact integer
    /// up to 2^53 counts as that integer; an integral float above 2^53 is
    /// refused, since it may not be what was written.
    pub fn from_value(v: &Value) -> anyhow::Result<Self> {
        let map = match v {
            Value::Null() => return Ok(Self::default()),
            Value::Map(m) => m,
            other => anyhow::bail!(
                "`resources` must be a dict of pool name to amount, e.g. {{\"cpu\": 2}}; got {}",
                value_kind(other)
            ),
        };
        if map.len() > Self::MAX_POOLS {
            anyhow::bail!(
                "`resources` names {} pools; at most {} are allowed",
                map.len(),
                Self::MAX_POOLS
            );
        }
        let mut out = std::collections::BTreeMap::new();
        // Sorted, so the error for a dict with two bad keys is always the same one.
        for (k, v) in map.iter().sorted_by(|a, b| a.0.cmp(b.0)) {
            let pool = crate::provider::PoolName::try_from(k.as_str())
                .with_context(|| format!("in `resources` key {k:?}"))?;
            let amount = amount_text(v).with_context(|| format!("in `resources.{pool}`"))?;
            out.insert(pool, amount);
        }
        Ok(Self { declared: out })
    }

    /// Build from wire pairs (`pb::TargetDef.resources`), checking every name
    /// and the pool count as [`from_value`](Self::from_value) does.
    pub fn try_from_pairs(
        pairs: impl IntoIterator<Item = (String, String)>,
    ) -> anyhow::Result<Self> {
        let mut out = Self::default();
        for (k, v) in pairs {
            out.insert(crate::provider::PoolName::try_from(k)?, v)?;
        }
        Ok(out)
    }

    /// What heph sent to a plugin, held to nothing: heph has checked it, and a
    /// later heph may allow more pools or other names than this build knows.
    #[doc(hidden)]
    pub fn received(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        let pool = crate::provider::PoolName::received;
        Self {
            declared: pairs.into_iter().map(|(k, v)| (pool(k), v)).collect(),
        }
    }

    /// Every declared amount parsed in its pool's unit, `unit_of` naming the
    /// unit of each pool the engine has (`None`: not a pool, an error).
    /// Errors name the pool, not the target; the engine adds which target it
    /// was.
    pub fn parse(
        &self,
        unit_of: impl Fn(&str) -> Option<hcore::capacity::Unit>,
    ) -> anyhow::Result<Demand> {
        let mut declared = std::collections::BTreeMap::new();
        for (pool, text) in &self.declared {
            let unit =
                unit_of(pool.as_str()).ok_or_else(|| anyhow::anyhow!("{pool} is not a pool"))?;
            let amount = unit
                .parse(text)
                .with_context(|| format!("`resources.{pool}` is in {unit}"))?;
            declared.insert(pool.clone(), amount);
        }
        Ok(Demand { declared })
    }

    /// Declare `amount` (as written) of `pool`, replacing an earlier
    /// declaration of it. Fails when it would be the
    /// [`MAX_POOLS`](Self::MAX_POOLS)+1th pool.
    pub fn insert(
        &mut self,
        pool: crate::provider::PoolName,
        amount: String,
    ) -> anyhow::Result<Option<String>> {
        if self.declared.len() >= Self::MAX_POOLS && !self.declared.contains_key(&pool) {
            anyhow::bail!(
                "cannot declare pool {pool}: a target names at most {} pools",
                Self::MAX_POOLS
            );
        }
        Ok(self.declared.insert(pool, amount))
    }

    /// `self`, with `amount` (as written) of `pool` when the target did not
    /// declare `pool` itself: the driver advertising what its targets cost.
    /// The target's own declaration wins. The entry is an ordinary one: it
    /// crosses the plugin ABI, shows in `heph inspect def` and, like every
    /// declaration, is never hashed. Fails when it would be the
    /// [`MAX_POOLS`](Self::MAX_POOLS)+1th pool.
    ///
    /// For a driver whose targets cost other than the engine's default `cpu`
    /// of one CPU (`fs` and `relocate` advertise
    /// [`VIEW_CPU`](Self::VIEW_CPU), the IO-bound drivers
    /// [`IO_CPU`](Self::IO_CPU)).
    pub fn advertise(
        mut self,
        pool: crate::provider::PoolName,
        amount: &str,
    ) -> anyhow::Result<Self> {
        if !self.declared.contains_key(&pool) {
            let name = pool.to_string();
            self.insert(pool, amount.to_owned())
                .with_context(|| format!("advertising `resources.{name}`"))?;
        }
        Ok(self)
    }

    /// Whether nothing was declared (the target reserves the defaults).
    pub fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }

    /// How many pools were declared.
    pub fn len(&self) -> usize {
        self.declared.len()
    }

    /// The declared amount of `pool` as written, `None` when undeclared.
    pub fn declared(&self, pool: &str) -> Option<&str> {
        self.declared.get(pool).map(String::as_str)
    }

    /// The declared pools and their amounts as written, in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&crate::provider::PoolName, &str)> {
        self.declared.iter().map(|(k, v)| (k, v.as_str()))
    }
}

/// What a target reserves, parsed: each declared pool's amount in its unit's
/// base (micro-CPUs, bytes, a count). Built by the engine at link from the
/// def's [`Resources`] ([`Resources::parse`]) and set on
/// [`TargetDef::demand`](targetdef::TargetDef::demand); what admission reads.
///
/// Holds only the declared pools; [`amount`](Self::amount) applies the
/// defaults (`cpu` one CPU, every other pool nothing). Never hashed, never
/// serialised, never crosses the plugin ABI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Demand {
    declared: std::collections::BTreeMap<crate::provider::PoolName, u64>,
}

impl Demand {
    /// From already-parsed pairs (tests, and callers that hold amounts in the
    /// unit's base), checking every name and the pool count.
    pub fn try_from_pairs(pairs: impl IntoIterator<Item = (String, u64)>) -> anyhow::Result<Self> {
        let mut out = Self::default();
        for (k, v) in pairs {
            let pool = crate::provider::PoolName::try_from(k)?;
            if out.declared.len() >= Resources::MAX_POOLS && !out.declared.contains_key(&pool) {
                anyhow::bail!(
                    "cannot declare pool {pool}: a target names at most {} pools",
                    Resources::MAX_POOLS
                );
            }
            out.declared.insert(pool, v);
        }
        Ok(out)
    }

    /// Whether nothing was declared (the target reserves the defaults).
    pub fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }

    /// How many pools were declared.
    pub fn len(&self) -> usize {
        self.declared.len()
    }

    /// The declared amount of `pool`, `None` when undeclared.
    pub fn declared(&self, pool: &str) -> Option<u64> {
        self.declared.get(pool).copied()
    }

    /// What the target reserves from `pool`: the declared amount, else the
    /// default ([`Resources::DEFAULT_CPU_MICROS`] for `cpu`, 0 for every other
    /// pool).
    pub fn amount(&self, pool: &str) -> u64 {
        match self.declared(pool) {
            Some(n) => n,
            None if pool == crate::provider::PoolName::CPU => Resources::DEFAULT_CPU_MICROS,
            None => 0,
        }
    }

    /// Whether the target reserves some of `pool`: `cpu` always (its
    /// default), any other pool when it declared more than 0. A
    /// `${resource:<pool>}` is substituted only for a pool it reserves.
    pub fn reserves(&self, pool: &str) -> bool {
        pool == crate::provider::PoolName::CPU || self.declared(pool).is_some_and(|n| n > 0)
    }

    /// The declared pools, in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&crate::provider::PoolName, u64)> {
        self.declared.iter().map(|(k, v)| (k, *v))
    }
}

/// One `resources` amount as text: an int, a float (an exact integer up to
/// 2^53 written as that integer), or a string as written.
fn amount_text(v: &Value) -> anyhow::Result<String> {
    match v {
        Value::Int(i) => {
            if *i < 0 {
                anyhow::bail!("{i} is negative; an amount is at least 0");
            }
            Ok(i.to_string())
        }
        Value::Uint(u) => Ok(u.to_string()),
        Value::Float(f) => {
            check_float(*f)?;
            // `Display` for `f64` never uses an exponent.
            Ok(exact_int_float(*f).map_or_else(|| f.to_string(), |n| n.to_string()))
        }
        Value::String(s) => Ok(s.clone()),
        Value::Template(t) => Ok(t.text().to_owned()),
        other => anyhow::bail!(
            "expected a number or a string such as \"2G\", got {}",
            value_kind(other)
        ),
    }
}

fn value_kind(v: &Value) -> &'static str {
    match v {
        Value::String(_) | Value::Template(_) => "a string",
        Value::Bool(_) => "a bool",
        Value::Float(_) => "a float",
        Value::Int(_) | Value::Uint(_) => "an int",
        Value::Null() => "None",
        Value::Map(_) => "a dict",
        Value::List(_) => "a list",
        #[cfg(not(feature = "in-tree"))]
        _ => "another kind of value",
    }
}

/// A float that is an exact non-negative integer an `f64` represents without
/// loss, as that integer.
fn exact_int_float(f: f64) -> Option<u64> {
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= MAX_EXACT_INT_FLOAT)
        .then(|| integral_f64_to_u64(f))
}

/// `f` as a `u64`, for an `f` the caller has checked is finite, integral,
/// non-negative and below 2^64.
#[expect(
    clippy::cast_sign_loss,
    reason = "callers check f is non-negative, integral and below 2^64"
)]
fn integral_f64_to_u64(f: f64) -> u64 {
    f as u64
}

fn check_float(f: f64) -> anyhow::Result<()> {
    if !f.is_finite() {
        anyhow::bail!("{f} is not a finite number");
    }
    if f < 0.0 {
        anyhow::bail!("{f} is negative; an amount is at least 0");
    }
    if f.fract() == 0.0 && f > MAX_EXACT_INT_FLOAT {
        anyhow::bail!("{f} is too large: whole amounts above 2**53 cannot be represented exactly");
    }
    Ok(())
}

/// The share of the machine the engine granted one run: every pool it was
/// granted some of (and `cpu` always), each amount **rendered by its pool's
/// unit** ([`Unit::render`](hcore::capacity::Unit::render): whole CPUs, bytes,
/// a count). A target reads it only through `${resource:<pool>}`; heph exports
/// no environment for it.
///
/// Advisory: heph reports it, nothing enforces it. A target's outputs must not
/// depend on it, and it never reaches a hash. Crosses the plugin ABI as
/// `pb::RunRequest.allotment`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allotment(std::collections::BTreeMap<String, String>);

impl Allotment {
    /// From `(pool, rendered amount)` pairs.
    pub fn new(pools: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(pools.into_iter().collect())
    }

    /// The rendered amount of `pool`, `None` when the run was granted none.
    pub fn get(&self, pool: &str) -> Option<&str> {
        self.0.get(pool).map(String::as_str)
    }

    /// Every granted pool and its rendered amount, in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The value of the claimed `${resource:<pool>}` `r` for the run `target`
    /// was granted `allotment`: the pool's rendered amount. For a pool the run
    /// was granted none of, it is `r`'s own text, unchanged. The engine's check
    /// at link lets that happen only for a name that is no pool.
    ///
    /// Every site that substitutes such a reference uses this resolver: the
    /// host's own config pass and the managed layer's `${src:}` pass. A run
    /// that was told no allotment at all is an error, which only a heph bug
    /// produces.
    pub fn reference(
        allotment: Option<&Self>,
        r: &hcore::template::Ref<'_>,
        target: &impl std::fmt::Display,
    ) -> anyhow::Result<String> {
        let Some(a) = allotment else {
            anyhow::bail!(
                "{target}: `{}` is substituted from the run's allotment, and this run was told \
                 none — a bug in heph rather than in the target's definition",
                r.raw
            );
        };
        Ok(a.get(r.arg).unwrap_or(r.raw).to_owned())
    }
}

/// The ports an invocation's client bound for the target's endpoints, by
/// name: what `${endpoint:<name>}` renders, as `127.0.0.1:<port>`.
///
/// Lives for one run of one target: only that run's [`RunRequest::endpoints`]
/// holds it. It is never in a request's shared state, so a dep never inherits
/// it. It is never persisted, cached or hashed. A build's run carries an empty
/// one. The host completes every reference to it (the engine's config pass, the
/// managed layer's `${src:}` pass), so it never crosses the plugin seam.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointBinding(
    std::collections::BTreeMap<hmodel::endpoint::EndpointName, std::num::NonZeroU16>,
);

impl EndpointBinding {
    /// From `(name, port)` pairs; a later pair for one name replaces an
    /// earlier one.
    pub fn new(
        ports: impl IntoIterator<Item = (hmodel::endpoint::EndpointName, std::num::NonZeroU16)>,
    ) -> Self {
        Self(ports.into_iter().collect())
    }

    /// Bind `name` to `port`, returning the port it was bound to before.
    pub fn insert(
        &mut self,
        name: hmodel::endpoint::EndpointName,
        port: std::num::NonZeroU16,
    ) -> Option<std::num::NonZeroU16> {
        self.0.insert(name, port)
    }

    /// The port bound for `name`, `None` when none is.
    pub fn port(&self, name: &str) -> Option<std::num::NonZeroU16> {
        self.0.get(name).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every bound endpoint and its port, in name order.
    pub fn iter(
        &self,
    ) -> impl Iterator<Item = (&hmodel::endpoint::EndpointName, std::num::NonZeroU16)> {
        self.0.iter().map(|(k, v)| (k, *v))
    }

    /// What `${endpoint:<name>}` renders for `port`: always an IPv4 loopback
    /// address.
    pub fn address(port: std::num::NonZeroU16) -> String {
        format!("127.0.0.1:{port}")
    }
}

/// A claimed reference whose value only the run knows, typed. The engine's walk
/// records it on a def, and the runtime resolver matches on it. Every match on
/// it is exhaustive, so the build breaks until each one handles a new kind.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum RuntimeRef {
    /// `${resource:<pool>}`: a share of the run's [`Allotment`].
    Resource(crate::provider::PoolName),
    /// `${endpoint:<name>}`: the address the run's client bound
    /// ([`EndpointBinding`]).
    Endpoint(hmodel::endpoint::EndpointName),
}

impl RuntimeRef {
    /// The runtime reference `r` is, `None` when it names a target (or is not
    /// heph's at all). A claimed `${endpoint:…}` that is no name
    /// (`${endpoint:}`) is an error here, so it is refused rather than run as
    /// text.
    pub fn parse(r: &hcore::template::Ref<'_>) -> anyhow::Result<Option<Self>> {
        use hcore::template::{ENDPOINT_KIND, RESOURCE_KIND, RUNTIME_KINDS, claims};
        if !claims(r.kind, r.arg, RUNTIME_KINDS) {
            return Ok(None);
        }
        Ok(Some(match r.kind {
            Some(RESOURCE_KIND) => Self::Resource(crate::provider::PoolName::try_from(r.arg)?),
            Some(ENDPOINT_KIND) => Self::Endpoint(hcore::template::endpoint_name(r)?),
            other => anyhow::bail!(
                "`{}`: the runtime kind {other:?} has no typed form — a bug in heph",
                r.raw
            ),
        }))
    }
}

/// What one run substitutes its [`RuntimeRef`]s from: its allotment and its
/// endpoint binding.
///
/// Every site that substitutes a runtime reference uses this resolver: the
/// engine's config pass for a field it can finish, and the managed layer's pass
/// for a field that also names a `${src:…}`. With two resolvers,
/// `${endpoint:debug}` could mean two things.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RuntimeValues<'a> {
    /// `None`: the run was told no allotment, which only a heph bug produces.
    pub allotment: Option<&'a Allotment>,
    pub endpoints: &'a EndpointBinding,
}

impl<'a> RuntimeValues<'a> {
    /// Without an allotment.
    pub fn new(endpoints: &'a EndpointBinding) -> Self {
        Self {
            allotment: None,
            endpoints,
        }
    }

    /// The values `req` carries.
    pub fn of(req: &'a RunRequest<'_, '_>) -> Self {
        Self {
            allotment: req.allotment.as_ref(),
            endpoints: &req.endpoints,
        }
    }

    /// The value of `r` for the run `target`, `None` when `r` is no runtime
    /// reference (it names a target, which the caller resolves).
    pub fn resolve(
        &self,
        r: &hcore::template::Ref<'_>,
        target: &impl std::fmt::Display,
    ) -> anyhow::Result<Option<String>> {
        let Some(rr) = RuntimeRef::parse(r)? else {
            return Ok(None);
        };
        Ok(Some(match rr {
            RuntimeRef::Resource(_) => Allotment::reference(self.allotment, r, target)?,
            RuntimeRef::Endpoint(name) => match self.endpoints.port(name.as_str()) {
                Some(port) => EndpointBinding::address(port),
                None => anyhow::bail!(
                    "{target}: `{}` names the endpoint `{name}`, and this run bound no port for \
                     it. An endpoint is bound only for an invocation of a target that declares \
                     it (`endpoints = {{\"{name}\": heph.core.endpoint(...)}}`, then `heph run \
                     --endpoint {name}=<port>`); a build has none",
                    r.raw
                ),
            },
        }))
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use std::time::Duration;

    fn parse(v: Value) -> anyhow::Result<Timeout> {
        <Timeout as crate::htspec::FromSpecValue>::from_spec_value(&v)
    }

    #[test]
    fn accepted_spellings() {
        for (v, secs) in [
            (Value::String("90s".into()), 90),
            (Value::String("10m".into()), 600),
            (Value::String("1h30m".into()), 5400),
            (Value::Int(45), 45),
            (Value::Uint(7), 7),
        ] {
            let t = parse(v.clone()).unwrap_or_else(|e| panic!("{v:?}: {e:#}"));
            assert_eq!(t.duration(), Duration::from_secs(secs), "{v:?}");
        }
    }

    /// Each refusal names `timeout`, so the driver's "in target //p:t" context
    /// is enough to find it.
    #[test]
    fn refused_spellings() {
        for v in [
            Value::String("0s".into()),
            Value::Int(0),
            Value::Int(-5),
            Value::String(String::new()),
            Value::String("10 minutes please".into()),
            Value::String("1.5h".into()),
            // Parses to `u64::MAX` seconds: over `u64::MAX` milliseconds.
            Value::String("9999999999999999999h".into()),
            // Does not fit a `u64` at all.
            Value::String("99999999999999999999h".into()),
            Value::Uint(u64::MAX),
            Value::String("${read://p:t}".into()),
            Value::Float(1.5),
            Value::Bool(true),
            Value::List(vec![]),
        ] {
            let err = parse(v.clone())
                .err()
                .unwrap_or_else(|| panic!("{v:?} accepted"));
            let msg = format!("{err:#}");
            assert!(
                msg.contains("timeout") || msg.contains("deferred"),
                "{v:?}: {msg}"
            );
        }
    }

    #[test]
    /// Displayed and serialized exactly, and the text reads back as declared.
    fn displays_and_serializes_exactly() {
        for (secs, text) in [(90, "1m30s"), (600, "10m"), (5400, "1h30m"), (3605, "1h5s")] {
            let t = Timeout::new(Duration::from_secs(secs)).expect("timeout");
            assert_eq!(t.to_string(), text);
            assert_eq!(
                hcore::units::parse_duration(text).expect("parse"),
                t.duration()
            );
            assert_eq!(
                serde_json::to_value(t).expect("serialize"),
                serde_json::json!(secs * 1000),
                "{text} is exact in JSON"
            );
        }
        let t = Timeout::from_millis(1500).expect("timeout");
        assert_eq!(t.as_millis(), 1500);
    }

    #[test]
    fn wire_bounds() {
        assert!(Timeout::from_millis(0).is_err());
        assert_eq!(
            Timeout::from_millis(u64::MAX).expect("max").as_millis(),
            u64::MAX
        );
        assert!(Timeout::new(Duration::MAX).is_err(), "over u64::MAX ms");
        // What is stored is what crosses the wire: no sub-millisecond part to
        // lose on the way.
        assert!(Timeout::new(Duration::from_micros(1500)).is_err());
        assert!(Timeout::new(Duration::from_nanos(1)).is_err());
        assert!(Timeout::new(Duration::ZERO).is_err());
        assert_eq!(
            Timeout::new(Duration::from_millis(2500))
                .expect("whole ms")
                .as_millis(),
            2500
        );
    }
}

#[cfg(test)]
mod input_origin_tests {
    use super::targetdef::InputOrigin;

    /// Each origin that is an option of the declaring call names it; a
    /// reference in a config field, or an origin not said, names none.
    #[test]
    fn field_is_the_option_an_origin_is_listed_in() {
        for (origin, field) in [
            (InputOrigin::Unspecified, None),
            (InputOrigin::Deps, Some("deps")),
            (InputOrigin::RuntimeDeps, Some("runtime_deps")),
            (InputOrigin::HashDeps, Some("hash_deps")),
            (InputOrigin::Tools, Some("tools")),
            (InputOrigin::Scratch, Some("scratch")),
            (InputOrigin::Credentials, Some("credentials")),
            (InputOrigin::Read, None),
            (InputOrigin::Src, None),
            (InputOrigin::RuntimeRead, None),
            (InputOrigin::Runner, Some("runner")),
        ] {
            assert_eq!(origin.field(), field, "{origin:?}");
        }
    }

    fn input_hash(input: &super::targetdef::Input) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        input.hash(&mut h);
        h.finish()
    }

    /// The tool hint is off the hash. An input that has no hint hashes as a
    /// derived impl over the whole `BTreeMap` does: recorded def hashes hold
    /// that value.
    #[test]
    fn tool_hint_is_off_the_input_hash() {
        use super::targetdef::{Input, InputMode, TOOL_HINT_ANNOTATION};
        use std::hash::{Hash, Hasher};
        let r#ref =
            super::TargetAddr::parse("//p:tool", &hmodel::htpkg::PkgBuf::from("")).expect("addr");
        let annotations =
            std::collections::BTreeMap::from([("read_only".to_owned(), "true".to_owned())]);
        let plain = Input::standard(r#ref, InputMode::Tool, "tool|0".to_owned(), annotations);

        let mut h = std::collections::hash_map::DefaultHasher::new();
        plain.r#ref.hash(&mut h);
        plain.mode.hash(&mut h);
        plain.origin_id.hash(&mut h);
        plain.annotations.hash(&mut h);
        plain.hashed.hash(&mut h);
        plain.runtime.hash(&mut h);
        assert_eq!(input_hash(&plain), h.finish(), "an unhinted input re-keyed");

        let mut hinted = plain.clone();
        hinted.annotations.insert(
            TOOL_HINT_ANNOTATION.to_owned(),
            "declare one file".to_owned(),
        );
        assert_eq!(input_hash(&hinted), input_hash(&plain));

        let mut other = plain.clone();
        other.annotations.insert("x".to_owned(), String::new());
        assert_ne!(
            input_hash(&other),
            input_hash(&plain),
            "other keys still count"
        );
    }

    /// An unnamed dep hashes and serializes byte-for-byte as an `Input`
    /// without a `dep_name` field. Recorded def hashes hold those bytes, so
    /// the stream and the JSON pinned here must not change. A name changes
    /// both, and JSON without the field reads as unnamed.
    #[test]
    fn dep_name_off_the_hash_when_empty() {
        use super::targetdef::{Input, InputMode};
        use std::hash::{Hash, Hasher};
        let r#ref =
            super::TargetAddr::parse("//p:lib", &hmodel::htpkg::PkgBuf::from("")).expect("addr");
        let annotations = std::collections::BTreeMap::from([("k".to_owned(), "v".to_owned())]);
        let plain = Input::standard(
            r#ref,
            InputMode::Standard,
            "group:0".to_owned(),
            annotations,
        );

        // The recorded stream: every field, no `dep_name`.
        let mut h = std::collections::hash_map::DefaultHasher::new();
        plain.r#ref.hash(&mut h);
        plain.mode.hash(&mut h);
        plain.origin_id.hash(&mut h);
        plain.annotations.hash(&mut h);
        plain.hashed.hash(&mut h);
        plain.runtime.hash(&mut h);
        assert_eq!(input_hash(&plain), h.finish(), "an unnamed input re-keyed");

        const GOLDEN: &str = r#"{"ref":"//p:lib","mode":"Standard","origin_id":"group:0","annotations":{"k":"v"},"hashed":true,"runtime":true}"#;
        let json = serde_json::to_string(&plain).expect("serialize");
        assert_eq!(json, GOLDEN, "an unnamed input's JSON moved");
        let back: Input = serde_json::from_str(GOLDEN).expect("deserialize");
        assert!(back.dep_name.is_empty());

        let mut named = plain.clone();
        named.dep_name = "lib".to_owned();
        assert_ne!(
            input_hash(&named),
            input_hash(&plain),
            "a name moves the hash"
        );
        let mut other = plain.clone();
        other.dep_name = "data".to_owned();
        assert_ne!(input_hash(&named), input_hash(&other), "names hash apart");
        let named_json = serde_json::to_string(&named).expect("serialize");
        assert_ne!(named_json, json, "a name moves the JSON");
        let back: Input = serde_json::from_str(&named_json).expect("deserialize");
        assert_eq!(back.dep_name, "lib");
    }
}

#[cfg(test)]
mod glob_literal_tests {
    use super::targetdef::path::{
        escape_glob_literal, glob_literal_escape_at, unescape_glob_literal,
    };
    use std::borrow::Cow;

    /// Unescaping inverts escaping for every literal, and leaves a real
    /// class and the near misses of an escape alone.
    #[test]
    fn unescape_inverts_escape() {
        for literal in [
            "",
            "plain/pkg",
            "app/[slug]",
            "a]b",
            "a[b",
            "x/*/y?",
            "é[ü]",
        ] {
            assert_eq!(
                unescape_glob_literal(&escape_glob_literal(literal)),
                literal
            );
        }
        assert!(matches!(
            unescape_glob_literal("plain/[ab]/*"),
            Cow::Borrowed(_)
        ));
        for (pattern, want) in [
            ("a/[[]x[]]/[ab]", "a/[x]/[ab]"),
            ("[[x]", "[[x]"),
            ("[!]]", "[!]]"),
            ("[*", "[*"),
            ("[", "["),
        ] {
            assert_eq!(unescape_glob_literal(pattern), want, "{pattern}");
        }
        assert_eq!(glob_literal_escape_at("[?]rest"), Some('?'));
        assert_eq!(glob_literal_escape_at("[a]"), None);
    }
}

#[cfg(test)]
mod resources_tests {
    use super::*;
    use crate::provider::PoolName;

    fn res(v: Value) -> anyhow::Result<Resources> {
        Resources::from_config(&HashMap::from([(Resources::CONFIG_KEY.to_string(), v)]))
    }

    /// The amount as written, then parsed in the pool's default unit.
    fn one(pool: &str, v: Value) -> anyhow::Result<u64> {
        let r = res(Value::Map(HashMap::from([(pool.to_string(), v)])))?;
        let d = r.parse(|p| Some(hcore::capacity::Unit::default_for(p)))?;
        Ok(d.declared(pool).expect("declared"))
    }

    /// A float that is a whole number is an amount like that number.
    #[test]
    fn integral_floats_parse_as_ints() {
        for p in [31, 40, 53] {
            let f = 2f64.powi(p);
            let n = 1u64 << p;
            assert_eq!(one("memory", Value::Float(f)).unwrap(), n, "memory 2**{p}");
            assert_eq!(one("gpu", Value::Float(f)).unwrap(), n, "gpu 2**{p}");
        }
        assert_eq!(
            one("cpu", Value::Float(2f64.powi(40))).unwrap(),
            (1u64 << 40) * 1_000_000
        );
        // 2**53 + 1 has no f64; the next float above 2**53 is 2**53 + 2, and
        // everything above 2**53 is refused because it may not be what was
        // written.
        let above = 2f64.powi(53) + 2.0;
        assert!(one("memory", Value::Float(above)).is_err());
        assert!(one("gpu", Value::Float(above)).is_err());
        assert!(one("cpu", Value::Float(2f64.powi(64))).is_err());
        // A fraction is refused outside a `cpu` unit.
        assert!(one("memory", Value::Float(1.5)).is_err());
        assert!(one("gpu", Value::Float(1.5)).is_err());
        assert_eq!(one("cpu", Value::Float(1.5)).unwrap(), 1_500_000);
        // Rounded to the step; below it refused.
        assert_eq!(one("cpu", Value::Float(0.1 + 0.2)).unwrap(), 300_000);
        assert!(one("cpu", Value::Float(1e-7)).is_err());
    }

    /// The driver keeps amounts as written; the unit decides what they mean.
    #[test]
    fn amounts_are_kept_as_written_and_parsed_by_unit() {
        let r = res(Value::Map(HashMap::from([
            ("cpu".to_string(), Value::Float(0.5)),
            ("memory".to_string(), Value::String("2G".to_string())),
            ("gpu".to_string(), Value::Int(1)),
            ("slots".to_string(), Value::String("0.25".to_string())),
        ])))
        .unwrap();
        assert_eq!(r.declared("cpu"), Some("0.5"));
        assert_eq!(r.declared("memory"), Some("2G"));
        assert_eq!(r.declared("gpu"), Some("1"));
        use hcore::capacity::Unit;
        let units = |p: &str| match p {
            "slots" => Some(Unit::Cpu),
            "nope" => None,
            p => Some(Unit::default_for(p)),
        };
        let d = r.parse(units).unwrap();
        assert_eq!(d.declared("cpu"), Some(500_000));
        assert_eq!(d.declared("memory"), Some(2 << 30));
        assert_eq!(d.declared("gpu"), Some(1));
        assert_eq!(d.declared("slots"), Some(250_000));
        // The same text in a count pool is refused, naming the pool and unit.
        let err = r.parse(|_| Some(Unit::Count)).expect_err("0.5 is no count");
        assert!(
            format!("{err:#}").contains("resources.cpu` is in count"),
            "{err:#}"
        );
        let unknown = res(Value::Map(HashMap::from([(
            "nope".to_string(),
            Value::Int(1),
        )])))
        .unwrap();
        assert!(unknown.parse(units).is_err());
        // Neither a bool nor a list is an amount.
        for bad in [Value::Bool(true), Value::List(vec![]), Value::Null()] {
            assert!(res(Value::Map(HashMap::from([("gpu".to_string(), bad)]))).is_err());
        }
    }

    #[test]
    fn absent_and_none_are_no_declaration() {
        assert!(Resources::from_config(&HashMap::new()).unwrap().is_empty());
        assert!(res(Value::Null()).unwrap().is_empty());
        let d = Demand::default();
        assert_eq!(d.amount("cpu"), Resources::DEFAULT_CPU_MICROS);
        assert_eq!(d.amount("memory"), 0);
        assert_eq!(d.amount("gpu"), 0);
        assert!(d.reserves("cpu"));
        assert!(!d.reserves("memory"));
    }

    /// An advertised amount is an ordinary entry when the target declared
    /// none of that pool, and the target's own declaration wins.
    #[test]
    fn an_advertised_amount_yields_to_the_declaration() {
        let units = |p: &str| Some(hcore::capacity::Unit::default_for(p));
        let r = Resources::default()
            .advertise(PoolName::cpu(), Resources::VIEW_CPU)
            .unwrap();
        assert_eq!(r.declared("cpu"), Some("0"));
        let d = r.parse(units).unwrap();
        assert_eq!(d.amount("cpu"), 0);
        assert_eq!(d.amount("memory"), 0);
        assert_eq!(
            Resources::default()
                .advertise(PoolName::cpu(), Resources::IO_CPU)
                .unwrap()
                .parse(units)
                .unwrap()
                .amount("cpu"),
            Resources::MICROS_PER_CPU / 10
        );

        let declared = res(Value::Map([("cpu".to_string(), Value::Int(2))].into()))
            .unwrap()
            .advertise(PoolName::cpu(), Resources::VIEW_CPU)
            .unwrap();
        assert_eq!(declared.declared("cpu"), Some("2"));
        assert_eq!(
            declared.parse(units).unwrap().amount("cpu"),
            2 * Resources::MICROS_PER_CPU
        );
    }

    /// Advertising past the pool cap fails rather than produce a def the
    /// host's wire decoder would refuse.
    #[test]
    fn advertising_past_the_cap_fails() {
        let full = Resources::try_from_pairs(
            (0..Resources::MAX_POOLS).map(|i| (format!("p{i}"), "1".to_owned())),
        )
        .unwrap();
        let err = full
            .advertise(PoolName::cpu(), Resources::VIEW_CPU)
            .unwrap_err();
        assert!(format!("{err:#}").contains("resources.cpu"), "{err:#}");
    }

    #[test]
    fn errors_name_the_pool_not_the_target() {
        let err = format!("{:#}", one("cpu", Value::Int(-1)).unwrap_err());
        assert!(err.contains("resources.cpu"), "{err}");
        assert!(err.contains("negative"), "{err}");
    }

    #[test]
    fn wire_pairs_are_checked() {
        assert!(Resources::try_from_pairs([("Cpu".to_string(), "1".to_string())]).is_err());
        let many = (0..17).map(|i| (format!("p{i}"), "1".to_string()));
        assert!(Resources::try_from_pairs(many).is_err());
        let r = Resources::try_from_pairs([("cpu".to_string(), "5".to_string())]).unwrap();
        assert_eq!(r.declared("cpu"), Some("5"));
        assert!(Demand::try_from_pairs((0..17).map(|i| (format!("p{i}"), 1))).is_err());
        assert_eq!(
            Demand::try_from_pairs([("cpu".to_string(), 5)])
                .unwrap()
                .amount("cpu"),
            5
        );
    }

    /// A claimed `${resource:…}` takes the granted pool's rendered amount; a
    /// pool the run was granted none of is left as written.
    #[test]
    fn allotment_reference_renders_granted_pools_only() {
        let a = Allotment::new([
            ("cpu".to_string(), "3".to_string()),
            ("gpu".to_string(), "1".to_string()),
        ]);
        let r = |s: &'static str| {
            hcore::template::parse(s)
                .unwrap()
                .into_iter()
                .find_map(|p| match p {
                    hcore::template::Piece::Ref(r) => Some(r),
                    _ => None,
                })
                .unwrap()
        };
        let t = "//p:t";
        assert_eq!(
            Allotment::reference(Some(&a), &r("${resource:cpu}"), &t).unwrap(),
            "3"
        );
        assert_eq!(
            Allotment::reference(Some(&a), &r("${resource:gpu}"), &t).unwrap(),
            "1"
        );
        assert_eq!(
            Allotment::reference(Some(&a), &r("${resource:nope}"), &t).unwrap(),
            "${resource:nope}"
        );
        let err = Allotment::reference(None, &r("${resource:cpu}"), &t).expect_err("none");
        assert!(format!("{err:#}").contains("told none"), "{err:#}");
    }
}

/// One run of a target. `#[non_exhaustive]`: built with [`RunRequest::new`]
/// and field assignment outside this crate.
#[non_exhaustive]
pub struct RunRequest<'a, 'io> {
    /// The request the run belongs to, shared by all its runs: what a memo of
    /// the request is keyed by. In a plugin it is the [`run_id`](Self::run_id).
    pub request_id: &'a String,
    /// This run alone, while it goes on. An exec runner is asked for by it
    /// (`hexecrunner::RunnerRef::target`), so that the host can hold the runner
    /// to the ones this run's def declares. The request's id until the host
    /// sets it.
    pub run_id: &'a str,
    pub target: RunDef<'a>,
    pub tree_root_path: PathBuf,
    pub inputs: Vec<RunInput>,
    /// The target's cache key. `None` only where an entrypoint (a def with
    /// [`TargetDef::entrypoint`](targetdef::TargetDef::entrypoint)) runs in its
    /// caller's place: nothing of that run is stored, so it has none.
    pub hashin: Option<&'a str>,
    pub stdin: Option<&'io mut (dyn tokio::io::AsyncRead + Send + Sync + Unpin)>,
    pub stdout: Option<&'io mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
    pub stderr: Option<&'io mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
    /// The run's own directory. Only a managed driver's is a sandbox heph
    /// makes and removes. A plain [`Driver`] must not write to it: for a target
    /// it does not cache, it is a path nothing can be created at.
    pub sandbox_dir: std::path::PathBuf,
    /// Scratch caches to mount for this run, already locked and created by the
    /// host. Empty for most targets.
    pub scratch: Vec<ScratchMount>,
    /// Credentials to present for this run, already acquired and materialized by
    /// the host. Empty for most targets.
    pub credentials: Vec<CredentialMount>,
    /// A PEM file of every CA to trust, for the programs that this run starts: the
    /// public CAs, those added to the machine, and those of the run's runner. The
    /// path is valid where the run's commands run.
    ///
    /// `None` when there is nothing to add. Each driver tells its own programs, for
    /// example with an environment variable. The path and the CAs differ between
    /// machines, so they must not reach a key, a def or an output.
    pub ca_bundle: Option<PathBuf>,
    /// Deferred option values, keyed by the field's raw text.
    ///
    /// Read them through [`resolve`](RunRequest::resolve), not directly. A field
    /// with no reference in it has no entry here, and an entry may not be
    /// finished yet.
    pub deferred: std::collections::BTreeMap<String, DeferredValue>,
    /// What the run takes from its caller: cwd, environment, args, stdio.
    /// [`Default`] (every build) is a sandboxed, captured run.
    ///
    /// Only an entrypoint's run (a def with
    /// [`TargetDef::entrypoint`](targetdef::TargetDef::entrypoint) set) ever
    /// gets a non-default value. Such a run is uncached and no target's input,
    /// so a driver may apply these although no cache key holds them. They are
    /// never hashed. Several such runs may be in flight for the same addr, each
    /// in its own `sandbox_dir` (see
    /// [`TargetDef::entrypoint`](targetdef::TargetDef::entrypoint)).
    ///
    /// Under [`RunStdio::Inherit`], a managed driver's `run` is called after
    /// the host fired the [`Handover`]; a plain driver's, right after the
    /// engine fired it. The hook may turn it into [`RunStdio::Pty`].
    pub options: RunOptions,
    /// Live window sizes of the terminal behind a build target's `--shell`.
    /// A driver with its own PTY master copies each onto it, and the kernel
    /// signals the tool. In-process only: it never crosses the plugin seam,
    /// and `None` means the size is fixed.
    pub winsize: Option<WinSizeReceiver>,
    /// What the engine reserved for this run, to tell the target
    /// (`${resource:<pool>}`). `None` means "told nothing". Never hashed.
    /// It crosses the plugin protocol as `RunRequest.allotment`.
    pub allotment: Option<Allotment>,
    /// The ports this run's client bound for the target's endpoints
    /// (`${endpoint:<name>}`). Empty on every build; set only for an
    /// entrypoint's invocation. Never hashed. In-process only: the host
    /// completes every reference to it before the run crosses the plugin
    /// seam, so it is never sent.
    pub endpoints: EndpointBinding,
    /// The clock the target's `timeout` runs on, for a driver that
    /// [arms it](Driver::arms_run_clock). Inert (the default) for every other
    /// run: a target with no timeout, a `--shell`, a driver that does not arm
    /// it. For a loaded plugin's driver, the SDK sets a clock that reports its
    /// start and its stop to heph.
    pub clock: RunClock,
    /// The [`stdout`](Self::stdout) / [`stderr`](Self::stderr) writers *are*
    /// the run's log: the host scrubs secrets out of them, stores the bytes
    /// and serves them, so the driver writes everything it would have logged
    /// there and returns no log file of its own.
    ///
    /// `false` (the default): the writers are a live view at most. A driver
    /// that keeps a log then returns it as an artifact at the end of the run,
    /// and the host imports and scrubs that. Only ever set on a captured run.
    /// Never hashed. It does not cross the plugin protocol: in a loaded plugin,
    /// the SDK sets it for a captured run.
    pub log_capture: bool,
    /// Where the driver reads which target the files of the inputs that opted
    /// in came from ([`SOURCE_MAP_ANNOTATION`](targetdef::SOURCE_MAP_ANNOTATION)).
    pub source_map: SourceMap,
}

/// Where a run's source map is: which target each file of an input came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum SourceMap {
    /// The driver is linked into heph, and reads the package's
    /// `source_map.json`, which is there if it has an entry.
    #[default]
    InPackage,
    /// The run came over the plugin protocol, which hands over a file that the
    /// driver reads with its SDK. `None`: heph sent no file, which is right
    /// only where no input opted in.
    Sent(Option<PathBuf>),
}

/// Where a run is on the clock its target's `timeout` runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunClockState {
    /// The target's process has not been spawned yet: staging the inputs,
    /// preparing the runner. Not timed.
    Idle,
    /// The target's process is running. Timed.
    Running,
    /// The target's process has exited: what the driver does after it
    /// (collecting the outputs) is not timed.
    Stopped,
}

/// A run's handle on the clock its target's `timeout` runs on.
///
/// A target's `timeout` limits the time its process runs, not the time heph
/// takes to prepare it or to clean up after it. A driver that spawns the
/// target's process says so with [`Driver::arms_run_clock`]. It then calls
/// [`start`](Self::start) right after the spawn and [`stop`](Self::stop) once
/// the process has exited. The engine's deadline runs between the two. A
/// driver that does not arm it has its whole `run` timed.
///
/// Each call is idempotent, and a [`start`](Self::start) after a
/// [`stop`](Self::stop) does nothing: the clock runs once per run. The
/// default is inert: both calls do nothing.
///
/// Nothing here reaches the run: the driver must tell the process neither when
/// its clock started nor its limit (`docs/TIMEOUTS.md`).
#[derive(Debug, Clone, Default)]
pub struct RunClock(Option<std::sync::Arc<Ticks>>);

struct Ticks {
    state: tokio::sync::watch::Sender<RunClockState>,
    told: Box<dyn Fn(RunClockState) + Send + Sync>,
}

impl std::fmt::Debug for Ticks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.state.borrow().fmt(f)
    }
}

impl RunClock {
    /// A live clock, and the engine's end of it.
    pub fn new() -> (Self, tokio::sync::watch::Receiver<RunClockState>) {
        let (state, rx) = tokio::sync::watch::channel(RunClockState::Idle);
        let told = Box::new(|_| {});
        (Self(Some(std::sync::Arc::new(Ticks { state, told }))), rx)
    }

    /// A clock for an engine that is not in this process. The clock calls `told`
    /// for the start and for the stop, each once and in this order, before
    /// [`start`](Self::start) or [`stop`](Self::stop) returns. So `told` must
    /// not wait, nor use the clock. For a stop without a start, it gets only
    /// the stop.
    pub fn telling(told: impl Fn(RunClockState) + Send + Sync + 'static) -> Self {
        let (state, _) = tokio::sync::watch::channel(RunClockState::Idle);
        let told = Box::new(told);
        Self(Some(std::sync::Arc::new(Ticks { state, told })))
    }

    /// The target's process has been spawned: its timeout runs from here.
    pub fn start(&self) {
        self.moves(RunClockState::Running, |s| s == RunClockState::Idle);
    }

    /// The target's process has exited: its timeout no longer runs.
    pub fn stop(&self) {
        self.moves(RunClockState::Stopped, |s| s != RunClockState::Stopped);
    }

    fn moves(&self, to: RunClockState, from: impl Fn(RunClockState) -> bool) {
        if let Some(ticks) = &self.0 {
            ticks.state.send_if_modified(|s| {
                let moves = from(*s);
                if moves {
                    *s = to;
                    // Still under the lock, which keeps the two in order.
                    (ticks.told)(to);
                }
                moves
            });
        }
    }
}

/// The parts of a run that come from the caller rather than the def.
///
/// Generic: nothing here says "entrypoint". A driver honours each field it
/// supports (exec honours all of them) and the engine is the only sender.
///
/// Not `Clone`: [`RunStdio::Inherit`] owns the signal receiver, which moves into
/// the driver's spawn. `Debug` is written by hand and prints only the keys of
/// `base_env`, because the caller's environment holds secrets.
///
/// `#[non_exhaustive]`: built with [`Default`] and the `with_*` setters, so a
/// later option is not a source break for every sender.
#[derive(Default)]
#[non_exhaustive]
pub struct RunOptions {
    /// Run in this directory instead of the sandbox package dir.
    pub cwd: Option<PathBuf>,
    /// The bottom layer of the run's environment, under the target's own env
    /// (which wins on a duplicate key). Raw `OsString`s, unfiltered: a
    /// non-UTF-8 or very long value reaches the process as the caller had it.
    /// `None` keeps the driver's own base (exec builds from empty); `Some(vec![])`
    /// is an explicitly empty base. Order is the caller's; on a duplicate key
    /// the later one wins, as `execve` consumers resolve it.
    pub base_env: Option<Vec<(std::ffi::OsString, std::ffi::OsString)>>,
    /// The caller's trailing args, appended to the command. `None` means the
    /// run takes no args; `Some(vec![])` means it accepts args and none were
    /// given (`--shell` keys its args mode on this, not on emptiness).
    pub args: Option<Vec<std::ffi::OsString>>,
    /// Captured (the default) or the caller's own terminal.
    pub stdio: RunStdio,
}

impl RunOptions {
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_base_env(mut self, env: Vec<(std::ffi::OsString, std::ffi::OsString)>) -> Self {
        self.base_env = Some(env);
        self
    }

    pub fn with_args(mut self, args: Vec<std::ffi::OsString>) -> Self {
        self.args = Some(args);
        self
    }

    pub fn with_stdio(mut self, stdio: RunStdio) -> Self {
        self.stdio = stdio;
        self
    }

    /// Every field is at its default, as in a build's run. The engine refuses to
    /// send anything else to a def that declares no entrypoint.
    pub fn is_default(&self) -> bool {
        // Destructured, so that a new field cannot be forgotten here. The
        // engine's refusal depends on it.
        let Self {
            cwd,
            base_env,
            args,
            stdio,
        } = self;
        cwd.is_none() && base_env.is_none() && args.is_none() && matches!(stdio, RunStdio::Captured)
    }
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keys only: a value is the caller's, and may be a token.
        let base_env_keys = self
            .base_env
            .as_ref()
            .map(|env| env.iter().map(|(k, _)| k).collect::<Vec<_>>());
        f.debug_struct("RunOptions")
            .field("cwd", &self.cwd)
            .field("base_env_keys", &base_env_keys)
            .field("args", &self.args)
            .field("stdio", &self.stdio)
            .finish()
    }
}

/// Where a run's stdio goes.
#[derive(Debug, Default)]
#[non_exhaustive]
pub enum RunStdio {
    /// The driver captures output (pipes or its own PTY, teed into the log) and
    /// copies it to the request's `stdout`/`stderr`.
    #[default]
    Captured,
    /// The process inherits heph's own fds 0–2 and its terminal, in heph's
    /// process group, with no tee and no new session. The request's `stdin`,
    /// `stdout` and `stderr` are `None`: there is nothing to copy.
    Inherit(Foreground),
    /// The process runs on a PTY the host owns: fds 0–2 are the slave, in a
    /// session of its own with the slave as controlling terminal. The host
    /// pumps the master, so the request's streams are `None` here too. In the
    /// host, only the [`Handover`] makes one, out of an `Inherit`, for a def
    /// whose driver offered it ([`targetdef::Entrypoint::offers_pty`]).
    Pty(PtyStdio),
}

impl RunStdio {
    /// The run's [`Foreground`], for a run in the caller's terminal.
    pub fn foreground_mut(&mut self) -> Option<&mut Foreground> {
        match self {
            RunStdio::Captured => None,
            RunStdio::Inherit(fg) => Some(fg),
            RunStdio::Pty(p) => Some(&mut p.foreground),
        }
    }
}

/// A run on a host-owned PTY ([`RunStdio::Pty`]).
///
/// `#[non_exhaustive]`: built by [`RunOptions::fire_handover`], and by the SDK
/// for a run that came over the plugin protocol. Pass it to `hexecrunner`'s
/// foreground spawn and wait, which spawn onto the slave and report stops.
#[derive(Debug)]
#[non_exhaustive]
pub struct PtyStdio {
    /// Everything of the caller's the run carries, and its signal relay.
    pub foreground: Foreground,
    /// The slave end. Moves once: the spawn consumes and closes it, and a
    /// driver that drops it unspawned gives the master EOF, ending the pump.
    /// Holding a copy past the spawn would keep the master from ever seeing
    /// EOF. Valid only in this process.
    pub slave: std::os::fd::OwnedFd,
    /// Tells the host the tool stopped itself. Each send asks the host to
    /// restore the terminal and suspend; a continue comes back on `continues`.
    pub stops: StopSender,
    /// The host resumed: continue the tool's group.
    pub continues: ContinueReceiver,
}

impl PtyStdio {
    pub fn new(
        foreground: Foreground,
        slave: std::os::fd::OwnedFd,
        stops: StopSender,
        continues: ContinueReceiver,
    ) -> Self {
        Self {
            foreground,
            slave,
            stops,
            continues,
        }
    }
}

/// See [`PtyStdio::stops`].
pub type StopSender = tokio::sync::mpsc::UnboundedSender<()>;
/// The host's end of [`StopSender`].
pub type StopReceiver = tokio::sync::mpsc::UnboundedReceiver<()>;
/// See [`PtyStdio::continues`].
pub type ContinueReceiver = tokio::sync::mpsc::UnboundedReceiver<()>;
/// The host's end of [`ContinueReceiver`].
pub type ContinueSender = tokio::sync::mpsc::UnboundedSender<()>;

/// A window size, `(rows, cols)`: see [`RunRequest::winsize`].
pub type WinSize = (u16, u16);
/// See [`RunRequest::winsize`].
pub type WinSizeReceiver = tokio::sync::watch::Receiver<WinSize>;

/// What a run in the caller's terminal needs beyond its fds.
///
/// `#[non_exhaustive]`: built with [`Foreground::new`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Foreground {
    /// Signals the host relays to the process while it runs. The driver that
    /// spawned it delivers each with `kill(pid, signo)`. It selects over this
    /// and the child's exit in one task, so it never signals a reaped pid. A
    /// signal sent before the spawn waits here until the child exists; one
    /// left when the child exits is dropped. A closed channel means "no more
    /// signals", never a cancel.
    pub signals: SignalReceiver,
    /// Signal dispositions to set in the child before it execs, so it keeps
    /// the caller's (a `nohup`'d SIGINT stays ignored). The host records them
    /// at startup, before it changes any. A plugin cannot read that host state,
    /// so it travels as data. Signals not listed are left as the spawn would
    /// leave them.
    pub dispositions: Vec<(Signal, Disposition)>,
    /// The `RLIMIT_NOFILE` soft limit to set in the child before it execs: the
    /// caller's, recorded before heph raises its own. A plugin cannot read that
    /// host state, so it travels as data. `None` leaves the process's current
    /// limit.
    pub nofile: Option<u64>,
    /// The signals to block in the child before it execs: the caller's mask
    /// (std clears it in every child otherwise). Host state, as above.
    pub blocked: Vec<Signal>,
    /// Host-only: what the host does when it hands the terminal to the program.
    /// That is after the inputs are materialized, right before the driver that
    /// spawns the program is called. Fired at most once, by the managed layer
    /// for a managed driver and by the engine for any other. Never crosses the
    /// plugin protocol. See [`Handover`].
    pub handover: Option<Handover>,
    /// What the host does when the program has exited. It is fired right after
    /// the wait reaps the program, by one of two:
    ///
    /// - The foreground wait, which gets the hook through
    ///   `ForegroundCommand::with_foreground`. It does not fire it if the run
    ///   was cancelled.
    /// - A driver that still has checks to make after the wait. It takes the
    ///   hook out first, and fires it once its own outcome is settled.
    ///
    /// A run that never fires it is marked exited when it returns. The hook
    /// itself never crosses the plugin protocol: in a loaded plugin, this is a
    /// hook of the SDK's, which sends an `Exited` event, and the host fires its
    /// own when it gets that event. See [`ToolExited`].
    pub on_exit: Option<ToolExited>,
    /// Host-only: whether the driver that will spawn can take a PTY slave. The
    /// engine works it out before anything builds, and it is handed to the
    /// [`Handover`], which decides the run's mode. Never crosses the plugin
    /// protocol.
    pub pty_offered: bool,
}

impl Foreground {
    pub fn new(signals: SignalReceiver, dispositions: Vec<(Signal, Disposition)>) -> Self {
        Self {
            signals,
            dispositions,
            nofile: None,
            blocked: Vec::new(),
            handover: None,
            on_exit: None,
            pty_offered: false,
        }
    }

    pub fn with_on_exit(mut self, on_exit: ToolExited) -> Self {
        self.on_exit = Some(on_exit);
        self
    }

    pub fn with_pty_offered(mut self, offered: bool) -> Self {
        self.pty_offered = offered;
        self
    }

    pub fn with_nofile(mut self, nofile: Option<u64>) -> Self {
        self.nofile = nofile;
        self
    }

    pub fn with_blocked(mut self, blocked: Vec<Signal>) -> Self {
        self.blocked = blocked;
        self
    }

    pub fn with_handover(mut self, handover: Handover) -> Self {
        self.handover = Some(handover);
        self
    }
}

impl hcore::process::CallerState for Foreground {
    fn dispositions(&self) -> &[(Signal, Disposition)] {
        &self.dispositions
    }
    fn nofile(&self) -> Option<u64> {
        self.nofile
    }
    fn blocked(&self) -> &[Signal] {
        &self.blocked
    }
    fn on_exit(&self) -> Option<&ToolExited> {
        self.on_exit.as_ref()
    }
}

/// A one-shot hook the host runs when a run in the caller's terminal is about
/// to spawn its program ([`Foreground::handover`]). From that moment the binary
/// stops treating Ctrl-C as "cancel". Everything before it, such as building
/// deps and materializing the inputs, stays cancellable.
///
/// The host also decides the run's terminal mode here: it may open a PTY and
/// hand back the slave, which turns the run's `Inherit` into a
/// [`RunStdio::Pty`]. It does not decide when the options are assembled, so a
/// `Pty` always has the [`Foreground`] of an `Inherit`: the caller's state and
/// the signal relay.
pub struct Handover(Box<HandoverFn>);

type HandoverFn = dyn FnOnce(bool) -> anyhow::Result<Option<PtyHandover>> + Send + Sync;

/// What a [`Handover`] that chose the PTY path gives the run.
#[derive(Debug)]
pub struct PtyHandover {
    pub slave: std::os::fd::OwnedFd,
    pub stops: StopSender,
    pub continues: ContinueReceiver,
}

impl Handover {
    /// A hook with no say in the run's mode: the run stays inherited.
    pub fn new(f: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Box::new(move |_offered| {
            f();
            Ok(None)
        }))
    }

    /// A hook that decides the run's mode. It gets whether the driver that
    /// will spawn offered the PTY ([`Foreground::pty_offered`]).
    pub fn deciding(
        f: impl FnOnce(bool) -> anyhow::Result<Option<PtyHandover>> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(f))
    }

    /// Run the hook.
    pub fn fire(self, pty_offered: bool) -> anyhow::Result<Option<PtyHandover>> {
        (self.0)(pty_offered)
    }
}

impl std::fmt::Debug for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handover")
    }
}

/// [`Foreground::on_exit`]'s hook. In the leaf crate, because the foreground
/// wait that fires it (`hexecrunner`) does not depend on this one.
pub use hcore::process::ToolExited;

impl RunOptions {
    /// Fire the [`Foreground::handover`] hook, if this run has one that has
    /// not fired yet. Called by whoever hands the request to the driver that
    /// spawns the program. `Err` is a host failure with nothing spawned (a PTY
    /// that could not be opened), and it fails the run.
    pub fn fire_handover(&mut self) -> anyhow::Result<()> {
        let RunStdio::Inherit(fg) = &mut self.stdio else {
            return Ok(());
        };
        let Some(h) = fg.handover.take() else {
            return Ok(());
        };
        let Some(pty) = h.fire(fg.pty_offered)? else {
            return Ok(());
        };
        if let RunStdio::Inherit(foreground) = std::mem::take(&mut self.stdio) {
            self.stdio = RunStdio::Pty(PtyStdio::new(
                foreground,
                pty.slave,
                pty.stops,
                pty.continues,
            ));
        }
        Ok(())
    }
}

pub use hcore::process::{Disposition, Signal};

/// The receiving end of a run's signal relay ([`Foreground::signals`]).
/// Unbounded: the sender is a signal listener that must never block, and a
/// burst of signals is only a few integers.
pub type SignalReceiver = tokio::sync::mpsc::UnboundedReceiver<Signal>;
/// The host's end of [`SignalReceiver`].
pub type SignalSender = tokio::sync::mpsc::UnboundedSender<Signal>;

/// A fresh relay channel for [`Foreground::signals`].
pub fn signal_channel() -> (SignalSender, SignalReceiver) {
    tokio::sync::mpsc::unbounded_channel()
}

/// A fresh channel for [`PtyStdio::stops`].
pub fn stop_channel() -> (StopSender, StopReceiver) {
    tokio::sync::mpsc::unbounded_channel()
}

/// A fresh channel for [`PtyStdio::continues`].
pub fn continue_channel() -> (ContinueSender, ContinueReceiver) {
    tokio::sync::mpsc::unbounded_channel()
}

/// A deferred field, before or after the sandbox exists.
///
/// One map holds both states, so that an unfinished field can be reported. With
/// a separate list of pending fields, an unfinished field would be absent from
/// this map, and would look exactly like a field that was never deferred.
///
/// Its `Debug` shows how long a producer's contents are, never the contents.
#[derive(Clone)]
pub enum DeferredValue {
    /// Substituted by the host, ready to read.
    Ready(Substituted),
    /// Names a `${src://…}`: the sandbox *path* of an artifact, which only the
    /// layer that staged it knows. The managed-driver layer, on the host's side,
    /// completes it into [`Ready`](Self::Ready) before any driver sees the
    /// request. So this variant never crosses the plugin protocol.
    ///
    /// The pieces are carried beside the author's text and not substituted into
    /// it, so the completing pass runs **once** over what the author wrote. A
    /// second pass over a half-substituted text would scan a producer's bytes
    /// for references. [`hcore::template`] is single-pass to prevent that.
    NeedsSandbox {
        /// `${read://…}` values the host already resolved, keyed by the address
        /// as written.
        reads: std::collections::BTreeMap<String, String>,
        /// `${src://…}` producers this field names, keyed by the address as
        /// written, valued by the `origin_id` of the input that staged them.
        srcs: std::collections::BTreeMap<String, String>,
    },
}

impl DeferredValue {
    /// A finished value of which nobody says what it was made of.
    pub fn ready(text: impl Into<String>) -> Self {
        Self::Ready(text.into().into())
    }
}

impl std::fmt::Debug for DeferredValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready(value) => f.debug_tuple("Ready").field(value).finish(),
            Self::NeedsSandbox { reads, srcs } => {
                let bytes: std::collections::BTreeMap<&str, usize> =
                    reads.iter().map(|(k, v)| (k.as_str(), v.len())).collect();
                f.debug_struct("NeedsSandbox")
                    .field("read_bytes", &bytes)
                    .field("srcs", srcs)
                    .finish()
            }
        }
    }
}

impl<'a, 'io> RunRequest<'a, 'io> {
    /// A request with no inputs, no stdio, no mounts and default
    /// [`RunOptions`]; a sender sets the rest by assigning the public fields.
    ///
    /// `RunRequest` is `#[non_exhaustive]`, so outside this crate this is the
    /// only way to build one, and a later field is not a source break.
    pub fn new(
        request_id: &'a String,
        target: &'a targetdef::TargetDef,
        sandbox_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::of(request_id, target.into(), sandbox_dir)
    }

    /// As [`new`](Self::new), of a def that may not be whole.
    pub fn of(request_id: &'a String, target: RunDef<'a>, sandbox_dir: impl Into<PathBuf>) -> Self {
        Self {
            request_id,
            run_id: request_id,
            target,
            tree_root_path: PathBuf::new(),
            inputs: Vec::new(),
            hashin: None,
            stdin: None,
            stdout: None,
            stderr: None,
            sandbox_dir: sandbox_dir.into(),
            scratch: Vec::new(),
            credentials: Vec::new(),
            ca_bundle: None,
            deferred: std::collections::BTreeMap::new(),
            options: RunOptions::default(),
            winsize: None,
            allotment: None,
            endpoints: EndpointBinding::default(),
            clock: RunClock::default(),
            log_capture: false,
            source_map: SourceMap::default(),
        }
    }

    /// The same request against another def. Every other field, the stdio and
    /// the options included, moves across unchanged. For a layer that re-parses
    /// the target with a different driver (the shell fallback): it does not
    /// name the fields itself, so it cannot drop one silently.
    pub fn with_target<'b>(self, target: &'b targetdef::TargetDef) -> RunRequest<'b, 'io>
    where
        'a: 'b,
    {
        RunRequest {
            request_id: self.request_id,
            run_id: self.run_id,
            target: target.into(),
            tree_root_path: self.tree_root_path,
            inputs: self.inputs,
            hashin: self.hashin,
            stdin: self.stdin,
            stdout: self.stdout,
            stderr: self.stderr,
            sandbox_dir: self.sandbox_dir,
            scratch: self.scratch,
            credentials: self.credentials,
            ca_bundle: self.ca_bundle,
            deferred: self.deferred,
            options: self.options,
            winsize: self.winsize,
            allotment: self.allotment,
            endpoints: self.endpoints,
            clock: self.clock,
            log_capture: self.log_capture,
            source_map: self.source_map,
        }
    }

    /// The value of a deferred field.
    ///
    /// It is a method of the request, which exists only at run. So using an
    /// unresolved value is a compile error.
    ///
    /// A field with no reference in it resolves to its own text, so a driver never
    /// branches on whether the author used one.
    pub fn resolve<'r, 'd: 'r>(
        &'r self,
        d: &'d Deferred<String>,
    ) -> anyhow::Result<std::borrow::Cow<'r, str>> {
        match self.deferred.get(d.raw()) {
            Some(DeferredValue::Ready(v)) => return Ok(std::borrow::Cow::Borrowed(v.as_str())),
            // Only reachable if a request skipped the managed-driver layer that
            // completes these.
            Some(DeferredValue::NeedsSandbox { .. }) => anyhow::bail!(
                "{:?} names a `${{src://…}}` that was never completed — the sandbox path is \
                 filled in after an artifact is staged and before any driver runs, so this is a \
                 bug in heph rather than in the target's definition",
                d.raw()
            ),
            None => {}
        }
        // The host walks the whole config, so a reference it did not resolve is
        // the host's bug and not the author's. Fail, so that the driver does not
        // get the reference text as if it were a value.
        //
        // Only a *deferred* kind counts. `${FOO:-default}` and every other shell
        // construct passes through unchanged: heph does not own them, and a
        // deferrable field must still accept a command that uses one.
        if hcore::template::has_deferred_ref(d.raw()) {
            anyhow::bail!(
                "the host did not resolve {:?} — a deferred field's value is filled in before the \
                 run, so this is a bug in heph rather than in the target's definition",
                d.raw()
            );
        }
        Ok(std::borrow::Cow::Borrowed(d.raw()))
    }
}
#[cfg(test)]
mod resolve_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn req<'a>(
        id: &'a String,
        target: &'a targetdef::TargetDef,
        deferred: BTreeMap<String, DeferredValue>,
    ) -> RunRequest<'a, 'static> {
        let mut r = RunRequest::new(id, target, PathBuf::new());
        r.deferred = deferred;
        r
    }

    fn target() -> targetdef::TargetDef {
        targetdef::TargetDef {
            cache: targetdef::CacheConfig::on(false),
            ..Default::default()
        }
    }

    #[test]
    fn a_deferred_value_shows_no_contents() {
        let pending = DeferredValue::NeedsSandbox {
            reads: BTreeMap::from([("//a:b".to_string(), "MARKER".to_string())]),
            srcs: BTreeMap::from([("//c:d".to_string(), "dep|x".to_string())]),
        };
        for (value, says) in [
            (DeferredValue::ready("MARKER"), "bytes: 6"),
            (pending, r#""//a:b": 6"#),
        ] {
            let shown = format!("{value:?}");
            assert!(shown.contains(says), "{shown}");
            assert!(!shown.contains("MARKER"), "{shown}");
        }
    }

    /// An unfinished field and a reference with no entry are the host's bugs, and
    /// `resolve` must not return their text as a value.
    #[test]
    fn resolve_distinguishes_ready_from_unfinished_from_never_deferred() {
        let (id, t) = ("r".to_string(), target());

        // Finished: the value, not the reference text.
        let r = req(
            &id,
            &t,
            BTreeMap::from([("${read://a:b}".to_string(), DeferredValue::ready("1.4.2"))]),
        );
        assert_eq!(
            r.resolve(&Deferred::new("${read://a:b}")).expect("ready"),
            "1.4.2"
        );

        // A field with no reference resolves to its own text, so a driver never
        // branches on whether the author used one.
        assert_eq!(
            r.resolve(&Deferred::new("echo hi")).expect("literal"),
            "echo hi"
        );
        // The same for a field with a shell construct, which heph does not own.
        assert_eq!(
            r.resolve(&Deferred::new("${FOO:-d}")).expect("not ours"),
            "${FOO:-d}"
        );

        // Present but unfinished: the error blames the host.
        let stuck = req(
            &id,
            &t,
            BTreeMap::from([(
                "${src://a:b}".to_string(),
                DeferredValue::NeedsSandbox {
                    reads: Default::default(),
                    srcs: Default::default(),
                },
            )]),
        );
        let err = stuck
            .resolve(&Deferred::new("${src://a:b}"))
            .expect_err("must not be swallowed");
        let msg = format!("{err:#}");
        assert!(msg.contains("never completed"), "{msg}");
        assert!(msg.contains("bug in heph"), "blames the host: {msg}");

        // Absent, but the text names a reference: also the host's bug, and also
        // an error.
        let missing = req(&id, &t, BTreeMap::new());
        let err = missing
            .resolve(&Deferred::new("${read://a:b}"))
            .expect_err("must not be swallowed");
        assert!(format!("{err:#}").contains("did not resolve"), "{err:#}");
    }

    /// A driver that puts a field's text into a longer one asks for a text that
    /// the host did not resolve. It is refused: otherwise the target would run
    /// with the reference in its text. The same text behind an escape is the
    /// author's literal.
    #[test]
    fn joined_text_is_refused() {
        let (id, t) = ("r".to_string(), target());
        let r = req(
            &id,
            &t,
            BTreeMap::from([("${read://a:b}".to_string(), DeferredValue::ready("1"))]),
        );
        let err = r
            .resolve(&Deferred::new("v=${read://a:b}"))
            .expect_err("joined by the driver");
        assert!(format!("{err:#}").contains("did not resolve"), "{err:#}");
        assert_eq!(
            r.resolve(&Deferred::new("$${read://a:b}")).expect("escape"),
            "$${read://a:b}"
        );
    }
}

/// Cleanup closure a driver returns for the engine to run after `cache_locally`.
/// The FUSE and OS sandbox layers each supply their own teardown, and the
/// engine's `sandbox_cleaner` queues it.
pub type SandboxCleanupJob = Box<dyn FnOnce() -> std::io::Result<()> + Send + 'static>;

/// An RAII guard a driver returns for the engine to hold and then drop, which
/// releases the resource. The engine never looks inside, so the type is erased:
/// the concrete type (e.g. the FUSE driver's slot guard) stays in the driver
/// crate. Without that, `plugin` and every crate that depends on it would link
/// `sandboxfuse`, `fuser` and libfuse.
pub type SandboxGuard = Box<dyn std::any::Any + Send + 'static>;

/// The most host paths one run may declare, after dedup.
pub const MAX_HOST_PATHS: usize = 64;

/// A host path a run's outputs name, which the engine checks on every local
/// cache hit: a hit whose path is gone is rebuilt rather than served.
///
/// Absolute, normalized (no `.` or `..` component, no empty one; a single
/// trailing `/` is dropped), UTF-8, and free of NUL bytes. The constructor
/// checks this, so a list that crossed the plugin protocol is checked again on
/// decode. The engine checks that the path exists, when it writes the entry.
/// Never part of any hash.
///
/// The paths a driver declares must cover what its outputs name. For a nix
/// store path, one path per closure is enough, since nix never collects a path
/// a live one references.
///
/// Only entries written with a list are checked. An entry with a v1 or v2
/// manifest, and a revision mirrored from the remote, is served unchecked. So a
/// driver that starts to declare host paths must change its def hash (bump its
/// format version), or the entries it cached before keep being served
/// unchecked.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostPath(String);

impl HostPath {
    /// Validate `path` as a host path.
    pub fn new(path: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(!path.is_empty(), "host path is empty");
        anyhow::ensure!(
            !path.contains('\0'),
            "host path {path:?} contains a NUL byte"
        );
        anyhow::ensure!(path.starts_with('/'), "host path {path:?} is not absolute");
        // One trailing slash names the same path; strip it before the
        // component check, so `/nix/store/x/` is `/nix/store/x`.
        let trimmed = match path.strip_suffix('/') {
            Some(t) if !t.is_empty() => t,
            _ => path,
        };
        // `//` trims to `/`, but only `/` itself is the root.
        anyhow::ensure!(
            trimmed != "/" || path == "/",
            "host path {path:?} is not normalized"
        );
        if trimmed != "/" {
            for component in trimmed.split('/').skip(1) {
                anyhow::ensure!(
                    !component.is_empty() && component != "." && component != "..",
                    "host path {path:?} is not normalized"
                );
            }
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Validate `path` as a host path; a non-UTF-8 path is refused.
    pub fn from_path(path: &std::path::Path) -> anyhow::Result<Self> {
        let s = path
            .to_str()
            .with_context(|| format!("host path {} is not UTF-8", path.display()))?;
        Self::new(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_path(&self) -> &std::path::Path {
        std::path::Path::new(&self.0)
    }

    pub fn into_string(self) -> String {
        self.0
    }

    /// Validate every path, deduplicate, and refuse a list longer than
    /// [`MAX_HOST_PATHS`] after dedup. The result is sorted, so the list a run
    /// declares never depends on the order a driver built it in.
    pub fn list<S: AsRef<str>>(paths: impl IntoIterator<Item = S>) -> anyhow::Result<Vec<Self>> {
        let mut out = paths
            .into_iter()
            .map(|p| Self::new(p.as_ref()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Self::normalize_list(&mut out)?;
        Ok(out)
    }

    /// Sort and deduplicate a list of valid paths, and refuse it if it is still
    /// longer than [`MAX_HOST_PATHS`].
    pub fn normalize_list(paths: &mut Vec<Self>) -> anyhow::Result<()> {
        paths.sort();
        paths.dedup();
        anyhow::ensure!(
            paths.len() <= MAX_HOST_PATHS,
            "{} host paths declared, at most {MAX_HOST_PATHS} are allowed",
            paths.len()
        );
        Ok(())
    }
}

impl std::fmt::Display for HostPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod host_path_tests {
    use super::{HostPath, MAX_HOST_PATHS};

    /// Only the shape of a path. The engine checks that it exists.
    #[test]
    fn host_path_shapes() {
        for bad in [
            "",
            "nix/store/x",
            "/nix/store/x/../y",
            "/nix/store/./x",
            "/nix//store/x",
            "//",
            "/nix/store/x\0y",
        ] {
            assert!(HostPath::new(bad).is_err(), "{bad:?} accepted");
        }
        assert_eq!(
            HostPath::new("/nix/store/x/").unwrap().as_str(),
            "/nix/store/x"
        );
        assert_eq!(
            HostPath::new("/nix/store/x").unwrap().as_str(),
            "/nix/store/x"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_host_path_is_refused() {
        use std::os::unix::ffi::OsStrExt as _;
        let p = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/nix/store/\xff"));
        assert!(HostPath::from_path(p).is_err());
    }

    #[test]
    fn host_path_list_dedups_then_caps() {
        let n = |k: usize| (0..k).map(|i| format!("/p/{i}")).collect::<Vec<_>>();
        assert_eq!(
            HostPath::list(n(MAX_HOST_PATHS)).unwrap().len(),
            MAX_HOST_PATHS
        );
        assert!(HostPath::list(n(MAX_HOST_PATHS + 1)).is_err());
        let mut dup = n(MAX_HOST_PATHS);
        dup.push("/p/0".to_owned());
        assert_eq!(HostPath::list(dup).unwrap().len(), MAX_HOST_PATHS);
        assert_eq!(HostPath::list(["/a", "/a/"]).unwrap().len(), 1);
    }
}

#[derive(Default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RunResponse {
    pub artifacts: Vec<outputartifact::OutputArtifact>,
    /// Host paths the outputs name, checked on every local hit (see
    /// [`HostPath`]). Empty for nearly every driver. Ignored for a target with
    /// caching off; a target with `cache.remote` on that declares any fails.
    pub host_paths: Vec<HostPath>,
    /// Removes the sandbox. It comes from the layer that built the sandbox, so
    /// the cleaner thread does not need to know whether that was FUSE or the OS.
    /// The engine queues it once `cache_locally` has finished.
    ///
    /// The OS bridge removes the plain sandbox dir. The FUSE bridge removes its
    /// upper dir directly and not through the live mount: `unlink` of a
    /// directory through the mount leaves the directory behind in the upper dir.
    pub sandbox_cleanup: Option<crate::driver::SandboxCleanupJob>,
    /// What the sandbox needs while its outputs are read, such as the FUSE
    /// driver's slot guards and the OS bridge's holds on staged entries. The
    /// engine holds them across `cache_locally`, and drops them right before it
    /// queues the cleanup. Dropping a slot guard deregisters its slot from the
    /// shared `LayeredFs`.
    pub sandbox_guards: Vec<SandboxGuard>,
}

impl RunResponse {
    pub fn with_artifacts(mut self, artifacts: Vec<outputartifact::OutputArtifact>) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub fn with_host_paths(mut self, host_paths: Vec<HostPath>) -> Self {
        self.host_paths = host_paths;
        self
    }

    pub fn with_sandbox_cleanup(mut self, sandbox_cleanup: Option<SandboxCleanupJob>) -> Self {
        self.sandbox_cleanup = sandbox_cleanup;
        self
    }

    pub fn with_sandbox_guards(mut self, sandbox_guards: Vec<SandboxGuard>) -> Self {
        self.sandbox_guards = sandbox_guards;
        self
    }
}

/// One config field a driver accepts in a `target(...)` call, with its type and
/// documentation. Consumed by the BUILD-file LSP to offer completion and hover for
/// a target's driver-specific keyword arguments.
#[derive(Clone, Debug)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct DriverField {
    pub name: String,
    pub ty: hcore::htvalue::signature::ParamType,
    pub doc: String,
    pub required: bool,
    /// Whether the field's value is data and does not shape the graph. Its type
    /// is then a [`Deferred`] (or a container of one), so it may carry:
    ///
    /// - a `${read://…}`, when the driver
    ///   [accepts deferred values](DriverSchema::accepts_deferred);
    /// - a `${param:…}`, which the host substitutes after `get` for a target
    ///   that declares params.
    ///
    /// A field without it (deps, outputs, a runner, a name…) refuses
    /// `${param:…}`, so a param's value can never choose an edge, an output or a
    /// runner.
    ///
    /// Unlike `accepts_deferred`, it is per field. `bash` refuses `${read://…}`
    /// in `run`, which is still a `Deferred` field. It takes `${param:…}` there,
    /// because a param is substituted before any driver parses.
    ///
    /// `#[derive(Spec)]` derives it from the field's type. It is `false` for a
    /// hand-written field. It crosses the plugin protocol
    /// (`SchemaField.deferred`).
    pub deferred: bool,
}

impl DriverField {
    /// A field that takes no `${param:…}` (`deferred: false`).
    pub fn new(
        name: impl Into<String>,
        ty: hcore::htvalue::signature::ParamType,
        doc: impl Into<String>,
        required: bool,
    ) -> Self {
        Self {
            name: name.into(),
            ty,
            doc: doc.into(),
            required,
            deferred: false,
        }
    }

    pub fn with_deferred(mut self, deferred: bool) -> Self {
        self.deferred = deferred;
        self
    }
}

/// Declarative description of the config a driver understands. Returned by
/// [`Driver::schema`]; an empty `fields` means the driver accepts no config.
#[derive(Clone, Debug, Default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct DriverSchema {
    pub fields: Vec<DriverField>,
    /// Whether this driver understands **deferred values**: a
    /// `${read://pkg:name}` reference in an option, which the host resolves at
    /// run. The host refuses a reference in a target of a driver that does not.
    ///
    /// It is for the whole driver. Which fields take a reference needs no flag:
    /// [`Deferred`] is the only type that accepts one, and
    /// `String::from_spec_value` rejects the reserved prefixes. So a reference in
    /// `out`, `deps`, `name` or a glob is a parse error in every driver.
    ///
    /// The refusal protects against a driver whose own decoder checks nothing.
    /// It would read `"${read://infra:role-arn}"` as a literal, and run the
    /// target with the text of the reference as the value. That run could exit 0.
    /// So the default is `false`.
    ///
    /// It does not cross the plugin protocol. For a loaded plugin's driver, the
    /// host takes it as true if any field is [`deferred`](DriverField::deferred).
    /// So a driver whose references are deeper in a value than the derive looks
    /// must mark that field.
    pub accepts_deferred: bool,
}

impl DriverSchema {
    pub fn with_fields(mut self, fields: Vec<DriverField>) -> Self {
        self.fields = fields;
        self
    }

    pub fn with_accepts_deferred(mut self, accepts_deferred: bool) -> Self {
        self.accepts_deferred = accepts_deferred;
        self
    }
}

/// Every registered driver's [`DriverSchema`], by registry name: sorted, so a
/// listing or a digest over it never depends on registration order.
pub type DriverSchemas = std::collections::BTreeMap<String, DriverSchema>;

/// The engine's registered drivers' schemas, as a plugin reads them: the
/// buildfile plugin builds `heph.types.<driver>.Kwargs` from them.
///
/// Sealed once, when the engine seals its function registry (every plugin is
/// registered by then). Reading it before is an error and not an empty set,
/// because a plugin that cached an empty set would serve it for its whole life.
/// `FunctionSlot` does the same. Unlike the function registry, the schemas are
/// plain data that keep nothing alive, so the slot holds them strongly.
#[derive(Debug, Default)]
pub struct DriverSchemaSlot {
    sealed: std::sync::OnceLock<std::sync::Arc<DriverSchemas>>,
}

impl DriverSchemaSlot {
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::default())
    }

    /// A slot already sealed with `schemas`: for callers (the LSP, tests) that
    /// hold the schemas rather than an engine.
    pub fn sealed(schemas: DriverSchemas) -> std::sync::Arc<Self> {
        let slot = Self::new();
        slot.seal_with(|| schemas);
        slot
    }

    /// Seal the slot with what `schemas` returns, called only if it is not
    /// sealed yet: the first seal wins, so a sealed slot costs one load.
    pub fn seal_with(&self, schemas: impl FnOnce() -> DriverSchemas) {
        if self.sealed.get().is_none() {
            // A concurrent seal may win; both read the same registered drivers.
            let _won = self.sealed.set(std::sync::Arc::new(schemas()));
        }
    }

    /// The sealed schemas.
    pub fn get(&self) -> anyhow::Result<std::sync::Arc<DriverSchemas>> {
        self.sealed.get().cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "the driver schemas were read before every plugin was registered; \
                 they are readable once the engine has finished loading plugins"
            )
        })
    }
}

#[cfg(test)]
mod schema_slot_tests {
    use super::*;

    fn one(name: &str) -> DriverSchemas {
        DriverSchemas::from([(name.to_string(), DriverSchema::default())])
    }

    /// Read before the seal, the slot errs and stays unsealed: the seal that
    /// follows is what every later read sees.
    #[test]
    fn read_before_seal_errs_then_seals() {
        let slot = DriverSchemaSlot::new();
        let err = slot.get().expect_err("unsealed");
        assert!(
            format!("{err:#}").contains("before every plugin was registered"),
            "{err:#}"
        );
        assert!(slot.get().is_err(), "an error is not cached as a value");
        slot.seal_with(|| one("a"));
        let keys: Vec<String> = slot.get().expect("sealed").keys().cloned().collect();
        assert_eq!(keys, ["a"]);
    }

    /// The first seal wins: a second `seal_with` never calls its closure.
    #[test]
    fn second_seal_not_called() {
        let slot = DriverSchemaSlot::sealed(one("a"));
        slot.seal_with(|| panic!("a sealed slot builds nothing"));
        let keys: Vec<String> = slot.get().expect("sealed").keys().cloned().collect();
        assert_eq!(keys, ["a"]);
    }
}

/// A driver option whose value may arrive late.
///
/// Without it, an option's value must be a literal in the BUILD file, even when
/// something else owns the value: Terraform state, a release process, a script.
/// Somebody then has to keep the copy in the BUILD file up to date by hand.
///
/// # The whole of a driver's diff
///
/// ```ignore
///  #[derive(Spec)]
///  struct MySpec {
/// -    role: String,
/// +    role: Deferred<String>,
///  }
/// ```
///
/// No parsing, no edge collection, no substitution call, no schema annotation.
/// The host walks the raw config for references, appends the dependency edges
/// after `parse`, resolves the producers and hands the values over. A driver has
/// no part in it, because a driver's mistake here would be silent. With a missed
/// edge, the producer never builds and the value never enters the key. With a
/// missed substitution, the reference text is used as the value.
///
/// # Why it does not deref
///
/// Reading it requires a [`RunRequest`], which exists only at run. So using an
/// unresolved value is a compile error.
///
/// # Why it is `transparent`
///
/// It serializes as a plain string, so a field that changes from `String` to
/// `Deferred<String>` keeps its serialized shape. `heph inspect def` prints a
/// driver's `raw_def` verbatim. Without `transparent`, `run` of every exec and
/// bash target would print as `[{"raw":"sh"}, …]` and not as
/// `["sh", "-c", …]`, which breaks whatever parses that output.
///
/// A def hash is not made from the serialized shape: that shape holds
/// addresses, and `Hash` below leaves them out.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Deferred<T> {
    /// The field's text exactly as the BUILD file wrote it: a bare literal, a
    /// lone `${read://…}`, or a template mixing the two.
    raw: String,
    // `fn() -> T` rather than `T`: the parameter is a tag, so `Deferred<T>`
    // should not inherit `T`'s auto-traits or drop-check.
    #[serde(skip)]
    _t: std::marker::PhantomData<fn() -> T>,
}

impl<T> Deferred<T> {
    pub fn new(raw: impl Into<String>) -> Self {
        Self {
            raw: raw.into(),
            _t: std::marker::PhantomData,
        }
    }

    /// The unresolved text.
    ///
    /// For the host (which does the substitution) and for diagnostics. A driver
    /// that wants the *value* calls [`RunRequest::resolve`].
    pub fn raw(&self) -> &str {
        &self.raw
    }
}

/// Hashes the text by its parts, and leaves out the address of a `${read://…}`
/// and of a `${src://…}`. heph makes each a hashed input whose record in the key
/// binds the content to its place, so renaming a producer rebuilds nothing. See
/// [`hash_text`](hcore::references::hash_text) for the bytes.
///
/// A `String` hashes differently, even for a text without a reference. So
/// changing a field from one type to the other moves the def hash of every
/// target of the driver.
impl<T> std::hash::Hash for Deferred<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        hcore::references::hash_text(&self.raw, state);
    }
}

impl<T> PartialEq for Deferred<T> {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}

impl<T> Eq for Deferred<T> {}

impl<T> std::fmt::Debug for Deferred<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Deferred({:?})", self.raw)
    }
}

/// What [`Driver::check_network`] is asked. This is plain data, so that it can go
/// to a driver in another library.
#[derive(Clone)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct NetworkCheckRequest<'a> {
    /// As [`RunRequest::request_id`].
    pub request_id: &'a str,
    /// Of this check, as [`RunRequest::run_id`].
    pub run_id: &'a str,
    pub target: &'a targetdef::TargetDef,
    /// An empty folder, in place of the target's sandbox.
    pub sandbox_dir: PathBuf,
    /// As [`RunRequest::ca_bundle`]. A driver handles both in the same code, so that
    /// a check trusts what a run trusts.
    pub ca_bundle: Option<PathBuf>,
    pub tree_root_path: PathBuf,
    /// [`RunOptions::cwd`] of an entrypoint's run. `None` for any other target.
    pub cwd: Option<PathBuf>,
    /// [`RunOptions::base_env`], for the same targets as `cwd`.
    pub base_env: Option<Vec<(std::ffi::OsString, std::ffi::OsString)>>,
    /// The server, as the user wrote it.
    pub host: &'a str,
    /// The program and the arguments of heph's helper, which connects to `host`
    /// and writes its report to standard output.
    pub helper: &'a [String],
    /// When heph cancels the check. The driver does not have to watch it.
    pub limit: std::time::Duration,
}

impl<'a> NetworkCheckRequest<'a> {
    /// A check of no request and no run, in the root `/`, with the limit 0. Set
    /// the other fields afterwards.
    pub fn new(
        target: &'a targetdef::TargetDef,
        sandbox_dir: PathBuf,
        host: &'a str,
        helper: &'a [String],
    ) -> Self {
        Self {
            request_id: "",
            run_id: "",
            target,
            sandbox_dir,
            ca_bundle: None,
            tree_root_path: PathBuf::from("/"),
            cwd: None,
            base_env: None,
            host,
            helper,
            limit: std::time::Duration::ZERO,
        }
    }
}

/// Without `base_env`, which can hold secrets.
impl std::fmt::Debug for NetworkCheckRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkCheckRequest")
            .field("run_id", &self.run_id)
            .field("target", &self.target.addr)
            .field("cwd", &self.cwd)
            .field("host", &self.host)
            .field("helper", &self.helper)
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

/// The answer of [`Driver::check_network`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum NetworkCheck {
    /// The driver starts no command: it connects from heph's own process. heph
    /// then makes the connection, with the CAs and the proxy of its own clients.
    FromHeph,
    /// The helper ran and exited 0.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    Ran {
        stdout: String,
        /// The variables that the helper did not have, sorted, because their
        /// values need a build.
        unset_env: Vec<String>,
    },
    /// The helper cannot run where the target's command runs.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    Refused {
        reason: String,
        /// The end of the helper's standard error. Apart from `reason`, because
        /// heph has its own reason for a check that reached its limit.
        said: String,
    },
}

impl NetworkCheck {
    /// [`Ran`](Self::Ran), with the names in `unset_env` sorted.
    pub fn ran(stdout: impl Into<String>, unset_env: std::collections::BTreeSet<String>) -> Self {
        Self::Ran {
            stdout: stdout.into(),
            unset_env: unset_env.into_iter().collect(),
        }
    }

    /// A refusal before anything started.
    pub fn refused(reason: impl Into<String>) -> Self {
        Self::refused_saying(reason, "")
    }

    /// A refusal because the helper failed. `said` is the end of its standard
    /// error.
    pub fn refused_saying(reason: impl Into<String>, said: impl Into<String>) -> Self {
        Self::Refused {
            reason: reason.into(),
            said: said.into(),
        }
    }
}

/// Parses targets into defs, and runs them, without a sandbox from heph.
///
/// Two heph processes may run one target at the same moment when it is not
/// cached. A driver whose runs write anything shared outside their outputs (a
/// file in the home, a daemon's state) must not rely on heph to keep the two
/// apart: it takes a lock of its own, or writes so that either order is right.
#[async_trait]
pub trait Driver: Send + Sync {
    fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse>;

    /// Describe the config fields this driver accepts on a target, so tooling
    /// (the BUILD-file LSP) can complete and document them. A config-less driver
    /// returns `DriverSchema::default()` (no fields). Typically generated by
    /// `#[derive(Spec)]` via `MySpec::schema()`.
    fn schema(&self) -> DriverSchema;

    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse>;
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse>;
    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse>;
    /// Whether [`run_shell`](Self::run_shell) is this driver's own. False for a
    /// managed driver that leaves `--shell` to the host's exec fallback. The
    /// fallback then spawns the shell, and it can take a PTY slave whatever the
    /// driver itself offered.
    fn supports_shell(&self) -> bool {
        true
    }
    /// Whether this driver reads [`RunRequest::log_capture`], so its log
    /// streams to the run's writers as it is produced. False for a driver
    /// that returns its log at the end of the run instead: it may still write
    /// there, or may write nothing until it returns its log. Diagnostics only
    /// (what a reader says while no byte has arrived); it never reaches a hash.
    ///
    /// The driver declares the answer, and heph does not check it. A driver that
    /// answers true and then ignores `log_capture` looks like a streaming run
    /// that prints nothing, until it returns.
    fn streams_log(&self) -> bool {
        true
    }
    async fn run_shell<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse>;
    /// Connect to a server from where the target connects, and report what came.
    ///
    /// A driver that starts a command for its targets starts `req.helper` in place
    /// of it: in the same runner, and with the same environment. Nothing of the
    /// target is built for a check, so there are no inputs, scratch caches,
    /// credentials or deferred values. The driver keeps no log and collects no
    /// output.
    ///
    /// The default is for a driver that connects from heph's own process. A driver
    /// that starts commands and does not start the helper must refuse instead
    /// ([`NetworkCheck::refused`]): otherwise the report is about another network
    /// than the target's. heph cannot see that a driver left this out.
    async fn check_network(
        &self,
        _req: NetworkCheckRequest<'_>,
        _ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        Ok(NetworkCheck::FromHeph)
    }
    /// Whether this driver's `run` starts and stops its [`RunRequest::clock`]
    /// around the target's process, so that a `timeout` covers the process
    /// alone. False (the default): the engine times the whole `run`. A driver
    /// that says true and never starts the clock is never timed out.
    fn arms_run_clock(&self) -> bool {
        false
    }
    /// Whether [`RunRequest::ca_bundle`] reaches this driver. False only for a
    /// loaded plugin whose connection cannot carry it. heph answers this for a
    /// plugin, so a driver has no reason to implement it.
    fn gets_ca_bundle(&self) -> bool {
        true
    }
    /// Whether a consumer of this driver's targets gets the `transitive` of the
    /// targets' deps, as it would by depending on those directly. True is for a
    /// driver that re-exports its deps, not for one that makes something from
    /// them. The target's own `transitive` is added to it, and wins where both
    /// set one variable. False (the default): a consumer gets the target's own
    /// `transitive` alone.
    ///
    /// True makes the engine build the target's def while it builds a
    /// consumer's. So the driver answers this, and not a def: there is no def
    /// yet when the engine asks.
    fn forwards_transitive(&self) -> bool {
        false
    }
}
