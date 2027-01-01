//! Guards that the generic crates name no vendor.
//!
//! A vendor's knowledge lives in its plugin: plugin-aws knows AWS, plugin-gh
//! knows git and GitHub. The engine, the SDK, the ABI, the config, the
//! builtins and the binary talk to registered components (a
//! `CredentialSource`, a `CredentialPresenter`, a material kind) and know
//! none of them by name. A branch on `aws`, a literal `AWS_CONFIG_FILE`, or a
//! vendor preset in a builtin plugin ties a generic crate to one vendor. No
//! other test fails on that, because every credential test runs with the vendor
//! plugins registered.
//!
//! What it scans: every line of [`GENERIC`], comments, doc comments, test
//! code and snapshots included, and its non-test code once more with the
//! lexer `plugin_agnostic_gate` uses, to pin each allowed mention. Six
//! checks:
//!
//!   - no identifier segment (`MaterialKind::Aws`, `own_netrc`, `AmazonS3`)
//!     and no word of a string literal (`"AWS_CONFIG_FILE"`, `"s3"`) is a
//!     word of [`WORDS`], and no code or literal contains a [`PHRASES`]
//!     entry, unless [`ALLOWED`] lists that word in that file with a reason;
//!   - every item the engine names under `plugincredential::` (the builtin
//!     auth plugin's internals) is on [`ALLOWED_IMPORTS`], each with its
//!     reason;
//!   - no function, parameter, presenter or source the auth plugin registers
//!     names a vendor ([`auth_surface_names_no_vendor`]), however the name is
//!     spelled in the source;
//!   - no line of a [`GENERIC`] crate (`.rs` and `.snap` files; the root
//!     package's `src/` only), its comments, test names, fixtures and
//!     snapshots included, names a vendor, not even as an example
//!     ([`generic_crates_name_no_vendor_anywhere`]). Only [`STANDARDS`] pass
//!     anywhere, and a word that [`ALLOWED`] permits in a file's code passes in
//!     that file's comments too;
//!   - no dependency table or `[features]` of a [`GENERIC`] crate's
//!     `Cargo.toml` names a vendor crate or feature
//!     ([`generic_crates_depend_on_no_vendor`]);
//!   - no description in the `.hephconfig` schema names a vendor, unless
//!     [`ALLOWED_SCHEMA`] lists it ([`config_schema_names_no_vendor`]).
//!
//! The only exemptions are the generic formats and standards (`netrc`,
//! `oidc`) and version control (`git`), each with its reason.
//!
//! Short words (`s3`, `az`, `r2`, `gh`, `sts`, `sso`, `oci`) are matched like
//! every word: as a whole identifier segment or a whole word of a literal,
//! never inside a longer one (`s3cr3t`, `gitignore`, `digital` pass).
//!
//! The generic kinds `env`, `file`, `exec` and `passthrough` are not in
//! [`WORDS`], because they are ordinary words all over the tree. `oidc` and
//! `netrc` are in it, although they are standards and not vendors. The engine
//! dispatches on no kind, so each occurrence outside the auth plugin and the
//! interface that carries them needs its reason.
//!
//! The scan is a directory walk and a small lexer, without a build, so that it
//! stays cheap. The surface check builds the auth plugin's tables in-process.

use super::plugin_agnostic_gate::{non_test_sources, scan};

/// The crates that know no vendor. `""` is the root package's `src/`.
const GENERIC: &[&str] = &[
    "crates/engine",
    "crates/core",
    "crates/model",
    "crates/plugin",
    "crates/host-api",
    "crates/plugin-sdk",
    "crates/plugin-abi",
    "crates/plugin-runtime",
    "crates/config",
    "crates/builtins",
    "crates/fetch",
    "crates/fetch-declare",
    "crates/cache-objstore",
    "",
];

/// Vendors, vendor products and the kinds named after them (compared in lower
/// case, as whole words or identifier segments).
const WORDS: &[&str] = &[
    // kinds and formats
    "oidc",
    "netrc",
    // AWS
    "aws",
    "amazon",
    "amazonaws",
    "s3",
    "ecr",
    "sts",
    "sso",
    // Cloudflare
    "cloudflare",
    "r2",
    // Google
    "gcp",
    "gcloud",
    "gcs",
    "google",
    "googleapis",
    "cloudsdk",
    // Azure
    "azure",
    "az",
    // containers
    "docker",
    "oci",
    "kubernetes",
    "k8s",
    "kubeconfig",
    "kubectl",
    // forges and CI
    "git",
    "github",
    "githubusercontent",
    "gh",
    "ghcr",
    "gitlab",
    "buildkite",
    "circleci",
    "jenkins",
    // secret stores
    "vault",
];

/// Vendor names that span several identifier segments (compared in lower case,
/// as substrings of code and literals).
const PHRASES: &[&str] = &["github_actions", "actions_id_token"];

/// `netrc` is a generic HTTP credential file format. The auth plugin renders it
/// and the driver interface mounts it.
const NETRC: &str = "netrc: generic format";
/// `git` the version control system: `${git:branch}`, the `.git` walk skip,
/// the codegen `.gitignore`.
const VCS: &str = "VCS, not a credential vendor";
const LOG_TARGET: &str = "a dependency's tracing target in the log filter, not a vendor dispatch";
/// OpenID Connect is a standard; `oidc` is the auth plugin's generic source.
const OIDC: &str = "OIDC: a standard, the auth plugin's generic source";

/// Mentions that stay, by file and word: `(file, word, mentions, reason)`.
///
/// `mentions` pins how many times the file names the word (each identifier
/// segment, each word of a literal, each phrase; see [`mentions`]), so one
/// reviewed mention does not exempt every later one in the file. A higher count
/// is a new mention that nobody reviewed, and a lower count is a stale pin. Both
/// fail and print the count found.
const ALLOWED: &[(&str, &str, usize, &str)] = &[
    // netrc: the auth plugin renders it, and the driver receives the merged file
    // and exports `NETRC`.
    ("crates/engine/src/engine/credential.rs", "netrc", 6, NETRC),
    (
        "crates/engine/src/engine/credential_presenter.rs",
        "netrc",
        3,
        NETRC,
    ),
    // One is in `HEPH_FILE_NAMES`, the names that heph's builtins had when the
    // plugin protocol became permanent. Nothing may be added to that list, so it
    // adds no further word here.
    ("crates/plugin/src/credential.rs", "netrc", 7, NETRC),
    ("crates/plugin/src/credential/kit.rs", "netrc", 12, NETRC),
    ("crates/plugin/src/credential/declare.rs", "netrc", 1, NETRC),
    ("crates/plugin/src/driver.rs", "netrc", 4, NETRC),
    // The schema has this field in a run's mount and in what a presenter
    // renders.
    ("crates/plugin-abi/src/convert/run.rs", "netrc", 8, NETRC),
    (
        "crates/plugin-abi/src/convert/credential/present.rs",
        "netrc",
        4,
        NETRC,
    ),
    // Two fields of the plugin protocol, which carry the same file.
    (
        "crates/plugin-abi/src/protocol/generated/pb.rs",
        "netrc",
        18,
        NETRC,
    ),
    (
        "crates/plugin-abi/src/protocol/generated/wire.rs",
        "netrc",
        18,
        NETRC,
    ),
    (
        "crates/plugin-abi/src/protocol/generated/codec.rs",
        "netrc",
        8,
        NETRC,
    ),
    (
        "crates/builtins/src/plugincredential/functions.rs",
        "netrc",
        15,
        NETRC,
    ),
    (
        "crates/builtins/src/plugincredential/present.rs",
        "netrc",
        41,
        NETRC,
    ),
    (
        "crates/builtins/src/plugincredential/presenters.rs",
        "netrc",
        43,
        NETRC,
    ),
    // git the version control system.
    ("crates/engine/src/engine/config.rs", "git", 7, VCS),
    ("crates/engine/src/engine/engine.rs", "git", 1, VCS),
    ("crates/config/src/config_yaml.rs", "git", 2, VCS),
    ("src/commands/tool/codegen/keep.rs", "git", 5, VCS),
    // `oci_client=error` in the default log filter: a third-party crate's
    // tracing target, quieted like `fuser` and `object_store`.
    ("src/log.rs", "oci", 2, LOG_TARGET),
    // The auth plugin's generic OIDC source.
    (
        "crates/builtins/src/plugincredential/functions.rs",
        "oidc",
        19,
        OIDC,
    ),
    (
        "crates/builtins/src/plugincredential/source.rs",
        "oidc",
        26,
        OIDC,
    ),
    (
        "crates/builtins/src/plugincredential/sources.rs",
        "oidc",
        18,
        OIDC,
    ),
];

const CLASSIFIES_NO_HOST: &str = "a cloud store's real host as the input: the test proves core \
     classifies no host, which means something only for a host object_store's URL parser \
     recognizes";

/// Test fixtures that keep a vendor's word, for the every-line check only:
/// `(file, word, mentions, reason)`, pinned like [`ALLOWED`] but counted over
/// the whole file. [`ALLOWED`]'s pins count code alone, where these words
/// do not appear, so they cannot live there.
const ALLOWED_FIXTURES: &[(&str, &str, usize, &str)] = &[
    (
        "crates/engine/src/engine/remote_cache_objstore.rs",
        "s3",
        1,
        CLASSIFIES_NO_HOST,
    ),
    (
        "crates/engine/src/engine/remote_cache_objstore.rs",
        "amazonaws",
        1,
        CLASSIFIES_NO_HOST,
    ),
    (
        "crates/engine/src/engine/remote_cache_objstore.rs",
        "googleapis",
        1,
        CLASSIFIES_NO_HOST,
    ),
];

/// What the engine may name under `hbuiltins::plugincredential::`.
const ALLOWED_IMPORTS: &[(&str, &str)] = &[
    (
        "Driver",
        "registering the builtin auth plugin (engine.rs); registration is the \
         engine's job",
    ),
    (
        "functions::definitions",
        "registering the builtin auth plugin",
    ),
    (
        "functions::credential_decl",
        "registering the builtin auth plugin",
    ),
    (
        "presenters::presenters",
        "registering the builtin auth plugin",
    ),
    ("sources::sources", "registering the builtin auth plugin"),
    (
        "DRIVER_NAME",
        "`auth.credential` is the one driver the engine resolves `credentials = [..]` \
         against; it names no kind",
    ),
    (
        "CredentialDef",
        "the parsed credential declaration (identity, ordered sources, presentation) \
         the engine walks; its kind- and presenter-specific parts are opaque config \
         the engine hands to the registered source and presenter",
    ),
    (
        "SourceDecl",
        "one source of a `CredentialDef`: the component name and its config, plus \
         the generic `when`/`login`/`runner`/`target` the engine runs",
    ),
    (
        "parse_declaration",
        "turns an `auth.credential` spec into its `CredentialDef`; the declaration \
         format is the auth plugin's, and a seam-neutral declaration type is a \
         later move (it would rewrite every walk in credential.rs)",
    ),
    (
        "Presentation",
        "the declaration's `present`, which the engine only turns into presenter \
         calls (`Presentation::calls`); each call names a registered presenter \
         and carries its config opaquely",
    ),
    (
        "presenters::shim_script",
        "the script the host writes for a presenter's declared helper shim; the \
         host owns the shim, the script's text is the auth plugin's",
    ),
    (
        "present::validate_file_name",
        "the presentation-file name rule the host applies to a producer target's \
         output groups, shared with the presenters so the two cannot disagree",
    ),
    (
        "source::check_when",
        "the parse-time check that a source's `when = \"ci:<name>\"` names a CI \
         detector a plugin registered; the engine hands it the registered ones",
    ),
    (
        "sources::parse_expiry",
        "a producer target's `expires_at` field, parsed by the same function the \
         auth sources use so a target and an exec source agree on the format",
    ),
];

/// An identifier's segments in lower case: split on `_`, on a lower-to-upper
/// case change (`own_netrc` → own, netrc; `AmazonS3` → amazon, s3), and
/// before the last capital of a leading acronym (`OIDCProvider` → oidc,
/// provider).
fn segments(ident: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in ident.split('_') {
        let mut cur = String::new();
        let mut prev_lower = false;
        let mut prev_upper = false;
        let mut chars = part.chars().peekable();
        while let Some(c) = chars.next() {
            let acronym_end = prev_upper && chars.peek().is_some_and(char::is_ascii_lowercase);
            if c.is_ascii_uppercase() && (prev_lower || acronym_end) && !cur.is_empty() {
                out.push(std::mem::take(&mut cur).to_ascii_lowercase());
            }
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            prev_upper = c.is_ascii_uppercase();
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur.to_ascii_lowercase());
        }
    }
    out
}

/// The vendor words `text` names: each run of identifier characters, split
/// into segments, then each phrase it contains.
fn named_words(text: &str) -> Vec<&'static str> {
    let mut hits = Vec::new();
    for ident in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        for seg in segments(ident) {
            if let Some(w) = WORDS.iter().find(|w| **w == seg)
                && !hits.contains(w)
            {
                hits.push(*w);
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    for p in PHRASES {
        if lower.contains(p) && !hits.contains(p) {
            hits.push(*p);
        }
    }
    hits
}

/// How many times `text` names `word`, a [`named_words`] hit: each identifier
/// segment that is it, or, for a [`PHRASES`] entry, each (non-overlapping)
/// place it occurs.
fn mentions(text: &str, word: &str) -> usize {
    if PHRASES.contains(&word) {
        return text.to_ascii_lowercase().matches(word).count();
    }
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .flat_map(segments)
        .filter(|seg| seg == word)
        .count()
}

/// Every [`ALLOWED`]-shaped pin whose count differs from `counted`, the
/// mentions found by `(file, word)`, as a message saying which way.
fn pin_mismatches(
    pins: &[(&str, &str, usize, &str)],
    counted: &std::collections::BTreeMap<(String, &str), usize>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (file, word, pinned, reason) in pins {
        if reason.trim().is_empty() {
            out.push(format!("`{word}` in {file} is allowed without a reason"));
        }
        let found = counted
            .get(&((*file).to_owned(), *word))
            .copied()
            .unwrap_or(0);
        if found == *pinned {
            continue;
        }
        out.push(if found == 0 {
            format!(
                "`{word}` in {file} is allowed but no longer named there — drop it from ALLOWED"
            )
        } else if found > *pinned {
            format!(
                "{file} names `{word}` {found} times, ALLOWED pins {pinned}: review the new \
                 mention, then pin {found}"
            )
        } else {
            format!(
                "{file} names `{word}` {found} times, ALLOWED pins {pinned}: the pin is stale, \
                 pin {found}"
            )
        });
    }
    out
}

/// Every item named under `plugincredential::` in `code`: a path's tail
/// (`presenters::shim_script`) or each member of a `{..}` group.
fn credential_imports(code: &str) -> Vec<String> {
    const ANCHOR: &str = "plugincredential::";
    let path_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == ':';
    let mut out = Vec::new();
    for (i, _) in code.match_indices(ANCHOR) {
        let rest = code.get(i + ANCHOR.len()..).unwrap_or_default();
        if let Some(group) = rest.strip_prefix('{') {
            let end = group.find('}').unwrap_or(group.len());
            for item in group.get(..end).unwrap_or_default().split(',') {
                let item: String = item.chars().filter(|c| !c.is_whitespace()).collect();
                if !item.is_empty() {
                    out.push(item);
                }
            }
        } else {
            let end = rest.find(|c| !path_char(c)).unwrap_or(rest.len());
            let path = rest.get(..end).unwrap_or_default().trim_end_matches(':');
            if !path.is_empty() {
                out.push(path.to_owned());
            }
        }
    }
    out
}

#[test]
fn generic_crates_name_no_vendor() {
    let found = non_test_sources(GENERIC);
    let mut offenders = Vec::new();
    let mut used_words = std::collections::BTreeMap::new();
    let mut used_imports = Vec::new();
    let mut scanned = 0;
    for (rel, file) in &found {
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        scanned += 1;
        let mut check = |n: usize, what: &str, text: &str| {
            let text = &*without_type_url(&rel_s, text);
            for w in named_words(text) {
                if ALLOWED.iter().any(|(f, a, ..)| *f == rel_s && *a == w) {
                    *used_words.entry((rel_s.clone(), w)).or_default() += mentions(text, w);
                    continue;
                }
                offenders.push(format!("{rel_s}:{n}: {what} names `{w}`: {text:?}"));
            }
        };
        for (n, code) in &file.code {
            check(*n, "code", code);
        }
        for (n, s) in &file.strings {
            check(*n, "literal", s);
        }
        if !rel_s.starts_with("crates/engine/") {
            continue;
        }
        // A `use` group spans lines: read the file's code as one text.
        let code = file
            .code
            .iter()
            .map(|(_, c)| c.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for item in credential_imports(&code) {
            if ALLOWED_IMPORTS.iter().any(|(a, _)| *a == item) {
                used_imports.push(item);
            } else {
                offenders.push(format!(
                    "{rel_s}: names `plugincredential::{item}`, an auth plugin internal"
                ));
            }
        }
    }
    assert!(
        scanned > 200,
        "scanned only {scanned} files — the crate layout changed and this gate \
         now covers almost nothing"
    );
    for krate in GENERIC {
        let src = if krate.is_empty() {
            "src/".to_owned()
        } else {
            format!("{krate}/src/")
        };
        assert!(
            found
                .iter()
                .any(|(rel, _)| rel.to_string_lossy().starts_with(&src)),
            "no source scanned under {src} — the crate moved and this gate no \
             longer covers it"
        );
    }
    assert!(
        offenders.is_empty(),
        "the generic crates must name no vendor (docs/CREDENTIALS.md). These \
         do:\n  {}\n\nA kind, a presenter and a source are registered \
         components: ask the registry, and let wording that needs a vendor's \
         vocabulary come from its plugin.",
        offenders.join("\n  ")
    );
    // An allowlist must not keep entries that the code no longer has, and must
    // not cover mentions that nobody reviewed.
    let pins = pin_mismatches(ALLOWED, &used_words);
    assert!(
        pins.is_empty(),
        "ALLOWED pins each allowed word's mentions per file:\n  {}",
        pins.join("\n  ")
    );
    for (item, _) in ALLOWED_IMPORTS {
        assert!(
            used_imports.iter().any(|i| i == item),
            "`plugincredential::{item}` is allowed but the engine no longer names \
             it — drop it from ALLOWED_IMPORTS"
        );
    }
}

/// The pin counts every mention in its own file. Two on one line count as two,
/// and a longer word or a comment counts as none. A pin that is too high or too
/// low by one fails, and the message says which.
#[test]
fn allowlist_pins_count_every_mention() {
    // Mentions of one word in one text.
    assert_eq!(mentions("netrc_path(netrc)", "netrc"), 2);
    assert_eq!(mentions("own_netrc NetrcFile NETRC", "netrc"), 3);
    assert_eq!(mentions("netrcs subnetrc", "netrc"), 0);
    assert_eq!(mentions("", "netrc"), 0);
    assert_eq!(mentions("gitignore .git git2 Git", "git"), 2);
    // A phrase is counted where it occurs, beside its words' own segments.
    let ci = "GITHUB_ACTIONS github_actions_x";
    assert_eq!(mentions(ci, "github_actions"), 2);
    assert_eq!(mentions(ci, "github"), 2);
    assert_eq!(
        mentions("ACTIONS_ID_TOKENACTIONS_ID_TOKEN", "actions_id_token"),
        2
    );

    // What the gate adds up for a file: code and literals, never comments.
    let s = scan(
        "fn f() { let netrc = own_netrc(); } // netrc netrc\n\
         const N: &str = \"netrc, then netrc\";\n/* netrc */\n",
    );
    let total: usize = s
        .code
        .iter()
        .chain(&s.strings)
        .map(|(_, t)| mentions(t, "netrc"))
        .sum();
    assert_eq!(total, 4);

    let file = "crates/x/src/lib.rs";
    let counted = std::collections::BTreeMap::from([
        ((file.to_owned(), "netrc"), 4),
        (("crates/y/src/lib.rs".to_owned(), "git"), 1),
    ]);
    let check = |pins: &[(&str, &str, usize, &str)]| pin_mismatches(pins, &counted);
    assert!(check(&[(file, "netrc", 4, NETRC)]).is_empty());
    // A new mention beside a reviewed one.
    let more = check(&[(file, "netrc", 3, NETRC)]);
    assert_eq!(more.len(), 1, "{more:?}");
    assert!(
        more[0].contains("4 times, ALLOWED pins 3: review the new mention"),
        "{more:?}"
    );
    // A mention gone.
    let fewer = check(&[(file, "netrc", 5, NETRC)]);
    assert!(
        fewer[0].contains("4 times, ALLOWED pins 5: the pin is stale"),
        "{fewer:?}"
    );
    // Every mention gone, and a word another file names.
    let gone = check(&[(file, "git", 1, VCS)]);
    assert!(gone[0].contains("no longer named there"), "{gone:?}");
    let blank = check(&[(file, "netrc", 4, " ")]);
    assert!(blank[0].contains("without a reason"), "{blank:?}");
}

/// Surface items of the auth plugin that may name a word, each with its
/// reason: `(item, word, reason)`, the item spelled as the check prints it.
const ALLOWED_SURFACE: &[(&str, &str, &str)] = &[
    ("function `netrc`", "netrc", NETRC),
    ("presenter `netrc`", "netrc", NETRC),
    ("function `oidc`", "oidc", OIDC),
    ("source `oidc`", "oidc", OIDC),
];

/// What the auth plugin registers, by name: its functions and their
/// parameters, its presenters and the material kinds they define, its
/// sources. The source text can build a name in any way (a constant, a
/// `format!`), so this reads the registered tables.
#[test]
fn auth_surface_names_no_vendor() {
    use hbuiltins::plugincredential::{functions, presenters, sources};

    let mut items = Vec::new();
    for f in functions::definitions(hplugin::function::FunctionSlot::new()) {
        let sig = &f.signature;
        for p in sig.positional.iter().chain(&sig.named).chain(&sig.variadic) {
            items.push(format!("parameter `{}` of `{}`", p.name, f.name));
        }
        items.push(format!("function `{}`", f.name));
    }
    for p in presenters::presenters() {
        for k in p.declaration().kinds {
            items.push(format!("kind `{}` of presenter `{}`", k.name, p.name()));
        }
        items.push(format!("presenter `{}`", p.name()));
    }
    for s in sources::sources() {
        items.push(format!("source `{}`", s.name()));
    }
    assert!(items.len() > 20, "read only {} items", items.len());

    let mut offenders = Vec::new();
    let mut used = Vec::new();
    for item in &items {
        // The name alone: the item's last backquoted part is its owner, the
        // first its own name.
        let name = item.split('`').nth(1).unwrap_or_default();
        for w in named_words(name) {
            if ALLOWED_SURFACE.iter().any(|(i, a, _)| i == item && *a == w) {
                used.push((item.as_str(), w));
            } else {
                offenders.push(format!("{item} names `{w}`"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the auth plugin must register nothing named after a vendor: a \
         vendor's function, presenter or kind is its plugin's. These do:\n  {}",
        offenders.join("\n  ")
    );
    for (item, word, reason) in ALLOWED_SURFACE {
        assert!(
            !reason.trim().is_empty(),
            "`{word}` in {item} is allowed without a reason"
        );
        assert!(
            used.iter().any(|(i, w)| i == item && w == word),
            "`{word}` in {item} is allowed but the auth plugin no longer \
             registers it — drop it from ALLOWED_SURFACE"
        );
    }
}

/// The words any line of a [`GENERIC`] crate may name, comments and tests
/// included: the standards the auth plugin implements and version control.
/// Its code and literals are still pinned by [`ALLOWED`].
const STANDARDS: &[&str] = &["oidc", "netrc", "git"];

/// Every file of [`GENERIC`] whose every line is read: a crate's `.rs`
/// sources wherever they are (`src/`, `tests/`, `benches/`, `build.rs`) and
/// its `.snap` snapshots; for the root package, its `src/` alone.
fn generic_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs" || e == "snap") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    for krate in GENERIC {
        let dir = if krate.is_empty() {
            root.join("src")
        } else {
            root.join(krate)
        };
        walk(&dir, &mut files);
    }
    files.sort();
    files
}

/// The generated code of the plugin protocol and of the toy protocol. Only in
/// these folders does [`TYPE_URL`] pass. Protobuf's own format puts that text in
/// front of every message's name (`Any.type_url`), and `buffa` writes it for
/// each message. It does not mean that heph knows a vendor.
const GENERATED: [&str; 2] = [
    "crates/plugin-abi/src/protocol/generated/",
    "crates/plugin-abi/tests/toy/generated/",
];
const TYPE_URL: &str = "type.googleapis.com/";

/// `text` of the file `rel`, without [`TYPE_URL`] if the file is in [`GENERATED`].
fn without_type_url<'a>(rel: &str, text: &'a str) -> std::borrow::Cow<'a, str> {
    if text.contains(TYPE_URL) && GENERATED.iter().any(|dir| rel.starts_with(dir)) {
        text.replace(TYPE_URL, "").into()
    } else {
        text.into()
    }
}

/// `line` without the host of its links, if it is a comment. A comment may link
/// to the PR or the upstream bug that shows a problem, and that link names where
/// the code is hosted. It does not mean that heph knows a vendor.
fn without_link_host(line: &str) -> std::borrow::Cow<'_, str> {
    if line.trim_start().starts_with("//") {
        line.replace("https://github.com/", "").into()
    } else {
        line.into()
    }
}

/// Every line of `text` that names a word outside [`STANDARDS`] and the
/// words [`ALLOWED`] and [`ALLOWED_FIXTURES`] list for `rel`, as
/// `rel:line: names `word`: line`. In [`GENERATED`], [`TYPE_URL`] is not read,
/// and in a comment the host of a link is not ([`without_link_host`]).
fn lines_naming_a_vendor(rel: &str, text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        for w in named_words(&without_type_url(rel, &without_link_host(line))) {
            let allowed = STANDARDS.contains(&w)
                || ALLOWED
                    .iter()
                    .chain(ALLOWED_FIXTURES)
                    .any(|(f, a, ..)| *f == rel && *a == w);
            if !allowed {
                out.push(format!("{rel}:{}: names `{w}`: {}", i + 1, line.trim()));
            }
        }
    }
    out
}

/// A vendor is a plugin that registers a source, a presenter or a backend with
/// the generic crates. The comments, doc comments, tests and snapshots of those
/// crates say "a CI provider", "a cloud CLI" or `fixture.registry` and name no
/// vendor. A word that [`ALLOWED`] permits in a file's code may also be in its
/// comments, and a fixture that [`ALLOWED_FIXTURES`] pins may stay.
#[test]
fn generic_crates_name_no_vendor_anywhere() {
    let root = super::execrunner_gate::repo_root();
    let files = generic_files(&root);
    assert!(
        files.len() > 300,
        "found only {} files in the generic crates — the layout changed and \
         this check no longer covers them",
        files.len()
    );
    let mut offenders = Vec::new();
    let mut fixture_words = std::collections::BTreeMap::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(path).expect("read source");
        offenders.extend(lines_naming_a_vendor(&rel, &text));
        for (_, w, ..) in ALLOWED_FIXTURES.iter().filter(|(f, ..)| *f == rel) {
            fixture_words.insert((rel.clone(), *w), mentions(&text, w));
        }
    }
    assert!(
        offenders.is_empty(),
        "the generic crates name no vendor, not even in a comment or a test \
         fixture: a vendor is a plugin that registers with them. These do:\n  {}",
        offenders.join("\n  ")
    );
    let pins = pin_mismatches(ALLOWED_FIXTURES, &fixture_words);
    assert!(
        pins.is_empty(),
        "ALLOWED_FIXTURES pins each allowed word's mentions per file:\n  {}",
        pins.join("\n  ")
    );
}

/// The every-line reader: a comment, a test and a literal all count; the
/// standards pass anywhere; an [`ALLOWED`] word passes in its own file only.
#[test]
fn every_line_check_reads_comments_and_honours_allowances() {
    let text = "// an aws example\nfn t() { let netrc = \"oidc git\"; }\n\
                #[test] fn gcp_fixture() {}\n// oci_client=error\n";
    let got = lines_naming_a_vendor("crates/x/src/lib.rs", text);
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(
        got[0].starts_with("crates/x/src/lib.rs:1: names `aws`"),
        "{got:?}"
    );
    assert!(
        got[1].starts_with("crates/x/src/lib.rs:3: names `gcp`"),
        "{got:?}"
    );
    assert!(
        got[2].starts_with("crates/x/src/lib.rs:4: names `oci`"),
        "{got:?}"
    );
    // `src/log.rs` may name `oci` in its code, so in its comments too.
    assert!(lines_naming_a_vendor("src/log.rs", "// oci_client=error\n").is_empty());
    // A link passes in a comment only, and no other mention passes with it.
    let link = "https://github.com/hephbuild/heph/pull/180";
    let named = |line: &str| lines_naming_a_vendor("crates/x/src/lib.rs", line).len();
    assert_eq!(named(&format!("    /// It hangs: {link}\n")), 0);
    assert_eq!(named(&format!("// github hangs: {link}\n")), 1);
    assert_eq!(named(&format!("let a = \"{link}\";\n")), 1);
    // Protobuf's type URL passes only in the protocols' generated code, and no
    // other mention passes with it.
    let url = "const TYPE_URL: &str = \"type.googleapis.com/heph.toy.Addr\";\n";
    let host = "// storage.googleapis.com\n";
    for dir in GENERATED {
        let generated = format!("{dir}pb.rs");
        assert!(lines_naming_a_vendor(&generated, url).is_empty());
        assert_eq!(lines_naming_a_vendor(&generated, host).len(), 1);
    }
    assert_eq!(
        lines_naming_a_vendor("crates/plugin-abi/tests/toy.rs", url).len(),
        1
    );
}

/// Whether a `Cargo.toml` table header (without its brackets) is one of the
/// package's own dependency tables or its `[features]`: `dependencies`,
/// `dev-dependencies`, `build-dependencies`, their `target.'cfg(..)'.` forms
/// and their `.<name>` sub-tables. The root's `[workspace.dependencies]` is
/// the workspace's table, not the root package's.
fn dependency_table(header: &str) -> bool {
    if header == "features" {
        return true;
    }
    if header.starts_with("workspace") {
        return false;
    }
    // A `target.'cfg(..)'` key may hold dots: drop its quoted part first.
    let unquoted: String = header.split('\'').step_by(2).collect();
    unquoted.split('.').any(|seg| {
        matches!(
            seg,
            "dependencies" | "dev-dependencies" | "build-dependencies"
        )
    })
}

/// `line` without its `#` comment (a `#` inside a string stays).
fn strip_toml_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, '#') => return line.get(..i).unwrap_or(line),
            _ => {}
        }
    }
    line
}

/// Each line of `manifest` inside a dependency table or `[features]` that
/// names a vendor word, as `(line, table, word)`. Every key and value counts:
/// a dependency's name, its `package`, its `path`, the features it turns on,
/// a feature's name and what it enables (`object_store/aws`).
fn vendor_dependency_lines(manifest: &str) -> (usize, Vec<(usize, String, &'static str)>) {
    let mut table = String::new();
    let mut lines_read = 0;
    let mut hits = Vec::new();
    for (n, raw) in manifest.lines().enumerate() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(h) = line.strip_prefix('[') {
            table = h.trim_matches(|c| c == '[' || c == ']').trim().to_owned();
            continue;
        }
        if !dependency_table(&table) {
            continue;
        }
        lines_read += 1;
        for w in named_words(line) {
            hits.push((n + 1, table.clone(), w));
        }
    }
    (lines_read, hits)
}

/// A generic crate's own dependencies and features name no vendor
/// crate or feature: no `plugin-aws`, no `aws-sdk-*`, `google-cloud-*` or
/// `azure_*`, no `object_store/aws`. A generic crate that links a vendor's
/// code knows that vendor, whatever its source text says. Its tests count
/// too (`[dev-dependencies]`): a generic crate's tests run on a fixture
/// component, and a vendor's behaviour is tested in its plugin or in
/// `crates/e2e`, which is not generic.
#[test]
fn generic_crates_depend_on_no_vendor() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut offenders = Vec::new();
    for krate in GENERIC {
        let path = root.join(krate).join("Cargo.toml");
        let manifest = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        let (read, hits) = vendor_dependency_lines(&manifest);
        assert!(
            read > 0,
            "no dependency or feature line read in {} — the manifest moved or \
             this parser no longer finds its tables",
            path.display()
        );
        let shown = if krate.is_empty() { "." } else { krate };
        for (n, table, w) in hits {
            offenders.push(format!("{shown}/Cargo.toml:{n}: [{table}] names `{w}`"));
        }
    }
    assert!(
        offenders.is_empty(),
        "the generic crates must depend on no vendor crate or feature. These \
         do:\n  {}\n\nA vendor's dependency belongs to its plugin crate; a \
         generic crate's test uses a fixture, and a vendor's behaviour is \
         tested in its plugin or in crates/e2e.",
        offenders.join("\n  ")
    );
}

/// Every `description` in a JSON Schema, with where it is.
fn schema_descriptions(v: &serde_json::Value, at: &str, out: &mut Vec<(String, String)>) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, child) in map {
                let here = format!("{at}/{k}");
                if k == "description"
                    && let serde_json::Value::String(text) = child
                {
                    out.push((here, text.clone()));
                } else {
                    schema_descriptions(child, &here, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                schema_descriptions(child, &format!("{at}/{i}"), out);
            }
        }
        _ => {}
    }
}

/// The `.hephconfig` schema that `heph tool config-schema` prints, which editors
/// use for completion, names no vendor in its text. It describes a key that a
/// vendor's plugin reads (`endpoint`, `region`) by its purpose. The plugin's own
/// page says how its backend uses the key.
#[test]
fn config_schema_names_no_vendor() {
    let schema = heph::engine::config_yaml::config_json_schema();
    let mut descriptions = Vec::new();
    schema_descriptions(&schema, "#", &mut descriptions);
    assert!(
        descriptions.len() > 20,
        "read only {} descriptions — the schema's shape changed",
        descriptions.len()
    );
    let mut offenders = Vec::new();
    let mut used = Vec::new();
    for (at, text) in &descriptions {
        for w in named_words(text) {
            if ALLOWED_SCHEMA.iter().any(|(p, a, _)| p == at && *a == w) {
                used.push((at.as_str(), w));
            } else {
                offenders.push(format!("{at} names `{w}`: {text:?}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the config schema must name no vendor. These descriptions do:\n  {}",
        offenders.join("\n  ")
    );
    for (at, word, reason) in ALLOWED_SCHEMA {
        assert!(
            !reason.trim().is_empty(),
            "`{word}` at {at} is allowed without a reason"
        );
        assert!(
            used.iter().any(|(p, w)| p == at && w == word),
            "`{word}` at {at} is allowed but the schema no longer names it \
             there — drop it from ALLOWED_SCHEMA"
        );
    }
}

/// Schema descriptions that may name a word, by where they are in the
/// schema: `(pointer, word, reason)`.
const ALLOWED_SCHEMA: &[(&str, &str, &str)] = &[
    // The `.git` directory every walk skips.
    ("#/$defs/FsConfig/properties/skip/description", "git", VCS),
    // `${git:branch}`, the scratch lineage.
    (
        "#/$defs/ScratchConfig/properties/scope/description",
        "git",
        VCS,
    ),
];

#[test]
fn vendor_words_and_imports_are_found() {
    assert_eq!(named_words("MaterialKind::Aws"), ["aws"]);
    assert_eq!(named_words("let own_netrc = x;"), ["netrc"]);
    assert_eq!(named_words("AWS_CONFIG_FILE"), ["aws"]);
    assert_eq!(named_words("exec(oidc) then git"), ["oidc", "git"]);
    assert_eq!(named_words("PresenterGcp k8s"), ["gcp", "k8s"]);
    assert_eq!(named_words("AmazonS3"), ["amazon", "s3"]);
    // A leading acronym is its own segment.
    assert_eq!(named_words("AWSRegion"), ["aws"]);
    assert_eq!(named_words("S3Client"), ["s3"]);
    assert_eq!(named_words("OIDCProvider"), ["oidc"]);
    assert_eq!(named_words("NewGCPToken"), ["gcp"]);
    assert_eq!(named_words("s3.amazonaws.com"), ["s3", "amazonaws"]);
    assert_eq!(named_words("\"az\" r2 gh.git"), ["az", "r2", "gh", "git"]);
    assert_eq!(
        named_words("GHA_OIDC_URL ACTIONS_ID_TOKEN_REQUEST_URL"),
        ["oidc", "actions_id_token"]
    );
    // Longer words that merely contain one are not it.
    assert!(named_words("gitignore digital awsome s3cr3t lazy ghost").is_empty());
    assert!(named_words("env file exec").is_empty());

    // The manifest reader: every dependency table and `[features]`, a
    // multi-line feature list, a `target.'cfg(..)'` table, an inline table's
    // `package`; never a comment, the workspace's table or `[package]`.
    let manifest = "[package]\nname = \"gcp-free\"\n\
         [workspace.dependencies]\naws-config = \"1\"\n\
         [dependencies]\n# plugin-aws would be wrong here\nanyhow = \"1\"\n\
         store = { package = \"object_store\", features = [\"azure\"] }\n\
         [target.'cfg(target_os = \"macos\")'.dev-dependencies]\nhplugin-gh = { path = \"../plugin-gh\" }\n\
         [features]\ncloud = [\n  \"store/aws\",\n]\n\
         [lints]\ns3 = 1\n";
    let (read, hits) = vendor_dependency_lines(manifest);
    assert_eq!(read, 6, "{hits:?}");
    let got: Vec<(usize, &str, &str)> = hits.iter().map(|(n, t, w)| (*n, t.as_str(), *w)).collect();
    assert_eq!(
        got,
        [
            (8, "dependencies", "azure"),
            (
                10,
                "target.'cfg(target_os = \"macos\")'.dev-dependencies",
                "gh"
            ),
            (13, "features", "aws"),
        ]
    );

    let s = scan(
        "use hbuiltins::plugincredential::{\n    CredentialDef, Presentation,\n    \
         presenters::shim_script,\n};\nfn f() { \
         hbuiltins::plugincredential::present::validate_file_name(x); }\n",
    );
    let code = s
        .code
        .iter()
        .map(|(_, c)| c.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        credential_imports(&code),
        [
            "CredentialDef",
            "Presentation",
            "presenters::shim_script",
            "present::validate_file_name"
        ]
    );
}
