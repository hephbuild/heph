//! Lists an input that heph linked by whole directories, by its links and not by its files. A Go
//! toolchain is 15,000 files behind one link, and few drivers need to know each file.

use super::{by_bytes, dir_source, file_or_link, kind, through};
use anyhow::Context as _;
use hdriver_support::driver_managed::ManagedRunInput;
use hdriver_support::stage::is_per_file;
use hplugin::driver::inputartifact::Type;
use plugin_abi::protocol::pb;
use plugin_abi::records::InputEntry;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// How heph put an input into the sandbox.
#[derive(Debug)]
pub(super) enum Linked {
    /// What the input has in the sandbox. A directory that belongs to this input alone is one entry.
    Whole(Vec<InputEntry>),
    /// Not by whole directories, or heph cannot tell which links belong to the input. Each file has to
    /// be looked at. This holds the paths of all files if they are few enough to have been read here,
    /// because to list them again would read the artifact again.
    ByFile(Option<Vec<PathBuf>>),
}

/// Finds out how heph linked `input`. It reads at most the first [`TRIED`] paths of the content, and
/// the directories that the input shares with others.
pub(super) fn entries(
    input: &ManagedRunInput,
    dirs: &mut HashMap<PathBuf, PathBuf>,
) -> anyhow::Result<Linked> {
    let root = &input.unpack_root;
    let Some(stage) = &input.stage else {
        return Ok(Linked::ByFile(None));
    };
    let input = &input.input;
    // The same condition as in the call of `stage_and_link` that links the input.
    let per_file = is_per_file(&input.annotations) && input.artifact.r#type != Type::Support;
    if per_file || !input.filters.is_empty() {
        return Ok(Linked::ByFile(None));
    }
    let mut files = Vec::new();
    for entry in input.artifact.content.walk()?.take(TRIED) {
        let path = entry?.path;
        let dir = path.parent().unwrap_or(Path::new(""));
        // Most inputs lie in directories that they share with other inputs, and that are not links. For
        // these, looking at each file is less work than reading the stage.
        if dir_source(root, dir, dirs)? == stage.join(dir) {
            let mut entries = Vec::new();
            if !below(stage, root, &mut entries)? {
                return Ok(Linked::ByFile(None));
            }
            entries.sort_unstable_by(|a, b| by_bytes(&a.path, &b.path));
            return Ok(Linked::Whole(entries));
        }
        files.push(path);
    }
    Ok(Linked::ByFile((files.len() < TRIED).then_some(files)))
}

/// How many paths of an input are tried to find one in a directory that is linked whole. If none of
/// them is in such a directory, each file of the input is looked at.
const TRIED: usize = 16;

/// Lists what the stage's directory `staged` has, which lies at `at` in the sandbox. The kind of each
/// entry comes from the stage, because heph may have made a real directory of a link in the sandbox.
/// Returns `false` if a directory of the stage is neither a directory in the sandbox nor linked there.
fn below(staged: &Path, at: &Path, entries: &mut Vec<InputEntry>) -> anyhow::Result<bool> {
    let of = || format!("reading the directory {}", staged.display());
    for found in fs::read_dir(staged).with_context(of)? {
        let found = found.with_context(of)?;
        let (source, path) = (found.path(), at.join(found.file_name()));
        let there = kind(&path)?;
        let is = found.file_type().with_context(of)?;
        // Other inputs share this directory. Only what the stage has in it belongs to this input.
        if is.is_dir() && there.is_dir() {
            if !below(&source, &path, entries)? {
                return Ok(false);
            }
            continue;
        }
        if is.is_dir() && through(path.clone())?.0 != source {
            return Ok(false);
        }
        let kind = match is.is_dir() {
            true => pb::EntryKind::Tree,
            false => file_or_link(is),
        };
        entries.push(InputEntry { path, source, kind });
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::tar::{TarWalker, pack_entries};
    use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
    use hcore::hasync::StdCancellationToken;
    use hdriver_support::stage::{READ_ONLY_ANNOTATION, stage_and_link};
    use hplugin::driver::{RunInput, inputartifact::InputArtifact};
    use std::collections::BTreeMap;
    use std::io::{Cursor, Read};
    use std::sync::Arc;

    /// An archive as heph's cache has it.
    struct Tar(&'static str, Vec<u8>);

    impl Content for Tar {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            Ok(Box::new(Cursor::new(self.1.clone())))
        }

        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(TarWalker::new(Cursor::new(self.1.clone()))?))
        }

        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.0.to_owned())
        }
    }

    /// The artifact `hashout` of `files`. Each has its text, or `-> ` and the target of a symlink.
    async fn input(
        dir: &Path,
        hashout: &'static str,
        files: &[(&str, &str)],
        filters: &[&str],
    ) -> ManagedRunInput {
        let entries = files.iter().map(|(path, text)| {
            let kind = match text.strip_prefix("-> ") {
                Some(to) => WalkEntryKind::Symlink { target: to.into() },
                None => WalkEntryKind::File {
                    data: Box::new(Cursor::new(text.as_bytes().to_vec())),
                    x: false,
                    size: text.len() as u64,
                },
            };
            let path = path.into();
            Ok(WalkEntry { path, kind })
        });
        let archive = pack_entries(entries, Vec::new()).expect("packed");
        let content: Arc<dyn Content> = Arc::new(Tar(hashout, archive));
        let ws = dir.join("ws");
        let filters: Vec<_> = filters.iter().map(|f| (*f).to_owned()).collect();
        let token = StdCancellationToken::new();
        let stage = dir.join("stage");
        let hold = stage_and_link(
            &content, &stage, hashout, &ws, None, &filters, false, &token,
        );
        let hold = hold.await.expect("staged").expect("a stage");
        let annotations = BTreeMap::from([(READ_ONLY_ANNOTATION.to_owned(), "true".to_owned())]);
        ManagedRunInput {
            input: RunInput {
                artifact: InputArtifact {
                    r#type: Type::Dep,
                    origin_id: hashout.to_owned(),
                    content,
                },
                hash: Default::default(),
                origin_id: hashout.to_owned(),
                source_addr: hmodel::htaddr::parse_addr("//a:dep").expect("an address"),
                filters,
                annotations,
            },
            list_path: None,
            unpack_root: ws,
            stage: Some(hold.path().to_owned()),
        }
    }

    /// The entries as `<path> <kind>`. The source of each must exist.
    fn told(input: &ManagedRunInput) -> Option<Vec<String>> {
        let entries = match entries(input, &mut HashMap::new()).expect("listed") {
            Linked::Whole(entries) => entries,
            Linked::ByFile(_) => return None,
        };
        let told = |entry: InputEntry| {
            let path = entry.path.strip_prefix(&input.unpack_root);
            let path = path.expect("below the workspace").display();
            assert!(entry.source.exists(), "{path}");
            let kind = match entry.kind {
                pb::EntryKind::Tree => "Tree",
                pb::EntryKind::Symlink => "Symlink",
                _ => "File",
            };
            format!("{path} {kind}")
        };
        Some(entries.into_iter().map(told).collect())
    }

    /// The order does not depend on how heph made the list or on the order on disk. `.` sorts before
    /// `/`.
    #[tokio::test]
    async fn a_list_is_in_the_order_of_its_bytes() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        // `d/x` comes first, so that heph lists the input by its links and not by file.
        let mut names = ["d/x/1", "d/x/2", "d.a"].map(str::to_owned).to_vec();
        names.extend((0..40).map(|at| format!("{}", at * 7 % 40)));
        let files: Vec<_> = names.iter().map(|name| (&**name, "text")).collect();
        input(dir.path(), "other", &[("d/y", "y")], &[]).await;
        let input = input(dir.path(), "many", &files, &[]).await;
        let mut sorted = names.clone();
        sorted.retain(|name| !name.starts_with("d/"));
        sorted.push("d/x".to_owned());
        sorted.sort_unstable();
        let told = told(&input).expect("linked");
        let told: Vec<_> = told.iter().filter_map(|t| t.split(' ').next()).collect();
        assert_eq!(told, sorted);
    }

    const GO: &[(&str, &str)] = &[
        ("tools/go/bin/go", "go"),
        ("tools/go/bin/latest", "-> go"),
        ("tools/go/src/a.go", "a"),
        ("tools/go/src/b/b.go", "b"),
    ];

    /// What heph does and sends for a link does not grow with the number of files behind it.
    #[tokio::test]
    async fn a_directory_that_heph_linked_whole_is_one_entry() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let go = input(dir.path(), "go", GO, &[]).await;
        assert_eq!(told(&go).expect("linked"), ["tools/go Tree"]);
    }

    /// A directory with files of two inputs belongs to neither. As one entry, it would give each input
    /// the files of the other.
    #[tokio::test]
    async fn a_directory_that_two_inputs_have_is_listed_by_what_each_has() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let go = input(dir.path(), "go", GO, &[]).await;
        let lint = [
            ("tools/go/bin/go", "go"),
            ("tools/go/bin/lint", "lint"),
            ("tools/go/pkg/c", "c"),
            ("tools/go/pkg/d", "d"),
        ];
        let lint = input(dir.path(), "lint", &lint, &[]).await;
        assert_eq!(
            told(&go).expect("linked"),
            [
                "tools/go/bin/go File",
                "tools/go/bin/latest Symlink",
                "tools/go/src Tree",
            ]
        );
        // `bin/go` is the same file in both inputs, and heph's link leads to the one of the first.
        assert_eq!(
            told(&lint).expect("linked"),
            [
                "tools/go/bin/go File",
                "tools/go/bin/lint File",
                "tools/go/pkg Tree",
            ]
        );
    }

    /// An input may have a link to a directory. heph makes a real directory of that link if the
    /// directory has a single directory in it, or if another input has files in it. The entry is still
    /// the link that the input has, also when the input is looked at by file.
    #[tokio::test]
    async fn a_link_that_heph_made_a_directory_of_is_a_link() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let files = [("real/deep/a", "text"), ("to", "-> real"), ("z", "z")];
        let input = input(dir.path(), "linked", &files, &[]).await;
        assert_eq!(
            told(&input).expect("linked"),
            ["real/deep Tree", "to Symlink", "z File"]
        );

        let dir = hcore::fsutil::tempdir().expect("a directory");
        let files = [("real/f", "f"), ("to", "-> real")];
        let shared = self::input(dir.path(), "own", &files, &[]).await;
        let files = [("real/g", "g"), ("to/g", "g")];
        self::input(dir.path(), "other", &files, &[]).await;
        assert_eq!(told(&shared), None);
        let stage = shared.stage.as_deref().expect("a stage");
        let entry = |stage| {
            let mut dirs = HashMap::new();
            super::super::entry(&shared.unpack_root, Path::new("to"), stage, &mut dirs)
        };
        let to = entry(Some(stage)).expect("a link");
        assert_eq!(
            (to.kind, to.source),
            (pb::EntryKind::Symlink, stage.join("to"))
        );
        // Without a stage, for example when FUSE serves the directory, there is no link to show.
        let why = entry(None).expect_err("a directory").to_string();
        assert!(why.ends_with("another input has files below it"), "{why}");
    }

    /// Most inputs have one or two files. Reading their stage would only add work to the look at each
    /// file.
    #[tokio::test]
    async fn an_input_without_a_linked_directory_is_looked_at_by_file() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let files = [("a/out", "out"), ("a/log", "log")];
        input(dir.path(), "other", &[("a/other", "other")], &[]).await;
        let files = input(dir.path(), "files", &files, &[]).await;
        assert_eq!(told(&files), None);
    }

    /// Each file that is linked by itself is looked at. A symlink of the input is listed as a symlink.
    /// If the stage is gone, the run fails, even if the directory was looked at before.
    #[tokio::test]
    async fn a_file_that_is_linked_by_itself_is_a_link_or_gone() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        input(dir.path(), "other", &[("a/other", "other")], &[]).await;
        let files = [("a/to", "-> out"), ("a/out", "out")];
        let input = input(dir.path(), "links", &files, &[]).await;
        let mut dirs = HashMap::new();
        let mut kind = |path: &str| {
            let stage = input.stage.as_deref();
            let entry = super::super::entry(&input.unpack_root, Path::new(path), stage, &mut dirs);
            entry.map(|entry| entry.kind)
        };
        assert_eq!(kind("a/to").expect("a link"), pb::EntryKind::Symlink);
        assert_eq!(kind("a/out").expect("a file"), pb::EntryKind::File);
        let staged = fs::read_link(input.unpack_root.join("a/out")).expect("heph's link");
        // Move the whole stage. The directories in it are read-only, so nothing in them can be moved.
        fs::rename(dir.path().join("stage"), dir.path().join("gone")).expect("moved");
        let why = kind("a/out").expect_err("gone").to_string();
        assert_eq!(why, format!("looking at {}", staged.display()));
    }

    /// The linked directories may hold files that the filter leaves out.
    #[tokio::test]
    async fn an_input_with_a_filter_is_looked_at_by_file() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let go = input(dir.path(), "go", GO, &["tools/go/bin/**"]).await;
        assert_eq!(told(&go), None);
    }
}
