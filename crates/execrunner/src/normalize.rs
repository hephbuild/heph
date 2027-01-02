//! The rule that removes from an environment what differs per machine, user or
//! folder, and hashes what is left.
//!
//! One side records the hashes of an environment. Another side opens the same
//! environment later and compares. Both must apply the same rule, so it is here
//! once, under a version number.
//!
//! A hash covers exactly the environment that [`Normalizer::normalize`]
//! returns, without the kept names. Give targets that environment and not the
//! original one. Otherwise a target sees values that no hash covers.

use crate::machine::certs::{hex, sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

/// The version of the rule in this module, and a part of [`EnvHashes::whole`].
///
/// The rule never changes under one number. Two builds that disagree under the
/// same number refuse a correct environment, or share a result between two
/// different ones. A change to what is dropped, stripped, replaced or hashed
/// takes a new number.
///
/// A plugin has its own copy of this module, and a plugin that was built once
/// loads forever. So:
///
/// - heph keeps every version that it shipped, and applies the one of the
///   recorded hashes.
/// - A plugin records with a new version only if heph has the protocol feature
///   that came with it. An older heph refuses a version that it does not know.
pub const RULE_VERSION: u32 = 1;

/// Variables that differ per user or machine by nature.
///
/// `__CF_USER_TEXT_ENCODING` holds the user's id and language. macOS adds it to
/// a process by itself, so only some ways to read an environment show it.
/// `SHELL` is the user's login shell.
const DROPPED_NAMES: &[&str] = &["__CF_USER_TEXT_ENCODING", "SHELL"];

/// Folders that are the same on every machine, so a value that names one stays.
///
/// `/private/tmp` is what `/tmp` resolves to on macOS.
const COMMON_FOLDERS: &[&str] = &["/", "/nix", "/tmp", "/private/tmp"];

/// The start of a compiler flag whose value differs per folder. The compiler
/// uses it only to generate symbol names.
const SEED_FLAG: &[u8] = b"-frandom-seed=";

/// The start of a placeholder in a script.
const PLACEHOLDER: &[u8] = b"<<folder:";
const PLACEHOLDER_END: &[u8] = b">>";

/// A folder that belongs to one machine, user or checkout.
#[derive(Debug, Clone)]
pub struct Folder {
    /// What [`Normalizer::normalize_script`] writes for the folder. Two folders
    /// with one label look the same in a normalized script. Use only letters,
    /// digits, `-` and `_`.
    pub label: &'static str,
    /// The path as the environment writes it. A link is resolved as well, but a
    /// link that leads to this path is not found.
    pub path: PathBuf,
}

/// What the caller of the rule decides.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Names to drop, in addition to those that the rule always drops.
    pub drop: BTreeSet<OsString>,
    /// Names that stay with their exact value, whatever the rest of the rule
    /// says. No hash covers them, so the caller must record the names itself.
    pub keep: BTreeSet<OsString>,
    /// Names that stay with their exact value too, but the hashes cover that
    /// value. `keep` wins for a name in both.
    pub exact: BTreeSet<OsString>,
    /// A variable that names one of these is dropped. Empty and relative paths
    /// are ignored, and so are `/`, `/nix` and `/tmp`.
    pub folders: Vec<Folder>,
}

/// Why a variable is not in the normalized environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Its name is on a list.
    Name,
    /// Its value names one of the folders.
    Folder,
}

/// What [`Normalizer::normalize`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normalized {
    pub env: BTreeMap<OsString, OsString>,
    pub dropped: BTreeMap<OsString, DropReason>,
    /// The entries that `PATH` lost, in their order. `PATH` is in `dropped` only
    /// when no entry is left.
    pub dropped_path_entries: Vec<OsString>,
    pub hashes: EnvHashes,
}

/// One hash for each variable of a normalized environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvHashes {
    /// The [`RULE_VERSION`] that made the hashes.
    pub version: u32,
    /// Each hash covers the name and the value.
    pub vars: BTreeMap<OsString, String>,
}

/// How an opened environment differs from the recorded one. The names are
/// sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Difference {
    /// Only in the opened environment.
    pub extra: Vec<OsString>,
    /// Only in the recorded environment.
    pub missing: Vec<OsString>,
    /// In both, with different values.
    pub changed: Vec<OsString>,
}

impl Difference {
    pub fn is_empty(&self) -> bool {
        self.extra.is_empty() && self.missing.is_empty() && self.changed.is_empty()
    }
}

impl EnvHashes {
    fn of<'a>(vars: impl Iterator<Item = (&'a OsString, &'a OsString)>) -> Self {
        Self {
            version: RULE_VERSION,
            vars: vars
                .map(|(name, value)| {
                    let mut bytes = Vec::new();
                    put(&mut bytes, name.as_bytes());
                    put(&mut bytes, value.as_bytes());
                    (name.clone(), hex(&sha256(&bytes)))
                })
                .collect(),
        }
    }

    /// The hash of the whole environment and of the rule's version.
    pub fn whole(&self) -> String {
        let mut bytes = self.version.to_le_bytes().to_vec();
        for (name, hash) in &self.vars {
            put(&mut bytes, name.as_bytes());
            put(&mut bytes, hash.as_bytes());
        }
        hex(&sha256(&bytes))
    }

    /// Compare these recorded hashes with those of an environment opened now.
    ///
    /// Hashes from two versions of the rule cannot be compared, so that is an
    /// error and not a difference.
    pub fn compare(&self, opened: &Self) -> anyhow::Result<Difference> {
        anyhow::ensure!(
            self.version == opened.version,
            "the environment was recorded with version {} of the normalization rule, but opened \
             with version {}",
            self.version,
            opened.version,
        );
        let mut difference = Difference::default();
        for (name, hash) in &self.vars {
            match opened.vars.get(name) {
                None => difference.missing.push(name.clone()),
                Some(now) if now != hash => difference.changed.push(name.clone()),
                Some(_) => {}
            }
        }
        difference.extra = opened
            .vars
            .keys()
            .filter(|name| !self.vars.contains_key(*name))
            .cloned()
            .collect();
        Ok(difference)
    }
}

/// Append `field` after its length, so that two lists of fields never give the
/// same bytes.
fn put(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(&(field.len() as u64).to_le_bytes());
    out.extend_from_slice(field);
}

/// One way to write a folder.
#[derive(Debug, Clone)]
struct Form {
    path: Vec<u8>,
    label: &'static str,
}

/// The rule for one set of folders and names.
#[derive(Debug, Clone)]
pub struct Normalizer {
    drop: BTreeSet<OsString>,
    keep: BTreeSet<OsString>,
    exact: BTreeSet<OsString>,
    /// Longest first, so that a folder inside another one wins.
    forms: Vec<Form>,
}

impl Normalizer {
    /// Resolve the links of the folders. Only this reads the disk, and it
    /// blocks.
    pub fn new(config: Config) -> Self {
        let mut drop = config.drop;
        drop.extend(DROPPED_NAMES.iter().map(OsString::from));

        let mut forms: Vec<Form> = Vec::new();
        for folder in &config.folders {
            for path in forms_of(&folder.path) {
                if !forms.iter().any(|form| form.path == path) {
                    forms.push(Form {
                        path,
                        label: folder.label,
                    });
                }
            }
        }
        forms.sort_by_key(|form| std::cmp::Reverse(form.path.len()));

        Self {
            drop,
            keep: config.keep,
            exact: config.exact,
            forms,
        }
    }

    /// Apply the rule to an environment. The last value of a repeated name
    /// counts.
    pub fn normalize(&self, env: impl IntoIterator<Item = (OsString, OsString)>) -> Normalized {
        // Repeats go first. Otherwise a value that the environment replaced
        // comes back when the rule drops the last one.
        let given: BTreeMap<OsString, OsString> = env.into_iter().collect();

        let mut env = BTreeMap::new();
        let mut dropped = BTreeMap::new();
        let mut dropped_path_entries = Vec::new();
        for (name, value) in given {
            if self.keep.contains(&name) || self.exact.contains(&name) {
                env.insert(name, value);
                continue;
            }
            if self.drop.contains(&name) {
                dropped.insert(name, DropReason::Name);
                continue;
            }
            let value = strip_seed(value);
            let value = if name == "PATH" {
                self.normalize_path(value, &mut dropped_path_entries)
            } else {
                (!self.names_a_folder(value.as_bytes())).then_some(value)
            };
            match value {
                Some(value) => _ = env.insert(name, value),
                None => _ = dropped.insert(name, DropReason::Folder),
            }
        }

        let hashes = EnvHashes::of(env.iter().filter(|(name, _)| !self.keep.contains(*name)));
        Normalized {
            env,
            dropped,
            dropped_path_entries,
            hashes,
        }
    }

    /// Replace each folder in the text of a script with a placeholder.
    ///
    /// Text that already looks like a placeholder is escaped. Without that, a
    /// script that names a folder and one that spells out its placeholder give
    /// the same text.
    pub fn normalize_script(&self, script: &OsStr) -> OsString {
        let script = script.as_bytes();
        let mut out = Vec::with_capacity(script.len());
        let mut at = 0;
        while let Some(rest) = script.get(at..)
            && let Some(first) = rest.first()
        {
            if let Some(form) = self.folder_at(script, at) {
                out.extend_from_slice(PLACEHOLDER);
                out.extend_from_slice(form.label.as_bytes());
                out.extend_from_slice(PLACEHOLDER_END);
                at += form.path.len();
            } else if rest.starts_with(PLACEHOLDER) {
                out.extend_from_slice(PLACEHOLDER);
                out.extend_from_slice(PLACEHOLDER);
                at += PLACEHOLDER.len();
            } else {
                out.push(*first);
                at += 1;
            }
        }
        OsString::from_vec(out)
    }

    /// Remove the entries of `PATH` that name a folder. `None` when that leaves
    /// no entry.
    ///
    /// A `PATH` that loses nothing stays as it is, also when it is empty: a
    /// program treats an empty `PATH` and an unset one differently.
    fn normalize_path(&self, path: OsString, dropped: &mut Vec<OsString>) -> Option<OsString> {
        let (out, kept): (Vec<&[u8]>, Vec<&[u8]>) = path
            .as_bytes()
            .split(|b| *b == b':')
            .partition(|entry| self.names_a_folder(entry));
        if out.is_empty() {
            return Some(path);
        }
        dropped.extend(out.into_iter().map(|e| OsStr::from_bytes(e).to_owned()));
        // An empty entry means the current folder. Alone it is not a `PATH` that
        // anybody asked for.
        kept.iter()
            .any(|entry| !entry.is_empty())
            .then(|| OsString::from_vec(kept.join(&b':')))
    }

    fn names_a_folder(&self, value: &[u8]) -> bool {
        (0..value.len()).any(|at| self.folder_at(value, at).is_some())
    }

    /// The longest folder whose path starts at `at` and covers whole components.
    fn folder_at(&self, text: &[u8], at: usize) -> Option<&Form> {
        let (before, rest) = text.split_at_checked(at)?;
        if rest.first() != Some(&b'/') {
            return None;
        }
        self.forms
            .iter()
            .find(|form| {
                rest.strip_prefix(form.path.as_slice())
                    .is_some_and(|after| !after.first().is_some_and(is_name_byte))
            })
            .filter(|_| can_start_a_path(before))
    }
}

/// Whether an absolute path can start after `before`.
///
/// `/srv/home/al` and `srv/home/al` do not name `/home/al`. But
/// `-I/home/al`, `KEY=/home/al` and `file:///home/al` do.
fn can_start_a_path(before: &[u8]) -> bool {
    let end = before
        .iter()
        .rposition(|b| *b != b'/')
        .map_or(0, |last| last + 1);
    let before = before.get(..end).unwrap_or_default();
    let word = before
        .iter()
        .rposition(|b| !is_name_byte(b))
        .map_or(0, |last| last + 1);
    let Some((before, word)) = before.split_at_checked(word) else {
        return false;
    };
    word.is_empty() || (word.starts_with(b"-") && !before.ends_with(b"/"))
}

/// Whether a byte beside a path belongs to the name of a file.
///
/// A name can hold any byte except `/` and NUL. But a value also has bytes
/// between its paths, such as `:`, `=`, `,`, quotes and spaces. Those end a
/// path here, so that `/home/al:/x` names `/home/al`.
fn is_name_byte(b: &u8) -> bool {
    b.is_ascii_alphanumeric() || !b.is_ascii() || b"-_.+~%".contains(b)
}

/// Remove the per-folder compiler seed from a value.
///
/// A value that has the flag is also split on whitespace and joined with single
/// spaces. A value without it does not change.
fn strip_seed(value: OsString) -> OsString {
    let bytes = value.as_bytes();
    if !bytes.windows(SEED_FLAG.len()).any(|w| w == SEED_FLAG) {
        return value;
    }
    let words: Vec<&[u8]> = bytes
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty() && !word.starts_with(SEED_FLAG))
        .collect();
    OsString::from_vec(words.join(&b' '))
}

/// The ways to write a folder: as given, without repeated slashes, and with its
/// links resolved.
fn forms_of(path: &Path) -> Vec<Vec<u8>> {
    let is_common = |path: &Path| COMMON_FOLDERS.iter().any(|c| path == Path::new(c));
    // This also ignores what a common folder resolves to.
    if !path.is_absolute() || is_common(path) {
        return Vec::new();
    }
    let clean = |path: &Path| path.components().collect::<PathBuf>();
    let mut given = path.as_os_str().as_bytes();
    while let Some(shorter) = given.strip_suffix(b"/") {
        given = shorter;
    }
    [
        Some(PathBuf::from(OsStr::from_bytes(given))),
        Some(clean(path)),
        resolve(path).map(|path| clean(&path)),
    ]
    .into_iter()
    .flatten()
    .filter(|path| !is_common(path))
    .map(|path| path.into_os_string().into_vec())
    .collect()
}

/// Resolve the links in a path. The last part of the path may not exist yet.
fn resolve(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|existing| {
        let rest = path.strip_prefix(existing).ok()?;
        Some(existing.canonicalize().ok()?.join(rest))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    fn env(vars: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        vars.iter().map(|(k, v)| (os(k), os(v))).collect()
    }

    /// A rule for folders that need not exist.
    fn rule(folders: &[(&'static str, &str)]) -> Normalizer {
        Normalizer::new(Config {
            folders: folders
                .iter()
                .map(|(label, path)| Folder {
                    label,
                    path: PathBuf::from(path),
                })
                .collect(),
            ..Config::default()
        })
    }

    fn whole(rule: &Normalizer, vars: &[(&str, &str)]) -> String {
        rule.normalize(env(vars)).hashes.whole()
    }

    /// Whether a variable with this value stays when `/home/al` is a folder.
    fn stays(value: &str) -> bool {
        let out = rule(&[("home", "/home/al")]).normalize(env(&[("V", value)]));
        let stays = out.env.contains_key(OsStr::new("V"));
        assert_eq!(
            out.dropped.get(OsStr::new("V")),
            (!stays).then_some(&DropReason::Folder),
            "a variable is either returned or reported as dropped: {value}"
        );
        stays
    }

    #[test]
    fn drops_listed_names_and_the_names_that_differ_by_nature() {
        let rule = Normalizer::new(Config {
            drop: [os("PWD")].into(),
            ..Config::default()
        });
        let out = rule.normalize(env(&[
            ("PWD", "x"),
            ("SHELL", "/bin/zsh"),
            ("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0"),
            ("CC", "clang"),
        ]));
        assert_eq!(out.env, env(&[("CC", "clang")]).into_iter().collect());
        assert_eq!(
            out.dropped,
            ["PWD", "SHELL", "__CF_USER_TEXT_ENCODING"]
                .map(|name| (os(name), DropReason::Name))
                .into()
        );
    }

    #[test]
    fn keeps_names_that_only_look_like_a_dropped_one() {
        let vars = env(&[
            ("SHELLOPTS", "a"),
            ("MY_SHELL", "b"),
            ("shell", "c"),
            ("OLDPWD", "d"),
            ("CF_USER_TEXT_ENCODING", "e"),
        ]);
        let rule = Normalizer::new(Config {
            drop: [os("PWD")].into(),
            ..Config::default()
        });
        let out = rule.normalize(vars.clone());
        assert_eq!(out.env, vars.into_iter().collect());
        assert!(out.dropped.is_empty());
    }

    #[test]
    fn drops_a_value_that_names_a_folder() {
        for value in ["/home/al", "/home/al/", "/home/al/.cargo", "/home/al//x"] {
            assert!(!stays(value), "{value} is in the folder");
        }
    }

    #[test]
    fn drops_a_value_with_the_path_in_the_middle() {
        for value in [
            "-O2 -I/home/al/include -g",
            "--root=/home/al",
            "-ffile-prefix-map=/home/al=/src",
            "/usr/share:/home/al/share:/opt",
            "/home/alice:/home/al",
            "file:///home/al/x",
            "'/home/al'",
            "[\"/home/al\", 1]",
            "@/home/al/args",
        ] {
            assert!(!stays(value), "{value} names the folder");
        }
    }

    #[test]
    fn matches_a_folder_only_on_whole_components() {
        for value in [
            "/home/alice",
            "/home/al-2",
            "/home/al.bak/x",
            "/home/al_x",
            "/home/alé",
            "/home/a",
            "/home",
            "home/al",
            "/srv/home/al",
            "/srv//home/al",
            "srv/home/al",
            "../home/al",
            "/x/-y/home/al",
            "https://example.com/home/al",
        ] {
            assert!(stays(value), "{value} is not in the folder");
        }
    }

    #[test]
    fn ignores_common_empty_and_relative_folders() {
        let rule = rule(&[
            ("home", "/"),
            ("store", "/nix"),
            ("store", "/nix/"),
            ("temp", "/tmp"),
            ("temp", "/tmp/"),
            ("temp", "/private/tmp"),
            ("unset", ""),
            ("relative", "a/b"),
        ]);
        let vars = env(&[
            ("SOCK", "/tmp/app.sock"),
            ("REAL_SOCK", "/private/tmp/app.sock"),
            ("CC", "/nix/store/x/bin/cc"),
            ("ROOT", "/"),
            ("HOME", "/"),
            ("REL", "a/b"),
            ("EMPTY", ""),
            ("PATH", "/usr/bin:/nix/store/x/bin"),
        ]);
        let out = rule.normalize(vars.clone());
        assert_eq!(out.env, vars.into_iter().collect());
    }

    #[test]
    fn drops_a_folder_inside_a_common_one() {
        let out = rule(&[("sandbox", "/tmp/heph-1")]).normalize(env(&[
            ("A", "/tmp/heph-1/x"),
            ("B", "/tmp/heph-12/x"),
            ("C", "/tmp/x"),
        ]));
        assert_eq!(
            out.env.into_keys().collect::<Vec<_>>(),
            [os("B"), os("C")],
            "only the sandbox itself is dropped"
        );
    }

    #[test]
    fn finds_a_linked_temp_folder_as_written_and_resolved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir
            .path()
            .canonicalize()
            .expect("canonicalize")
            .join("real");
        std::fs::create_dir(&real).expect("create the folder");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link the folder");

        // The caller often passes a temp folder with a slash at its end.
        let mut written = link.clone().into_os_string();
        written.push("/");
        let rule = Normalizer::new(Config {
            folders: vec![Folder {
                label: "temp",
                path: written.into(),
            }],
            ..Config::default()
        });
        let out = rule.normalize([
            (os("WRITTEN"), link.join("x").into_os_string()),
            (os("RESOLVED"), real.join("x").into_os_string()),
            (os("OTHER"), dir.path().join("other").into_os_string()),
        ]);
        assert_eq!(out.env.into_keys().collect::<Vec<_>>(), [os("OTHER")]);
    }

    /// Without this, a state folder that the tool creates later is dropped in
    /// only one of two runs.
    #[test]
    fn resolves_a_folder_that_does_not_exist_yet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir
            .path()
            .canonicalize()
            .expect("canonicalize")
            .join("real");
        std::fs::create_dir(&real).expect("create the folder");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link the folder");

        let rule = Normalizer::new(Config {
            folders: vec![Folder {
                label: "state",
                path: link.join("state/new"),
            }],
            ..Config::default()
        });
        let out = rule.normalize([(os("STATE"), real.join("state/new").into_os_string())]);
        assert!(out.env.is_empty());
    }

    #[test]
    fn path_loses_only_the_entries_in_a_folder() {
        let out = rule(&[("home", "/home/al")]).normalize(env(&[(
            "PATH",
            "/usr/bin:/home/al/bin:/home/alice/bin::/usr/bin:/home/al/go/bin",
        )]));
        assert_eq!(
            out.env.get(OsStr::new("PATH")),
            Some(&os("/usr/bin:/home/alice/bin::/usr/bin")),
            "the other entries keep their order, repeats and empty entries"
        );
        assert_eq!(
            out.dropped_path_entries,
            [os("/home/al/bin"), os("/home/al/go/bin")]
        );
        assert!(out.dropped.is_empty());
    }

    #[test]
    fn path_is_dropped_when_no_entry_is_left() {
        for path in ["/home/al/bin", "/home/al/bin:/home/al/x", "/home/al/bin:"] {
            let out = rule(&[("home", "/home/al")]).normalize(env(&[("PATH", path)]));
            assert!(out.env.is_empty(), "{path}");
            assert_eq!(out.dropped, [(os("PATH"), DropReason::Folder)].into());
        }
    }

    #[test]
    fn an_empty_path_is_not_an_unset_path() {
        let rule = rule(&[("home", "/home/al")]);
        let out = rule.normalize(env(&[("PATH", "")]));
        assert_eq!(out.env, [(os("PATH"), os(""))].into());
        assert_ne!(out.hashes.whole(), whole(&rule, &[]));
    }

    #[test]
    fn a_kept_name_stays_unchanged_and_out_of_the_hashes() {
        let rule = Normalizer::new(Config {
            drop: [os("LISTED")].into(),
            keep: ["LISTED", "SHELL", "PGHOST", "PATH", "FLAGS"]
                .map(os)
                .into(),
            folders: vec![Folder {
                label: "home",
                path: "/home/al".into(),
            }],
            ..Config::default()
        });
        let vars = env(&[
            ("LISTED", "x"),
            ("SHELL", "/bin/zsh"),
            ("PGHOST", "/home/al/pg"),
            ("PATH", "/home/al/bin:/bin"),
            ("FLAGS", "-frandom-seed=a  -g"),
        ]);
        let out = rule.normalize(vars.clone());
        assert_eq!(out.env, vars.into_iter().collect());
        assert!(out.dropped.is_empty() && out.dropped_path_entries.is_empty());

        let other = rule.normalize(env(&[("PGHOST", "/home/bo/pg")]));
        assert_eq!(out.hashes.whole(), other.hashes.whole());
        assert_eq!(
            out.hashes.compare(&other.hashes).expect("same version"),
            Difference::default()
        );
    }

    #[test]
    fn an_exact_name_stays_unchanged_and_its_whole_value_is_hashed() {
        let names = ["LISTED", "SHELL", "GOPATH", "PATH", "FLAGS"];
        let rule = Normalizer::new(Config {
            drop: [os("LISTED")].into(),
            exact: names.map(os).into(),
            folders: vec![Folder {
                label: "home",
                path: "/home/al".into(),
            }],
            ..Config::default()
        });
        let before = [
            ("LISTED", "x"),
            ("SHELL", "/bin/zsh"),
            ("GOPATH", "/home/al/go"),
            ("PATH", "/home/al/bin:/bin"),
            ("FLAGS", "-frandom-seed=a -g"),
        ];
        let out = rule.normalize(env(&before));
        assert_eq!(out.env, env(&before).into_iter().collect());

        let after = rule.normalize(env(&[
            ("LISTED", "y"),
            ("SHELL", "/bin/sh"),
            ("GOPATH", "/home/al/other"),
            ("PATH", "/home/al/other:/bin"),
            ("FLAGS", "-frandom-seed=b -g"),
        ]));
        let difference = out.hashes.compare(&after.hashes).expect("same version");
        let mut sorted = names.map(os);
        sorted.sort();
        assert_eq!(difference.changed, sorted);
    }

    #[test]
    fn strips_the_compiler_seed_from_a_value() {
        let rule = rule(&[("home", "/home/al")]);
        let out = rule.normalize(env(&[
            ("A", "-frandom-seed=35f61pidv5 -isystem /nix/store/x"),
            ("B", "-O2  -frandom-seed=/home/al/x\t-g"),
            ("C", "-frandom-seed=a"),
        ]));
        assert_eq!(
            out.env,
            env(&[("A", "-isystem /nix/store/x"), ("B", "-O2 -g"), ("C", "")])
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn a_value_without_the_seed_keeps_its_whitespace() {
        let vars = env(&[("A", " -O2  -frandom-seeds\n")]);
        let out = rule(&[]).normalize(vars.clone());
        assert_eq!(out.env, vars.into_iter().collect());
    }

    #[test]
    fn a_project_inside_and_outside_home_gives_one_hash() {
        let vars = |home: &str, project: &str| {
            env(&[
                ("HOME", home),
                ("CARGO_INSTALL_ROOT", &format!("{project}/.cargo")),
                ("PATH", &format!("{project}/bin:/usr/bin:{home}/bin")),
                ("NIX_CFLAGS", &format!("-frandom-seed={project} -g")),
                ("CC", "clang"),
            ])
        };
        let inside = rule(&[("home", "/home/al"), ("project", "/home/al/src/p")])
            .normalize(vars("/home/al", "/home/al/src/p"));
        let outside = rule(&[("home", "/Users/bo"), ("project", "/work/p")])
            .normalize(vars("/Users/bo", "/work/p"));
        assert_eq!(inside.env, outside.env);
        assert_eq!(inside.hashes, outside.hashes);
        assert_eq!(inside.hashes.whole(), outside.hashes.whole());
    }

    #[test]
    fn a_value_that_is_not_utf8_is_matched_and_hashed_by_its_bytes() {
        let raw = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
        let rule = rule(&[("home", "/home/al")]);
        let out = rule.normalize([
            (os("KEPT"), raw(b"\xff\xfe")),
            (os("DROPPED"), raw(b"\xff:/home/al/x")),
            (os("SEED"), raw(b"-frandom-seed=\xff \xfe")),
        ]);
        assert_eq!(
            out.env,
            [(os("KEPT"), raw(b"\xff\xfe")), (os("SEED"), raw(b"\xfe"))].into()
        );
        let other = rule.normalize([(os("KEPT"), raw(b"\xff\xfd")), (os("SEED"), raw(b"\xfe"))]);
        assert_eq!(
            out.hashes.compare(&other.hashes).expect("same version"),
            Difference {
                changed: vec![os("KEPT")],
                ..Difference::default()
            }
        );
    }

    #[test]
    fn an_empty_environment_has_a_hash_and_no_difference() {
        let out = rule(&[("home", "/home/al")]).normalize([]);
        assert!(out.env.is_empty() && out.dropped.is_empty() && out.hashes.vars.is_empty());
        assert_eq!(out.hashes.whole().len(), 64);
        assert!(
            out.hashes
                .compare(&out.hashes)
                .expect("same version")
                .is_empty()
        );
    }

    #[test]
    fn the_order_of_the_input_does_not_matter() {
        let rule = rule(&[("home", "/home/al")]);
        let mut vars = env(&[("B", "2"), ("A", "1"), ("H", "/home/al"), ("PATH", "/b:/a")]);
        let forward = rule.normalize(vars.clone());
        vars.reverse();
        assert_eq!(forward, rule.normalize(vars));
    }

    #[test]
    fn the_last_value_of_a_repeated_name_counts() {
        let out = rule(&[("home", "/home/al")]).normalize(env(&[
            ("A", "1"),
            ("A", "2"),
            ("B", "1"),
            ("B", "/home/al"),
        ]));
        assert_eq!(out.env, [(os("A"), os("2"))].into());
    }

    #[test]
    fn a_name_and_its_value_do_not_run_together_in_a_hash() {
        let rule = rule(&[]);
        assert_ne!(
            whole(&rule, &[("AB", "C")]),
            whole(&rule, &[("A", "BC")]),
            "the hash must separate the name from the value"
        );
        assert_ne!(
            whole(&rule, &[("A", "1"), ("B", "2")]),
            whole(&rule, &[("A", "2"), ("B", "1")])
        );
    }

    #[test]
    fn compare_lists_extra_missing_and_changed_names() {
        let rule = rule(&[]);
        let recorded = rule.normalize(env(&[("SAME", "1"), ("CHANGED", "1"), ("MISSING", "1")]));
        let opened = rule.normalize(env(&[("SAME", "1"), ("CHANGED", "2"), ("EXTRA", "1")]));
        let difference = recorded
            .hashes
            .compare(&opened.hashes)
            .expect("same version");
        assert_eq!(
            difference,
            Difference {
                extra: vec![os("EXTRA")],
                missing: vec![os("MISSING")],
                changed: vec![os("CHANGED")],
            }
        );
        assert!(!difference.is_empty());
    }

    #[test]
    fn hashes_from_two_versions_of_the_rule_are_not_compared() {
        let ours = rule(&[]).normalize(env(&[("A", "1")])).hashes;
        let other = EnvHashes {
            version: RULE_VERSION + 1,
            ..ours.clone()
        };
        assert_ne!(ours.whole(), other.whole());
        ours.compare(&other)
            .expect_err("two versions give hashes that mean different things");
    }

    #[test]
    fn a_script_gets_placeholders_for_the_longest_folder() {
        let rule = rule(&[("home", "/home/al"), ("project", "/home/al/src/p")]);
        assert_eq!(
            rule.normalize_script(OsStr::new(
                "cd /home/al/src/p/x; PATH=/home/al/bin:$PATH; ls /home/alice \"/home/al\"\n"
            )),
            os(
                "cd <<folder:project>>/x; PATH=<<folder:home>>/bin:$PATH; ls /home/alice \
                 \"<<folder:home>>\"\n"
            )
        );
    }

    #[test]
    fn a_script_that_spells_out_a_placeholder_differs_from_one_with_the_folder() {
        let rule = rule(&[("home", "/home/al")]);
        let folder = rule.normalize_script(OsStr::new("cd /home/al"));
        let text = rule.normalize_script(OsStr::new("cd <<folder:home>>"));
        assert_eq!(folder, os("cd <<folder:home>>"));
        assert_ne!(folder, text);
    }

    #[test]
    fn a_script_that_is_not_utf8_keeps_its_other_bytes() {
        let script = OsString::from_vec(b"\xff /home/al \xfe".to_vec());
        assert_eq!(
            rule(&[("home", "/home/al")]).normalize_script(&script),
            OsString::from_vec(b"\xff <<folder:home>> \xfe".to_vec())
        );
    }

    /// Recorded keys hold this hash. If it moves, the rule changed: undo the
    /// change, or give the rule a new [`RULE_VERSION`].
    #[test]
    fn the_hash_of_a_fixed_environment_never_moves() {
        let out = rule(&[("home", "/home/al")]).normalize(env(&[
            ("CC", "clang"),
            ("CFLAGS", "-O2 -frandom-seed=abc -g"),
            ("EMPTY", ""),
            ("HOME", "/home/al"),
            ("PATH", "/home/al/bin:/usr/bin:/bin"),
            ("SHELL", "/bin/zsh"),
        ]));
        assert_eq!(
            out.hashes.whole(),
            "a33cdc2fd3a8082770e5be1b1d7865db0aa40501cb4fdf3e38f49a8b8014216e"
        );
    }
}
