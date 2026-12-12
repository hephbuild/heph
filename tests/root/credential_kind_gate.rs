//! D1 of the credential plugins, structurally: the engine names no credential
//! kind, dialect or vendor.
//!
//! The engine talks to a `CredentialSource` and a `CredentialPresenter`,
//! whichever plugin registered them. A branch on `aws`, a literal
//! `AWS_CONFIG_FILE`, or an import of the auth plugin's dialect enum is the
//! engine growing knowledge of one vendor again, and nothing else in the tree
//! would notice: every credential test runs the builtin auth plugin, so the
//! coupling always holds there.
//!
//! What it scans: the non-test code of `crates/engine/src`, with the lexer
//! `plugin_agnostic_gate` uses (comments may use a vendor as an example; test
//! code may name one as a fixture). Two checks:
//!
//!   - no identifier segment (`Dialect::Aws`, `own_netrc`) and no word of a
//!     string literal (`"AWS_CONFIG_FILE"`, `"exec(aws)"`) is a kind, dialect
//!     or vendor in [`WORDS`];
//!   - every item the engine names under `plugincredential::` (the builtin
//!     auth plugin's internals) is on [`ALLOWED_IMPORTS`], each with its
//!     reason.
//!
//! The generic kinds `env`, `file`, `exec` and `passthrough` are not in
//! [`WORDS`]: they are ordinary words all over the engine (an output artifact
//! is passed through, a target execs), and the engine dispatches on no kind at
//! all now (a source is a registered component). The vendor-specific ones are.
//!
//! Cheap on purpose: a directory walk and a small lexer, no build.

use super::plugin_agnostic_gate::{non_test_sources, scan};

/// The crate D1 holds.
const ENGINE: &[&str] = &["crates/engine"];

/// Files outside this gate for now, each with the stage that brings it in.
const NOT_YET: &[(&str, &str)] = &[
    (
        "crates/engine/src/engine/remote_cache",
        "remote cache backends leave core in stage 5 (D16), which extends this \
         gate to remote_cache*.rs",
    ),
    (
        "crates/engine/src/engine/resource_pool",
        "`docker` is a resource pool's example name there, not a credential",
    ),
];

/// Kinds, dialects and vendors (compared in lower case, as whole words or
/// identifier segments).
const WORDS: &[&str] = &[
    "oidc",
    "aws",
    "gcp",
    "gcloud",
    "azure",
    "netrc",
    "docker",
    "git",
    "github",
    "kubernetes",
    "k8s",
    "kubeconfig",
];

/// Vendor namespaces that span identifier segments, so [`WORDS`] cannot
/// match them (`actions_id_token` is three ordinary words): GitHub Actions'
/// OIDC provider name, its token endpoint's variables, and GitHub's raw
/// content host. Compared as lower-case substrings. Since stage 4 they are
/// the `gh` plugin's (D7, I16).
const PHRASES: &[&str] = &["github_actions", "actions_id_token", "githubusercontent"];

/// The phrases of [`PHRASES`] `text` contains.
fn named_phrases(text: &str) -> Vec<&'static str> {
    let lower = text.to_ascii_lowercase();
    PHRASES
        .iter()
        .copied()
        .filter(|p| lower.contains(p))
        .collect()
}

/// The builtin `auth` plugin's code: generic sources and the credential
/// vocabulary, naming no vendor's endpoint or environment (I16).
const AUTH_PLUGIN: &str = "crates/builtins/src/plugincredential";

/// Phrases that stay in the auth plugin, by file, each with its reason.
const AUTH_ALLOWED: &[(&str, &str, &str)] = &[
    (
        "crates/builtins/src/plugincredential/source.rs",
        "github_actions",
        "`detected_ci_provider`'s marker table: the `when = \"ci:<provider>\"` \
         vocabulary (five CIs), which `when = \"ci\"` needs inside Actions; a CI \
         name, not a credential endpoint",
    ),
    (
        "crates/builtins/src/plugincredential/functions.rs",
        "github_actions",
        "D7: `heph.auth.oidc(\"github_actions\")` is a legacy name the function \
         maps onto `heph.gh.actions_id_token`, through the function registry",
    ),
    (
        "crates/builtins/src/plugincredential/functions.rs",
        "actions_id_token",
        "D7: the name of the `gh` function the legacy `oidc` provider calls",
    ),
];

/// Occurrences that stay, by file and word, each with its reason.
const ALLOWED_WORDS: &[(&str, &str, &str)] = &[
    (
        "crates/engine/src/engine/credential.rs",
        "netrc",
        "the merged per-consumer netrc path is a field of hplugin's `PresentOutput` \
         and `CredentialMount` (the driver-facing mount, which an exec driver \
         exports as `NETRC`); the engine only carries it from one to the other",
    ),
    (
        "crates/engine/src/engine/credential_presenter.rs",
        "netrc",
        "the same field, filled from the presenter's rendered `netrc_file` \
         (hplugin's `Rendered`), which the host writes like any other file",
    ),
    (
        "crates/engine/src/engine/config.rs",
        "git",
        "`${git:branch}` in `.hephconfig`: the version control system, not the \
         git credential presenter",
    ),
    (
        "crates/engine/src/engine/engine.rs",
        "git",
        "the package walk skips `.git`: the version control system",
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
         the engine walks; its kind- and dialect-specific parts are opaque config \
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
        "presenters::check_presentation_clashes",
        "two credentials on one consumer claiming one per-consumer document entry \
         (a netrc machine, a merged profile); the rule is the auth plugin's, the \
         engine only asks it. A presenter hook would make it the presenter's",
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
        "sources::parse_expiry",
        "a producer target's `expires_at` field, parsed by the same function the \
         auth sources use so a target and an exec source agree on the format",
    ),
];

/// An identifier's segments in lower case: split on `_` and on a lower-to-upper
/// case change (`own_netrc` → own, netrc; `DialectAws` → dialect, aws).
fn segments(ident: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in ident.split('_') {
        let mut cur = String::new();
        let mut prev_lower = false;
        for c in part.chars() {
            if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
                out.push(std::mem::take(&mut cur).to_ascii_lowercase());
            }
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur.to_ascii_lowercase());
        }
    }
    out
}

/// The kind or vendor words `text` names: each run of identifier characters,
/// split into segments.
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
    hits
}

/// Every item named under `plugincredential::` in `code`: a path's tail
/// (`presenters::check_presentation_clashes`) or each member of a `{..}` group.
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
fn engine_names_no_credential_kind() {
    let found = non_test_sources(ENGINE);
    let mut offenders = Vec::new();
    let mut used_words = Vec::new();
    let mut used_imports = Vec::new();
    let mut scanned = 0;
    for (rel, file) in &found {
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        if NOT_YET.iter().any(|(p, _)| rel_s.starts_with(p)) {
            continue;
        }
        scanned += 1;
        let mut check = |n: usize, what: &str, text: &str| {
            for w in named_words(text) {
                if ALLOWED_WORDS.iter().any(|(f, a, _)| *f == rel_s && *a == w) {
                    used_words.push((rel_s.clone(), w));
                    continue;
                }
                offenders.push(format!("{rel_s}:{n}: {what} names `{w}`: {text:?}"));
            }
            for p in named_phrases(text) {
                offenders.push(format!("{rel_s}:{n}: {what} names `{p}`: {text:?}"));
            }
        };
        for (n, code) in &file.code {
            check(*n, "code", code);
        }
        for (n, s) in &file.strings {
            check(*n, "literal", s);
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
        scanned > 50,
        "scanned only {scanned} files — the crate layout changed and this gate \
         now covers almost nothing"
    );
    assert!(
        offenders.is_empty(),
        "the engine must name no credential kind, dialect or vendor (D1, \
         docs/CREDENTIALS.md). These do:\n  {}\n\nA kind is a registered \
         `CredentialSource`, a dialect a registered `CredentialPresenter`: \
         ask the component, and let wording that needs a vendor's vocabulary \
         come from its plugin. A comment may use one as an example.",
        offenders.join("\n  ")
    );
    // The allowlists must not rot into lists of things that merely used to
    // be there.
    for (file, word, _) in ALLOWED_WORDS {
        assert!(
            used_words.iter().any(|(f, w)| f == file && w == word),
            "`{word}` in {file} is allowed but no longer named there — drop it \
             from ALLOWED_WORDS"
        );
    }
    for (item, _) in ALLOWED_IMPORTS {
        assert!(
            used_imports.iter().any(|i| i == item),
            "`plugincredential::{item}` is allowed but the engine no longer names \
             it — drop it from ALLOWED_IMPORTS"
        );
    }
}

/// I16: the builtin `auth` plugin names no vendor source's namespace. GitHub
/// Actions' minting is `heph.gh.actions_id_token`, an `http` source the `gh`
/// plugin declares; auth only maps the legacy `oidc` name onto it (D7).
#[test]
fn auth_plugin_names_no_vendor_source_namespace() {
    let found = non_test_sources(&["crates/builtins"]);
    let mut offenders = Vec::new();
    let mut used = Vec::new();
    let mut scanned = 0;
    for (rel, file) in &found {
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        if !rel_s.starts_with(AUTH_PLUGIN) {
            continue;
        }
        scanned += 1;
        let texts = file
            .code
            .iter()
            .map(|(n, c)| (n, "code", c))
            .chain(file.strings.iter().map(|(n, s)| (n, "literal", s)));
        for (n, what, text) in texts {
            for p in named_phrases(text) {
                if AUTH_ALLOWED.iter().any(|(f, a, _)| *f == rel_s && *a == p) {
                    used.push((rel_s.clone(), p));
                    continue;
                }
                offenders.push(format!("{rel_s}:{n}: {what} names `{p}`: {text:?}"));
            }
        }
    }
    assert!(
        scanned > 5,
        "scanned only {scanned} files under {AUTH_PLUGIN} — the layout changed"
    );
    assert!(
        offenders.is_empty(),
        "the auth plugin must name no vendor endpoint or environment (I16, \
         docs/CREDENTIALS.md): a vendor's source is a function of its plugin over \
         the generic `http`/`exec`/`env` sources. These do:\n  {}",
        offenders.join("\n  ")
    );
    for (file, phrase, _) in AUTH_ALLOWED {
        assert!(
            used.iter().any(|(f, p)| f == file && p == phrase),
            "`{phrase}` in {file} is allowed but no longer named there — drop it \
             from AUTH_ALLOWED"
        );
    }
}

/// The matching itself: what it must find, and what it must leave alone.
#[test]
fn credential_kind_words_and_imports_are_found() {
    assert_eq!(
        named_phrases("ACTIONS_ID_TOKEN_REQUEST_URL"),
        ["actions_id_token"]
    );
    assert_eq!(named_phrases("ci:github_actions"), ["github_actions"]);
    assert_eq!(
        named_phrases("https://raw.githubusercontent.com/x"),
        ["githubusercontent"]
    );
    assert!(named_phrases("github actions id token").is_empty());
    assert_eq!(named_words("Dialect::Aws"), ["aws"]);
    assert_eq!(named_words("let own_netrc = x;"), ["netrc"]);
    assert_eq!(named_words("AWS_CONFIG_FILE"), ["aws"]);
    assert_eq!(named_words("exec(oidc) then git"), ["oidc", "git"]);
    assert_eq!(named_words("DialectGcp k8s"), ["gcp", "k8s"]);
    // Longer words that merely contain one are not it.
    assert!(named_words("gitignore digital awsome").is_empty());
    assert!(named_words("env file exec").is_empty());

    let s = scan(
        "use hbuiltins::plugincredential::{\n    CredentialDef, Dialect,\n    \
         presenters::check_presentation_clashes,\n};\nfn f() { \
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
            "Dialect",
            "presenters::check_presentation_clashes",
            "present::validate_file_name"
        ]
    );
}
