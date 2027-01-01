//! Guards that a new field never breaks a plugin author's code.
//!
//! An author who takes a newer `plugin_sdk` should not have to edit anything.
//! So each public type that they can name through `plugin_sdk` must be able to
//! grow. Three things can't grow:
//!
//! - a struct that another crate can build with a literal,
//! - an enum that another crate can match without a `_` arm,
//! - a variant with fields that another crate can build or match in full.
//!
//! This test reads the sources from `plugin_sdk`'s root, follows every `pub use`
//! into heph's other crates, and fails on such a type.
//!
//! heph's own crates are not authors. Wherever heph handles the type, someone must
//! look at a new field, and the compiler points there only while the type is
//! exhaustive. So heph's crates turn on the feature `in-tree`, which removes
//! `non_exhaustive`. `plugin_sdk` never does (`the_sdk_is_what_an_author_sees`).
//!
//! What it doesn't see: a function whose signature changes, and a type that a
//! public field has but that `plugin_sdk` doesn't name.

use super::execrunner_gate::repo_root;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use syn::{
    Attribute, Fields, GenericArgument, Item, PathArguments, TraitItem, Type, TypeParamBound,
    UseTree, Visibility,
};

/// The `cfg_attr` content of a type that is exhaustive only in heph's own tree.
const IN_TREE: &str = r#"not(feature="in-tree"),non_exhaustive"#;

/// The types that can't grow, each with why it never has to.
const CLOSED: &[(&str, &str)] = &[
    (
        "hcore::process::Disposition",
        "POSIX: a signal is ignored or it isn't",
    ),
    (
        "hcore::process::Exit",
        "POSIX: a process ends with a code or by a signal",
    ),
    ("hplugin::error::CancelledError", "a marker, with no fields"),
    ("hplugin::error::FailureArtifacts", "a wrapper of one list"),
    ("hplugin::error::FailureWriteBack", "a wrapper of one list"),
];

/// What `plugin_sdk` re-exports of other projects, each because a trait that
/// authors implement has it in a signature, or needs it on its `impl`. The
/// `plugin_abi::link` names are there for the author of a relay, behind the
/// feature `unstable-relay`. Those may change.
const THIRD_PARTY: &[&str] = &[
    "anyhow",
    "async_trait::async_trait",
    "futures::future::BoxFuture",
    "plugin_abi::link::Cancel",
    "plugin_abi::link::Failure",
    "plugin_abi::link::Message",
    "plugin_abi::link::Object",
    "plugin_abi::link::Outcome",
    "plugin_abi::link::Payload",
    "plugin_abi::link::Peer",
    "plugin_abi::link::Ref",
    "plugin_abi::link::Refs",
    "plugin_abi::link::Refusal",
    "plugin_abi::link::Remote",
    "plugin_abi::link::ReplyFuture",
    "plugin_abi::link::Request",
    "plugin_abi::link::Start",
    "plugin_abi::link::Started",
    "serde_json",
];

/// The types in an author's signatures that `plugin_sdk` doesn't name, each with
/// why.
const UNNAMED: &[(&str, &str)] = &[
    (
        "hcore::events::BuildEvent",
        "it can't grow yet, so only heph's own plugins have a hook",
    ),
    (
        "hexecrunner::registry::Network",
        "the protocol has no op for it yet, so heph asks only its own runners",
    ),
    (
        "hplugin::driver::NetworkCheck",
        "the protocol has no op for it yet, so heph asks only its own drivers for a check",
    ),
    (
        "hplugin::driver::NetworkCheckRequest",
        "the protocol has no op for it yet, so heph asks only its own drivers for a check",
    ),
    (
        "hplugin::provider::SourceIndex",
        "heph asks only its own providers for one",
    ),
];

/// What an author has to write for each trait. A method that is not listed here
/// needs a body of its own, or every `impl` breaks.
const REQUIRED: &[(&str, &[&str])] = &[
    (
        "hcore::hasync::cancellable::Cancellable",
        &["is_cancelled", "timed_out", "cancelled", "clone_arc"],
    ),
    (
        "hdriver_support::driver_managed::ManagedDriver",
        &["config", "schema", "parse", "apply_transitive", "run"],
    ),
    ("hexecrunner::registry::ExecRunner", &["name", "prepare"]),
    ("hexecrunner::registry::HostRoute", &["route_to_client"]),
    (
        "host_api::adapter::Adapter",
        &["info", "check_requires", "start"],
    ),
    (
        "host_api::relay::Relay",
        &["info", "check_requires", "open"],
    ),
    ("hplugin::cache_backend::BackendContext", &["material"]),
    (
        "hplugin::cache_backend::CacheBackend",
        &[
            "get_to_file",
            "put_from_file",
            "read_small",
            "write_small",
            "exists",
            "list_names",
        ],
    ),
    (
        "hplugin::cache_backend::CacheBackendFactory",
        &["name", "declaration", "open"],
    ),
    (
        "hplugin::credential::CredentialPresenter",
        &["name", "declaration", "present"],
    ),
    (
        "hplugin::credential::sign_in::LoginContext",
        &["run_interactive", "choose"],
    ),
    (
        "hplugin::credential::sign_in::SignIn",
        &["decl", "login", "status"],
    ),
    (
        "hplugin::credential::source::CredentialSource",
        &["name", "yields", "probe", "acquire"],
    ),
    ("hplugin::credential::source::EnvLookup", &["get"]),
    (
        "hplugin::credential::source::SourceContext",
        &["root", "env_lookup", "kinds", "resolves", "run_command"],
    ),
    ("hplugin::function::FunctionCaller", &["call"]),
    ("hplugin::function::PluginFn", &["call"]),
    ("hplugin::hook::Hook", &["name", "on_event", "on_close"]),
    (
        "hplugin::provider::Provider",
        &["config", "list", "list_packages", "get", "probe"],
    ),
    ("hplugin::provider::ProviderExecutor", &["result", "query"]),
];

/// heph's crates, by the names that they have in each other's code. `plugin_abi`
/// isn't one: an author sees none of it.
const CRATES: &[(&str, &str)] = &[
    ("hattach", "crates/attach"),
    ("hconfig", "crates/config"),
    ("hcore", "crates/core"),
    ("hdriver_support", "crates/driver-support"),
    ("hexecrunner", "crates/execrunner"),
    ("hmodel", "crates/model"),
    ("host_api", "crates/host-api"),
    ("hplugin", "crates/plugin"),
    ("hproc", "crates/proc"),
    ("plugin_sdk", "crates/plugin-sdk"),
];

/// A module's name in full, its crate first.
type ModPath = Vec<String>;

#[derive(Default)]
struct Module {
    file: PathBuf,
    /// Its public types and traits.
    items: Vec<Item>,
    /// Its public modules.
    mods: Vec<String>,
    /// Where each `use` comes from, what it's called here (`*` for a glob), and
    /// whether it is public.
    uses: Vec<(ModPath, String, bool)>,
}

type Modules = BTreeMap<ModPath, Module>;

fn text(attr: &Attribute) -> String {
    match &attr.meta {
        syn::Meta::Path(path) => path.segments.iter().map(|s| s.ident.to_string()).collect(),
        syn::Meta::List(list) => list.tokens.to_string().replace(' ', ""),
        syn::Meta::NameValue(_) => String::new(),
    }
}

/// Only in heph's tests, or for `export!` alone.
fn hidden(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let text = text(attr);
        let is = |name| attr.path().is_ident(name);
        (is("cfg") && text.contains("test")) || (is("doc") && text == "hidden")
    })
}

fn can_grow(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let is = |name| attr.path().is_ident(name);
        is("non_exhaustive") || (is("cfg_attr") && text(attr) == IN_TREE)
    })
}

fn public(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn flatten(tree: &UseTree, mut at: ModPath, out: &mut Vec<(ModPath, String)>) {
    match tree {
        UseTree::Path(path) => {
            at.push(path.ident.to_string());
            flatten(&path.tree, at, out);
        }
        UseTree::Name(name) if name.ident == "self" => {
            let last = at.last().cloned().unwrap_or_default();
            out.push((at, last));
        }
        UseTree::Name(name) => {
            at.push(name.ident.to_string());
            out.push((at, name.ident.to_string()));
        }
        UseTree::Rename(name) => {
            at.push(name.ident.to_string());
            out.push((at, name.rename.to_string()));
        }
        UseTree::Glob(_) => out.push((at, "*".to_owned())),
        UseTree::Group(group) => {
            for tree in &group.items {
                flatten(tree, at.clone(), out);
            }
        }
    }
}

/// `path` as it's written in the module `here`, in full.
fn absolute(here: &ModPath, path: ModPath) -> ModPath {
    let mut at = here.clone();
    let mut rest = path.into_iter().peekable();
    match rest.peek().map(String::as_str) {
        Some("crate") => {
            rest.next();
            at.truncate(1);
        }
        Some("self") => {
            rest.next();
        }
        Some(name) if CRATES.iter().any(|(alias, _)| *alias == name) => at.clear(),
        _ => {}
    }
    while rest.next_if(|name| name == "super").is_some() {
        at.pop();
    }
    at.extend(rest);
    at
}

/// Reads the module `at`, whose items are `items` and whose child modules' files
/// are in `dir`.
fn read(at: ModPath, file: &Path, dir: &Path, items: Vec<Item>, modules: &mut Modules) {
    let mut module = Module {
        file: file.to_owned(),
        ..Module::default()
    };
    for item in items {
        match item {
            Item::Mod(child) if !hidden(&child.attrs) => {
                let name = child.ident.to_string();
                let mut path = at.clone();
                path.push(name.clone());
                if public(&child.vis) {
                    module.mods.push(name.clone());
                }
                let dir = dir.join(&name);
                if let Some((_, items)) = child.content {
                    read(path, file, &dir, items, modules);
                } else {
                    read_file(
                        path,
                        &[dir.with_extension("rs"), dir.join("mod.rs")],
                        &dir,
                        modules,
                    );
                }
            }
            Item::Use(item) if !hidden(&item.attrs) => {
                let mut flat = Vec::new();
                flatten(&item.tree, Vec::new(), &mut flat);
                for (path, name) in flat {
                    module
                        .uses
                        .push((absolute(&at, path), name, public(&item.vis)));
                }
            }
            Item::Struct(syn::ItemStruct {
                ref vis, ref attrs, ..
            })
            | Item::Enum(syn::ItemEnum {
                ref vis, ref attrs, ..
            })
            | Item::Union(syn::ItemUnion {
                ref vis, ref attrs, ..
            })
            | Item::Trait(syn::ItemTrait {
                ref vis, ref attrs, ..
            }) if public(vis) && !hidden(attrs) => {
                module.items.push(item);
            }
            _ => {}
        }
    }
    modules.insert(at, module);
}

fn read_file(at: ModPath, places: &[PathBuf], dir: &Path, modules: &mut Modules) {
    let file = places
        .iter()
        .find(|place| place.is_file())
        .unwrap_or_else(|| panic!("no file for the module {}: {places:?}", at.join("::")));
    let source = std::fs::read_to_string(file).expect("read a module");
    let parsed = syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    read(at, file, dir, parsed.items, modules);
}

fn all_modules() -> Modules {
    let root = repo_root();
    let mut modules = Modules::new();
    for (alias, dir) in CRATES {
        let src = root.join(dir).join("src");
        read_file(
            vec![(*alias).to_owned()],
            &[src.join("lib.rs")],
            &src,
            &mut modules,
        );
    }
    modules
}

fn name_of(item: &Item) -> String {
    match item {
        Item::Struct(item) => item.ident.to_string(),
        Item::Enum(item) => item.ident.to_string(),
        Item::Union(item) => item.ident.to_string(),
        Item::Trait(item) => item.ident.to_string(),
        _ => String::new(),
    }
}

/// The types and traits that a crate reaches from one module, by the names that
/// they were declared with.
#[derive(Default)]
struct Surface<'a> {
    seen: BTreeSet<ModPath>,
    items: BTreeMap<ModPath, (&'a Path, &'a Item)>,
}

impl<'a> Surface<'a> {
    /// All that is public in the module `at`.
    fn module(&mut self, modules: &'a Modules, at: &ModPath) {
        let Some(module) = modules.get(at) else {
            return;
        };
        if !self.seen.insert(at.clone()) {
            return;
        }
        for item in &module.items {
            self.item(at, module, item);
        }
        for name in &module.mods {
            self.module(
                modules,
                &[at.as_slice(), std::slice::from_ref(name)].concat(),
            );
        }
        for (path, name, _) in module.uses.iter().filter(|(_, _, public)| *public) {
            if name == "*" {
                self.module(modules, path);
            } else {
                self.name(modules, path);
            }
        }
    }

    /// What `path` names: a module, a type, or what a `use` there brings in.
    fn name(&mut self, modules: &'a Modules, path: &ModPath) {
        if modules.contains_key(path) {
            return self.module(modules, path);
        }
        let Some((name, at)) = path.split_last() else {
            return;
        };
        let Some(module) = modules.get(at) else {
            return;
        };
        if let Some(item) = module.items.iter().find(|item| name_of(item) == *name) {
            self.item(&at.to_vec(), module, item);
        }
        for (from, as_name, _) in &module.uses {
            if as_name == name && from != path {
                self.name(modules, from);
            }
        }
    }

    fn item(&mut self, at: &ModPath, module: &'a Module, item: &'a Item) {
        let path = [at.as_slice(), &[name_of(item)]].concat();
        self.items.insert(path, (&module.file, item));
    }
}

fn surface(modules: &Modules) -> Surface<'_> {
    let mut surface = Surface::default();
    surface.module(modules, &vec!["plugin_sdk".to_owned()]);
    surface
}

/// Why a new field or variant of `item` breaks an author's code.
fn stuck(item: &Item) -> Option<String> {
    let why = match item {
        Item::Struct(item) if can_grow(&item.attrs) => None,
        Item::Struct(item) => {
            // A private field does what the attribute does.
            let open = match &item.fields {
                Fields::Named(fields) => fields.named.iter().all(|f| public(&f.vis)),
                Fields::Unnamed(fields) => fields.unnamed.iter().all(|f| public(&f.vis)),
                Fields::Unit => true,
            };
            open.then_some("another crate can build it with a literal")
        }
        // The enum's own attribute is about new variants, not about a variant's
        // fields. A variant of one unnamed field grows in that field's type.
        Item::Enum(item) if can_grow(&item.attrs) => {
            let full: Vec<String> = item
                .variants
                .iter()
                .filter(|variant| match &variant.fields {
                    Fields::Named(_) => !can_grow(&variant.attrs),
                    Fields::Unnamed(fields) => {
                        fields.unnamed.len() > 1 && !can_grow(&variant.attrs)
                    }
                    Fields::Unit => false,
                })
                .map(|variant| format!("`{}`", variant.ident))
                .collect();
            return (!full.is_empty()).then(|| {
                let full = full.join(", ");
                format!("another crate can build and match {full} with just these fields")
            });
        }
        Item::Enum(_) => Some("another crate can match it without a `_` arm"),
        Item::Union(_) => Some("it is a union"),
        _ => None,
    };
    why.map(str::to_owned)
}

#[test]
fn every_type_that_an_author_sees_can_grow() {
    let modules = all_modules();
    let surface = surface(&modules);
    let mut offenders = Vec::new();
    let mut unused: BTreeSet<&str> = CLOSED.iter().map(|(name, _)| *name).collect();
    for (path, (file, item)) in &surface.items {
        let Some(why) = stuck(item) else { continue };
        let path = path.join("::");
        if !unused.remove(path.as_str()) {
            offenders.push(format!("{} `{path}`: {why}", file.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "a new field or variant of these {} breaks plugin authors' code:\n  {}\n\n\
         Give the type, or the variant that has fields, \
         `#[cfg_attr(not(feature = \"in-tree\"), non_exhaustive)]`, and a struct or such a \
         variant that authors build a constructor for what it can't do without and a `with_…` for \
         the rest. If it can never grow, add it to `CLOSED` with the reason.",
        offenders.len(),
        offenders.join("\n  ")
    );
    assert!(unused.is_empty(), "in `CLOSED`, but not stuck: {unused:?}");
}

/// The lines of `manifest` that an author's build reads: its `[dependencies]`,
/// including those of one platform. With `dev`, also the `[dev-dependencies]`.
fn dependency_lines(manifest: &str, dev: bool) -> impl Iterator<Item = &str> {
    let mut here = false;
    manifest.lines().filter(move |line| {
        if line.starts_with('[') {
            here = line.contains("dependencies") && (dev || !line.contains("dev-dependencies"));
        }
        here && !line.trim_start().starts_with('#')
    })
}

/// No crate that an author or their tests build turns `in-tree` on.
/// `plugin-testkit` does turn it on, so `plugin-example` must not depend on it.
/// `plugin_sdk` lists its public names one by one.
#[test]
fn the_sdk_is_what_an_author_sees() {
    let author = repo_root()
        .join("crates/plugin-example")
        .canonicalize()
        .expect("the author's crate");
    let mut left = vec![author.clone()];
    let mut seen = BTreeSet::new();
    while let Some(dir) = left.pop() {
        let dir = dir.canonicalize().expect("a crate's directory");
        if !seen.insert(dir.clone()) {
            continue;
        }
        let file = dir.join("Cargo.toml");
        let manifest = std::fs::read_to_string(&file).expect("read a manifest");
        for line in dependency_lines(&manifest, dir == author) {
            assert!(
                !line.contains("in-tree"),
                "{}: `{line}` makes every type exhaustive for plugin authors",
                file.display()
            );
            if let Some((_, path)) = line.split_once("path = \"") {
                let path = path.split('"').next().unwrap_or_default();
                left.push(dir.join(path));
            }
        }
    }
    for (_, dir) in CRATES {
        let dir = repo_root().join(dir).canonicalize().expect("a crate");
        assert!(seen.contains(&dir), "no author builds {}", dir.display());
    }

    let modules = all_modules();
    for (at, module) in modules.iter().filter(|(at, _)| at[0] == "plugin_sdk") {
        let globs = module
            .uses
            .iter()
            .filter(|(_, name, public)| *public && name == "*");
        assert_eq!(
            globs.count(),
            0,
            "a glob in {} exposes unseen names",
            at.join("::")
        );
    }
    let loose = loose_names(&modules);
    assert!(
        loose.is_empty(),
        "each new name in one of these would be the SDK's for good, unseen: {loose:?}. Name what an \
         author needs of a module one by one, as `plugin_sdk` does for the rest. A name of another \
         project belongs here only if a trait that authors implement has it in a signature: then add \
         it to `THIRD_PARTY`."
    );
}

/// What `plugin_sdk` makes public that isn't one name of heph's: a whole module
/// of another crate, and what comes from other people's crates.
fn loose_names(modules: &Modules) -> Vec<String> {
    let ours = "plugin_sdk";
    let mut loose = Vec::new();
    for (at, module) in modules.iter().filter(|(at, _)| at[0] == ours) {
        for (path, _, _) in module.uses.iter().filter(|(_, _, public)| *public) {
            // A path that starts with none of heph's crates is read as one from here.
            let outside = path.strip_prefix(at.as_slice()).filter(|_| {
                let child = path.get(..=at.len());
                child.is_some_and(|child| !modules.contains_key(child))
            });
            let name = outside.unwrap_or(path).join("::");
            let whole_module = path[0] != ours && modules.contains_key(path);
            if whole_module || (outside.is_some() && !THIRD_PARTY.contains(&name.as_str())) {
                loose.push(name);
            }
        }
    }
    loose
}

#[test]
fn whole_modules_and_other_peoples_names_are_seen() {
    let of = |source: &str| {
        let mut modules = all_modules();
        let at = vec!["plugin_sdk".to_owned()];
        let items = syn::parse_file(source).expect("parse").items;
        read(
            at,
            Path::new("lib.rs"),
            Path::new("src"),
            items,
            &mut modules,
        );
        loose_names(&modules)
    };
    assert_eq!(of("pub use hplugin::hook;"), ["hplugin::hook"]);
    assert_eq!(
        of("pub mod driver { pub use hplugin::driver::{Timeout, targetdef}; }"),
        ["hplugin::driver::targetdef"]
    );
    assert_eq!(of("pub use {anyhow, tokio};"), ["tokio"]);
    assert_eq!(
        of("pub mod run { pub use tokio::sync::mpsc::Sender; }"),
        ["tokio::sync::mpsc::Sender"]
    );
    assert_eq!(of("pub use hplugin::hook::Hook; use tokio::sync;"), [""; 0]);
    assert_eq!(of("pub use serve::Plugin;"), [""; 0]);
    assert_eq!(of("pub mod own { pub use super::serve::It; }"), [""; 0]);
}

/// The paths of the types that `ty` is written with.
fn paths_in(ty: &Type, out: &mut Vec<ModPath>) {
    let mut path = |path: &syn::Path| {
        out.push(path.segments.iter().map(|s| s.ident.to_string()).collect());
        for segment in &path.segments {
            if let PathArguments::AngleBracketed(args) = &segment.arguments {
                for arg in &args.args {
                    match arg {
                        GenericArgument::Type(ty) => paths_in(ty, out),
                        GenericArgument::AssocType(item) => paths_in(&item.ty, out),
                        _ => {}
                    }
                }
            }
        }
    };
    let bounds = match ty {
        Type::Path(ty) => return path(&ty.path),
        Type::Reference(ty) => return paths_in(&ty.elem, out),
        Type::Slice(ty) => return paths_in(&ty.elem, out),
        Type::Array(ty) => return paths_in(&ty.elem, out),
        Type::Paren(ty) => return paths_in(&ty.elem, out),
        Type::Tuple(ty) => return ty.elems.iter().for_each(|ty| paths_in(ty, out)),
        Type::TraitObject(ty) => &ty.bounds,
        Type::ImplTrait(ty) => &ty.bounds,
        _ => return,
    };
    for bound in bounds {
        if let TypeParamBound::Trait(bound) = bound {
            path(&bound.path);
        }
    }
}

/// An author can write the signature of each method: `plugin_sdk` names the
/// types in it.
#[test]
fn the_sdk_names_what_an_authors_signatures_name() {
    let modules = all_modules();
    let surface = surface(&modules);
    let mut missing = BTreeSet::new();
    for (path, (_, item)) in &surface.items {
        let Item::Trait(item) = item else { continue };
        let at = path[..path.len() - 1].to_vec();
        let mut types = Vec::new();
        for item in &item.items {
            let TraitItem::Fn(f) = item else { continue };
            for input in &f.sig.inputs {
                if let syn::FnArg::Typed(arg) = input {
                    paths_in(&arg.ty, &mut types);
                }
            }
            if let syn::ReturnType::Type(_, ty) = &f.sig.output {
                paths_in(ty, &mut types);
            }
        }
        for mut ty in types {
            let used = modules[&at].uses.iter().find(|(_, name, _)| *name == ty[0]);
            if let Some((from, _, _)) = used {
                ty.splice(..1, from.iter().cloned());
            }
            let mut found = Surface::default();
            found.name(&modules, &absolute(&at, ty));
            for name in found.items.into_keys() {
                if !surface.items.contains_key(&name) {
                    missing.insert(name.join("::"));
                }
            }
        }
    }
    let known: BTreeSet<String> = UNNAMED.iter().map(|(name, _)| (*name).to_owned()).collect();
    assert_eq!(
        missing, known,
        "an author can't write a method whose signature has a type that `plugin_sdk` doesn't name: \
         name it there, or say in `UNNAMED` why no author needs it."
    );
}

#[test]
fn a_new_method_of_an_authors_trait_has_a_body() {
    let modules = all_modules();
    let surface = surface(&modules);
    let mut found = Vec::new();
    for (path, (_, item)) in &surface.items {
        let Item::Trait(item) = item else { continue };
        let required = item.items.iter().filter_map(|item| match item {
            TraitItem::Fn(f) if f.default.is_none() => Some(f.sig.ident.to_string()),
            TraitItem::Type(t) if t.default.is_none() => Some(t.ident.to_string()),
            TraitItem::Const(c) if c.default.is_none() => Some(c.ident.to_string()),
            _ => None,
        });
        found.push((path.join("::"), required.collect::<Vec<_>>()));
    }
    let listed: Vec<(String, Vec<String>)> = REQUIRED
        .iter()
        .map(|(name, items)| {
            let items = items.iter().map(|item| (*item).to_owned());
            ((*name).to_owned(), items.collect())
        })
        .collect();
    assert_eq!(
        found, listed,
        "a trait that authors implement asks for something else than it did: \
         a new method needs a body of its own. `REQUIRED` changes only for a new trait."
    );
}
