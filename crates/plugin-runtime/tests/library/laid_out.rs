//! An input is the same to a driver however heph has laid it out. Here heph's own runners put the same
//! artifacts into the sandbox in each way that they have, and the plugin walks what heph tells it of them.

use super::*;
use hcore::hartifactcontent::tar::{TarWalker, pack_entries};
use hcore::hartifactcontent::{Content, ReadSeek, WalkEntry, WalkEntryKind};
use hdriver_bridge::fuseconfig::FuseMode;
use hdriver_bridge::{FuseSlot, ManagedDriverBridge};
use hdriver_support::driver_managed::ShellFallback;
use hdriver_support::stage::{READ_ONLY_ANNOTATION, STAGE_PER_FILE_ANNOTATION};
use hplugin::driver::outputartifact::Content as Output;
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{Driver as _, RunInput, RunRequest, inputartifact};
use hsandboxfuse::{FuseSupport, LayeredFs, Mount, support_check};
use std::io::{Cursor, Read};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// By links to the directories of heph's stage.
    Linked,
    /// By a link or a clone of each file of the stage.
    ByFile,
    /// Like [`Way::ByFile`], for the files that a filter keeps. The filter here keeps all files.
    Filtered,
    /// Into the sandbox, although the input asked for the stage. Without a hash it has no name there.
    Unhashed,
    /// Into the sandbox.
    Copied,
    /// By FUSE.
    Mounted,
}

const WAYS: [Way; 6] = [
    Way::Linked,
    Way::ByFile,
    Way::Filtered,
    Way::Unhashed,
    Way::Copied,
    Way::Mounted,
];

/// An archive as heph's cache has it.
struct Tar {
    hashout: String,
    bytes: Vec<u8>,
}

impl Content for Tar {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        Ok(Box::new(Cursor::new(self.bytes.clone())))
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let bytes = Cursor::new(self.bytes.clone());
        Ok(Box::new(TarWalker::new(bytes)?))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(self.hashout.clone())
    }

    fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
        Ok(Some(Box::new(Cursor::new(self.bytes.clone()))))
    }
}

/// The input from `//a:<name>` with `files`, each with its text, or `-> ` and where it leads to.
fn input(name: &str, files: &[(&str, &str)], way: Way) -> RunInput {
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
    let bytes = pack_entries(entries, Vec::new()).expect("packed");
    let annotations: &[&str] = match way {
        Way::Linked | Way::Filtered | Way::Unhashed => &[READ_ONLY_ANNOTATION],
        Way::ByFile => &[READ_ONLY_ANNOTATION, STAGE_PER_FILE_ANNOTATION],
        Way::Copied | Way::Mounted => &[],
    };
    let hashout = match way {
        Way::Unhashed => String::new(),
        _ => format!("hash-of-{name}"),
    };
    RunInput {
        artifact: inputartifact::InputArtifact {
            r#type: inputartifact::Type::Dep,
            origin_id: name.to_owned(),
            content: Arc::new(Tar { hashout, bytes }),
        },
        hash: Default::default(),
        origin_id: name.to_owned(),
        source_addr: parse_addr(&format!("//a:{name}")).expect("an address"),
        filters: match way {
            Way::Filtered => vec!["**".to_owned()],
            _ => Vec::new(),
        },
        annotations: annotations
            .iter()
            .map(|a| ((*a).to_owned(), "true".to_owned()))
            .collect(),
    }
}

/// What the plugin finds in the inputs, in lines, or why the run does not start. `None`: this machine
/// cannot do it that way.
async fn walked(inputs: &[(&str, &[(&str, &str)])], way: Way) -> Option<Result<String, String>> {
    let dir = hcore::fsutil::tempdir().expect("a directory");
    let home = dir.path().canonicalize().expect("a directory");
    let (lower, upper) = (home.join("lower"), home.join("upper"));
    let mut mount = None;
    if way == Way::Mounted {
        if let FuseSupport::Unavailable(why) = support_check() {
            eprintln!("skipping {way:?}: {why}");
            return None;
        }
        for dir in [&lower, &upper] {
            std::fs::create_dir_all(dir).expect("a directory");
        }
        let fs = Arc::new(LayeredFs::new_empty(upper.clone()));
        match Mount::mount(&lower, fs.clone()) {
            Ok(mounted) => mount = Some((mounted, fs)),
            Err(why) => {
                eprintln!("skipping {way:?}: {why:#}");
                return None;
            }
        }
    }
    let driver = |of: &mut Loaded| of.drivers.pop().expect("one driver").1;
    let (mut loaded, mut other) = (
        loaded("drives").expect("a plugin"),
        loaded("drives").expect("a plugin"),
    );
    let bridge = ManagedDriverBridge::new(
        driver(&mut loaded),
        Arc::new(ShellFallback {
            driver: driver(&mut other).into(),
            spec_template: Default::default(),
        }),
        match way {
            Way::Mounted => FuseMode::On,
            _ => FuseMode::Off,
        },
        home.clone(),
        mount.as_ref().map(|(_, fs)| FuseSlot {
            home: home.clone(),
            fs: fs.clone(),
            fuse_lower: lower,
            fuse_upper: upper,
        }),
    );
    let def = TargetDef {
        addr: parse_addr("//a:walks").expect("an address"),
        raw_def: Arc::new(serde_json::json!({"file": null})),
        ..Default::default()
    };
    let id = "a request".to_owned();
    let mut request = RunRequest::new(&id, &def, home.join("sandbox/a"));
    request.tree_root_path = home.clone();
    request.hashin = Some("k1");
    request.inputs = inputs
        .iter()
        .map(|(name, files)| input(name, files, way))
        .collect();
    let ran = bridge.run(request, &StdCancellationToken::new()).await;
    Some(match ran {
        Ok(mut done) => {
            let raw = match done.artifacts.pop().map(|a| a.content) {
                Some(Output::Raw(raw)) => Some(raw.data),
                _ => None,
            };
            let raw = raw.expect("the plugin's content");
            Ok(String::from_utf8(raw).expect("a text"))
        }
        Err(why) => Err(format!("{why:#}").replace(&*home.to_string_lossy(), "")),
    })
}

/// How heph links an input depends on the content of that input and of the others. If a driver that packs its
/// inputs could see the difference, it would have two outputs for one key. Where two inputs cannot both be in
/// the sandbox, the run does not start, so the driver never sees a changed input.
#[tokio::test(flavor = "multi_thread")]
async fn an_input_is_the_same_in_every_way_that_heph_lays_it_out() {
    type Files<'a> = &'a [(&'a str, &'a str)];
    // These are at the root. heph always creates the root, so it handles each entry there by itself.
    let one_directory: Files<'_> = &[("real/deep/f", "F"), ("to", "-> real"), ("z", "Z")];
    // heph chooses the order of the inputs.
    let sorted = |text: &str| {
        let mut inputs: Vec<_> = text.split("//").map(str::to_owned).collect();
        inputs.sort_unstable();
        inputs
    };
    let cases: &[(&str, &[(&str, Files<'_>)])] = &[
        (
            "to a file",
            &[("own", &[("p/real", "R"), ("p/to", "-> real")])],
        ),
        ("to a directory with one in it", &[("own", one_directory)]),
        (
            "where another has files, before it",
            &[
                ("other", &[("p/to/x", "X")]),
                ("own", &[("p/real/f", "F"), ("p/to", "-> real")]),
            ],
        ),
        (
            "where another has files, after it",
            &[
                ("own", &[("p/real/f", "F"), ("p/to", "-> real")]),
                ("other", &[("p/to/x", "X")]),
            ],
        ),
        ("dangling", &[("own", &[("p/a", "A"), ("p/to", "-> gone")])]),
        (
            "out of the input",
            &[
                ("own", &[("p/a", "A"), ("p/to", "-> ../q/b")]),
                ("other", &[("q/b", "B")]),
            ],
        ),
        (
            "out of the sandbox",
            &[("own", &[("p/a", "A"), ("p/to", "-> ../../../b")])],
        ),
    ];
    let mut wrong = Vec::new();
    for (what, inputs) in cases {
        let mut expected = String::new();
        for (name, files) in *inputs {
            let files = files.iter().map(|(path, text)| format!("{path} {text}\n"));
            expected.push_str(&format!("//a:{name}\n{}", files.collect::<String>()));
        }
        for way in WAYS {
            let Some(got) = walked(inputs, way).await else {
                continue;
            };
            let refused = what.starts_with("where another");
            let right = match &got {
                Ok(got) => sorted(got) == sorted(&expected),
                Err(_) => refused,
            };
            if !right {
                wrong.push(format!("{what}, {way:?}: {got:?}\nand not {expected:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
