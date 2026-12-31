//! What the BUILD-file functions that download a file have in common: their
//! shared arguments ([`FetchArgs`]) and the targets they declare. These are an
//! `http_fetch` of the file and, with `extract = True`, an `archive.extract`
//! (`docs/ARCHIVE.md`) that unpacks it.
//!
//! A function keeps what is about its source: the arguments that say which
//! file, and the URL they lead to ([`Fetch`]). [`signature`] and [`args_doc`]
//! join its own arguments with the shared ones. `http_fetch` does the fetching,
//! the pinning (`sha256`) and the caching, as for a `target(...)` in a BUILD
//! file.
//!
//! The host hashes everything declared. An option added to a target without
//! being asked for changes the key of every file already cached.

use anyhow::{Context as _, bail};
use harchive::Format;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hplugin::driver::DriverSchema;
use hplugin::driver::targetdef::DependentsKey;
use hplugin::function::{DeclaredTarget, FnOutcome, spec_params, spec_params_doc};
use hplugin::htspec::{FromSpecValue, KEY_ON_INPUTS, Spec, SpecFields, TargetSpecCache};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
use std::collections::HashMap;
use std::num::NonZeroU64;

pub mod bearer;
pub mod object;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;

/// The builtin driver that fetches a file. It is named, not imported: a plugin
/// is a cdylib, and `http_fetch` is in the host.
pub const HTTP_FETCH: &str = "http_fetch";

/// The builtin driver that unpacks an archive. It is named, not imported:
/// linking it would put the unpacker and its codecs into each plugin's cdylib.
const ARCHIVE_EXTRACT: &str = "archive.extract";

/// Suffix of the fetch target's name when the file is extracted. The extracted
/// tree takes `name`, and the archive takes `<name>_archive`.
pub const ARCHIVE_SUFFIX: &str = "_archive";

/// What is percent-encoded in a path segment or a query value: every character
/// outside RFC 3986's unreserved set. So a name reaches the server as written,
/// whatever it contains.
pub const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The arguments that every such function takes. Their names, types and docs
/// are written here once: [`signature`] and [`args_doc`] read them. An omitted
/// optional argument arrives as `None`, which every optional field decodes as
/// its default.
///
/// A field's type checks that argument alone. [`FetchArgs::declare`] checks the
/// rules between arguments: what applies only with or without `extract`.
#[derive(Spec)]
pub struct FetchArgs {
    /// The target name. The function returns `//<pkg>:<name>`.
    #[spec(required)]
    name: NonEmpty,
    /// The file's SHA-256, forwarded to `http_fetch`. Without it the content
    /// is not verified, and `http_fetch` warns.
    #[spec(ty = ParamType::String)]
    sha256: Option<String>,
    /// Unpack the file (default `False`).
    extract: bool,
    /// With `extract` only: the archive format, `tar`, `tar.gz`, `tar.xz`,
    /// `tar.zst`, `zip`, or `gz` (one gzipped file). By default it is inferred
    /// from the suffix of the file's name.
    #[spec(ty = FormatArg::spec_param_type())]
    format: Option<FormatArg>,
    /// With `extract` only: how many leading path components to drop, as `tar
    /// --strip-components` (default 0).
    #[spec(ty = ParamType::Int)]
    strip_components: Option<u32>,
    /// With `extract` only: the most bytes the archive's entries may decode to
    /// (default 4 GiB). In a tar, the entries that `include` leaves out count
    /// too.
    #[spec(ty = ParamType::Int)]
    max_bytes: Option<NonZeroU64>,
    /// With `extract` only: the most entries the archive may hold (default
    /// 1,000,000).
    #[spec(ty = ParamType::Int)]
    max_entries: Option<NonZeroU64>,
    /// With `extract` only: glob patterns over the unpacked paths, a string or
    /// a list, in the syntax of `relocate`'s `include`. Only the files that
    /// match a pattern are extracted, and each pattern must match a file.
    /// Default: every entry.
    include: Vec<String>,
    /// With `extract` only: glob patterns (`include`'s syntax) naming the
    /// unpacked files that are support files. They are staged beside the
    /// output but are never on `PATH`: use it for a tool that needs the rest
    /// of its release. Each pattern must match a file, which is extracted
    /// whether or not `include` matches it. Needs `include`, whose files are
    /// the output. A file that both match is refused. Default: none.
    support_files: Vec<String>,
    /// `True` marks the fetched file executable, or with `extract` every
    /// unpacked file (default `False`). With `extract` only, it may be glob
    /// patterns naming the unpacked files to make executable.
    #[spec(ty = ExecutableArg::spec_param_type())]
    executable: ExecutableArg,
    /// Without `extract`: the name of the fetched file (default: its own
    /// name). With `extract`: the output directory (default `name`).
    #[spec(ty = ParamType::String)]
    out: Option<String>,
    /// The credential targets to fetch the file with, when it is private.
    #[spec(ty = ParamType::list(ParamType::String))]
    credentials: Addrs,
    /// How to cache the fetched file and, with `extract`, the unpacked files.
    /// It takes what every driver's `cache` takes: `False` turns off both
    /// tiers, and `{"remote": False}` keeps the files local. Default: local and
    /// remote.
    #[spec(ty = TargetSpecCache::spec_param_type())]
    cache: Option<TargetSpecCache>,
}

/// The file to fetch, as the function's own arguments name it.
#[derive(Debug, Default)]
pub struct Fetch<'a> {
    /// The URL, or a `${read://…}` of a target that writes it.
    pub url: String,
    /// The file's own name. The file is saved under it, and `format` is
    /// inferred from it.
    pub file_name: &'a str,
    /// Request headers. They are hashed, so none may hold a secret.
    pub headers: &'a [(&'a str, &'a str)],
    /// Says that the content cannot be pinned (`http_fetch`'s `unpinned`). This
    /// silences the warning about a missing `sha256`.
    pub unpinned: bool,
    /// The targets that a 404 tells the user to run again (`http_fetch`'s
    /// `refresh`).
    pub refresh: Vec<String>,
}

/// The signature of a function that takes `F`'s arguments and the shared ones,
/// all by name.
pub fn signature<F: SpecFields>() -> FnSignature {
    let mut named = spec_params::<FetchArgs>();
    named.extend(spec_params::<F>());
    named.sort_by(|a, b| a.name.cmp(&b.name));
    FnSignature {
        positional: vec![],
        named,
        variadic: None,
        returns: ParamType::String,
    }
}

/// The Markdown list of the same arguments and their docs, the required ones
/// first.
pub fn args_doc<F: SpecFields>() -> String {
    let mut fields = FetchArgs::schema().fields;
    fields.extend(F::schema().fields);
    fields.sort_by_key(|f| !f.required);
    spec_params_doc(&DriverSchema {
        fields,
        accepts_deferred: false,
    })
}

impl FetchArgs {
    /// Decodes the shared arguments of a call. Returns the others too, for the
    /// function to decode.
    pub fn parse(named: &HashMap<String, Value>) -> anyhow::Result<(Self, HashMap<String, Value>)> {
        let (shared, own) = named
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .partition(|(k, _)| Self::KEYS.contains(&k.as_str()));
        let args = Self::from(&shared)?;
        check_name(&args.name.0)?;
        Ok((args, own))
    }

    pub fn name(&self) -> &str {
        &self.name.0
    }

    pub fn credentials(&self) -> &[String] {
        &self.credentials.0
    }

    pub fn cache(&self) -> Option<TargetSpecCache> {
        self.cache
    }

    /// Declares the fetch of `fetch` and, with `extract`, the extract over it.
    /// The outcome's value is the address of the target called `name`.
    pub fn declare(self, pkg: &str, fetch: Fetch<'_>) -> anyhow::Result<FnOutcome> {
        let Self {
            name: NonEmpty(name),
            sha256,
            extract,
            format,
            strip_components,
            max_bytes,
            max_entries,
            include,
            support_files,
            executable,
            out,
            credentials: Addrs(credentials),
            cache,
        } = self;
        let Fetch {
            url,
            file_name,
            headers: request_headers,
            unpinned,
            refresh,
        } = fetch;
        let strip = strip_components.unwrap_or(0);
        // Every option below is forwarded only when passed. A default written
        // out would change the key of every file already cached.
        let cache = cache.map(cache_value);
        let limits: Vec<_> = [("max_bytes", max_bytes), ("max_entries", max_entries)]
            .into_iter()
            .filter_map(|(key, count)| Some((key.to_string(), count_value(count?))))
            .collect();

        let mut outcome = FnOutcome::from(Value::String(format!("//{pkg}:{name}")));
        let mut config: HashMap<String, Value> = [("url".to_string(), Value::String(url))].into();
        if !request_headers.is_empty() {
            config.insert("headers".to_string(), headers(request_headers));
        }
        if !credentials.is_empty() {
            config.insert("credentials".to_string(), strings(credentials));
        }
        if !refresh.is_empty() {
            config.insert("refresh".to_string(), strings(refresh));
        }
        if unpinned {
            config.insert("unpinned".to_string(), Value::Bool(true));
        }
        if let Some(sha) = sha256 {
            config.insert("sha256".to_string(), Value::String(sha));
        }
        if let Some(cache) = &cache {
            config.insert("cache".to_string(), cache.clone());
        }

        if !extract {
            if format.is_some()
                || strip != 0
                || !include.is_empty()
                || !support_files.is_empty()
                || !limits.is_empty()
            {
                bail!(
                    "`format`, `strip_components`, `include`, `support_files`, `max_bytes` and \
                     `max_entries` apply only with `extract = True`"
                );
            }
            let out = out.unwrap_or_else(|| file_name.to_string());
            config.insert("out".to_string(), Value::String(out));
            match executable {
                ExecutableArg::No => {}
                ExecutableArg::All => {
                    config.insert("executable".to_string(), Value::Bool(true));
                }
                ExecutableArg::Patterns(_) => bail!(
                    "`executable` as glob patterns applies only with `extract = True`; without \
                     it {file_name:?} is one file: set `executable = True`"
                ),
            }
            outcome.declare_target(DeclaredTarget {
                name,
                driver: HTTP_FETCH.to_string(),
                config,
                ..Default::default()
            });
            return Ok(outcome);
        }

        let format = match format {
            Some(FormatArg(f)) => f,
            None => Format::infer(file_name).with_context(|| {
                format!(
                    "cannot tell the archive format of {file_name:?} from its name; set \
                     `format =` (one of: {})",
                    Format::spellings().join(", ")
                )
            })?,
        };
        if format == Format::Gz && strip != 0 {
            bail!(
                "`strip_components` with a `gz` file would remove its one file, which has no \
                 directory to strip; drop it"
            );
        }
        if out.as_deref().unwrap_or(&name) == file_name {
            bail!(
                "the extracted directory and the fetched archive would both be {file_name:?} in \
                 the package; set `out` to another directory name"
            );
        }

        config.insert("out".to_string(), Value::String(file_name.to_string()));
        let archive = format!("{name}{ARCHIVE_SUFFIX}");
        let mut unpack: HashMap<String, Value> = [
            ("src".to_string(), Value::String(format!(":{archive}"))),
            (
                "format".to_string(),
                Value::String(format.as_str().to_string()),
            ),
        ]
        .into();
        outcome.declare_target(DeclaredTarget {
            name: archive,
            driver: HTTP_FETCH.to_string(),
            config,
            ..Default::default()
        });
        if strip != 0 {
            unpack.insert("strip_components".to_string(), Value::Int(i64::from(strip)));
        }
        if !include.is_empty() {
            unpack.insert("include".to_string(), strings(include));
        }
        if !support_files.is_empty() {
            unpack.insert("support_files".to_string(), strings(support_files));
        }
        match executable {
            ExecutableArg::No => {}
            ExecutableArg::All => {
                unpack.insert("executable".to_string(), Value::Bool(true));
            }
            ExecutableArg::Patterns(p) => {
                unpack.insert("executable".to_string(), strings(p));
            }
        }
        unpack.extend(limits);
        if let Some(out) = out {
            unpack.insert("out".to_string(), Value::String(out));
        }
        if let Some(cache) = cache {
            unpack.insert("cache".to_string(), cache);
        }
        outcome.declare_target(DeclaredTarget {
            name,
            driver: ARCHIVE_EXTRACT.to_string(),
            config: unpack,
            ..Default::default()
        });
        Ok(outcome)
    }
}

#[derive(Debug)]
pub struct NonEmpty(pub String);

impl FromSpecValue for NonEmpty {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let s = String::from_spec_value(v)?;
        if s.is_empty() {
            bail!("must be a non-empty string");
        }
        Ok(Self(s))
    }

    fn spec_param_type() -> ParamType {
        ParamType::String
    }
}

/// A list of target addresses, each a non-empty string. Unlike a `Vec<String>`,
/// it refuses a bare string.
#[derive(Default)]
struct Addrs(Vec<String>);

impl FromSpecValue for Addrs {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        match v {
            Value::Null() => Ok(Self::default()),
            Value::List(items) => items
                .iter()
                .map(|item| match NonEmpty::from_spec_value(item) {
                    Ok(addr) => Ok(addr.0),
                    Err(e) => {
                        Err(e.context(format!("must be a list of target addresses, got {item:?}")))
                    }
                })
                .collect::<anyhow::Result<_>>()
                .map(Self),
            other => bail!("must be a list of target addresses, got {other:?}"),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::list(ParamType::String)
    }
}

/// The `format` argument: one of [`Format`]'s spellings. It is checked at the
/// call, so a typo fails in the BUILD file and not at the declared extract. It
/// is a newtype because `Format` and [`FromSpecValue`] are both from other
/// crates.
#[derive(Clone, Copy, Debug)]
struct FormatArg(Format);

impl FromSpecValue for FormatArg {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        Format::parse(&String::from_spec_value(v)?).map(Self)
    }

    fn spec_param_type() -> ParamType {
        ParamType::one_of(Format::ALL.iter().map(|f| f.as_str()))
    }
}

/// The `executable` argument: a bool, or glob patterns (a string or a list)
/// naming the unpacked files to make executable. An empty list is `False`.
///
/// A bad pattern is not refused here, since this crate links no glob engine.
/// The declared `archive.extract` refuses it when it is parsed.
#[derive(Debug, Default)]
enum ExecutableArg {
    #[default]
    No,
    All,
    Patterns(Vec<String>),
}

impl FromSpecValue for ExecutableArg {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        match v {
            Value::Null() | Value::Bool(false) => Ok(Self::No),
            Value::Bool(true) => Ok(Self::All),
            Value::String(_) | Value::List(_) => {
                let patterns = Vec::<String>::from_spec_value(v)?;
                Ok(if patterns.is_empty() {
                    Self::No
                } else {
                    Self::Patterns(patterns)
                })
            }
            other => bail!("{EXECUTABLE_TYPE_ERROR}, got {other:?}"),
        }
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![
            ParamType::Bool,
            ParamType::String,
            ParamType::list(ParamType::String),
        ])
    }
}

/// The error for a wrong `executable` value. Keep it equal, word for word, to
/// the one of `archive.extract` (`crates/plugin-archive/src/extract.rs`): both
/// take the same option.
const EXECUTABLE_TYPE_ERROR: &str =
    "`executable` must be a bool, a glob pattern or a list of glob patterns";

/// A `cache` argument as a declared target's own `cache` option. It is in the
/// dict form, so the target parses exactly what was passed.
pub fn cache_value(c: TargetSpecCache) -> Value {
    // Destructured, so that a field added to `TargetSpecCache` fails to compile
    // here. Otherwise it would not reach the declared targets.
    let TargetSpecCache {
        local,
        remote,
        history,
        max_age_local,
        dependents_key,
    } = c;
    let mut map: HashMap<String, Value> = [
        ("enabled".to_string(), Value::Bool(local)),
        ("remote".to_string(), Value::Bool(remote)),
        ("history".to_string(), Value::Int(i64::from(history))),
    ]
    .into();
    // Written only when it is not the default: an older host does not know
    // `key_on` and refuses it.
    if dependents_key == DependentsKey::Hashin {
        map.insert(
            "key_on".to_string(),
            Value::String(KEY_ON_INPUTS.to_owned()),
        );
    }
    // Nothing is lost here: a parsed max age is whole seconds, which the
    // duration grammar reads back. `remote` is already false beside it.
    if let Some(age) = max_age_local {
        map.insert("max_age_local".to_string(), Value::String(age.to_string()));
    }
    Value::Map(map)
}

/// Request headers as `http_fetch`'s `headers` option.
pub fn headers(pairs: &[(&str, &str)]) -> Value {
    Value::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
            .collect(),
    )
}

fn strings(items: Vec<String>) -> Value {
    Value::List(items.into_iter().map(Value::String).collect())
}

/// A count argument (`max_bytes`, `max_entries`) as the extract's option: an
/// `Int`, unless it does not fit one.
fn count_value(n: NonZeroU64) -> Value {
    let n = n.get();
    i64::try_from(n).map_or(Value::Uint(n), Value::Int)
}

/// Refuses a target name that the returned address cannot carry: one with a
/// character that ends a name in the address grammar.
fn check_name(name: &str) -> anyhow::Result<()> {
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | ':' | '|' | '"' | '/'))
    {
        bail!("`name` {name:?} is not a valid target name");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A function with one argument of its own.
    #[derive(Debug, Spec)]
    struct OwnArgs {
        /// Where the file is.
        #[spec(required)]
        at: NonEmpty,
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn args(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    fn declare(extra: &[(&str, Value)], fetch: Fetch<'_>) -> anyhow::Result<FnOutcome> {
        let mut named = args(extra);
        named.insert("name".to_string(), s("data"));
        FetchArgs::parse(&named)?.0.declare("pkg", fetch)
    }

    fn file(file_name: &str) -> Fetch<'_> {
        Fetch {
            url: "https://files.example/f".to_string(),
            file_name,
            ..Fetch::default()
        }
    }

    /// The headers and `unpinned` belong to the request. So the fetch has them,
    /// with and without `extract`, and the extract never does.
    #[test]
    fn headers_and_unpinned_are_the_fetchs() {
        for extract in [false, true] {
            let out = declare(
                &[("extract", Value::Bool(extract))],
                Fetch {
                    headers: &[("Accept-Encoding", "identity")],
                    unpinned: true,
                    ..file("d.tar.gz")
                },
            )
            .expect("declare");
            assert_eq!(out.value(), &s("//pkg:data"));
            let (fetch, rest) = out.targets().split_first().expect("a target");
            assert_eq!(
                fetch.config,
                args(&[
                    ("url", s("https://files.example/f")),
                    ("out", s("d.tar.gz")),
                    ("headers", headers(&[("Accept-Encoding", "identity")])),
                    ("unpinned", Value::Bool(true)),
                ]),
                "extract: {extract}"
            );
            assert_eq!(rest.len(), usize::from(extract));
            for t in rest {
                assert_eq!(
                    t.config,
                    args(&[("src", s(":data_archive")), ("format", s("tar.gz"))])
                );
            }
        }
    }

    /// One signature and one doc hold the function's own arguments and the
    /// shared ones. A call's arguments are split into the two again.
    #[test]
    fn a_functions_own_arguments_join_the_shared_ones() {
        let sig = signature::<OwnArgs>();
        let names: Vec<_> = sig.named.iter().map(|p| &*p.name).collect();
        assert_eq!(names.len(), FetchArgs::KEYS.len() + 1);
        assert!(names.is_sorted(), "{names:?}");
        assert!(names.contains(&"at") && names.contains(&"sha256"));

        let doc = args_doc::<OwnArgs>();
        let first: Vec<_> = doc.lines().take(2).collect();
        assert!(
            first[0].starts_with("- `name` (required)")
                && first[1].starts_with("- `at` (required)"),
            "{doc}"
        );

        let mut named = args(&[("name", s("data")), ("at", s("here"))]);
        let (shared, own) = FetchArgs::parse(&named).expect("shared arguments");
        assert_eq!(shared.name(), "data");
        assert_eq!(OwnArgs::from(&own).expect("own arguments").at.0, "here");
        named.insert("typo".to_string(), s("x"));
        let (_, own) = FetchArgs::parse(&named).expect("shared arguments");
        let err = OwnArgs::from(&own).expect_err("an unknown argument");
        assert!(format!("{err:#}").contains("typo"), "{err:#}");
    }

    /// `archive.extract` has a type of its own for `executable`. Its test pins
    /// the same literal, so the two errors stay equal.
    #[test]
    fn executable_accepts_and_refuses_as_the_extract_does() {
        assert_eq!(
            ExecutableArg::spec_param_type(),
            ParamType::union(vec![
                ParamType::Bool,
                ParamType::String,
                ParamType::list(ParamType::String),
            ])
        );
        let e = ExecutableArg::from_spec_value(&Value::Int(1)).unwrap_err();
        assert_eq!(
            format!("{e:#}"),
            "`executable` must be a bool, a glob pattern or a list of glob patterns, got Int(1)"
        );
    }

    /// The fetched archive and the directory it is unpacked into cannot have
    /// the same name, whether `out` or `name` names the directory.
    #[test]
    fn the_directory_may_not_take_the_archives_name() {
        let extract = ("extract", Value::Bool(true));
        for (extra, file_name) in [
            (vec![extract.clone(), ("format", s("zip"))], "data"),
            (vec![extract, ("out", s("d.zip"))], "d.zip"),
        ] {
            let err = declare(&extra, file(file_name)).expect_err("the two clash");
            assert!(format!("{err:#}").contains("set `out`"), "{err:#}");
        }
    }
}
