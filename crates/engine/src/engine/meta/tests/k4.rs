//! These tests check the bytes that a key is the hash of, and not only the
//! hash: a hash that changed does not say what changed in the layout. The
//! layout is in `docs/CACHE_KEYS.md`.

use super::super::key_bytes::{RecordScratch, put_record};
use super::super::*;
use super::{ext_def, input, out, sup, test_engine};
use crate::engine::deferred;
use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};
use crate::engine::driver::targetdef::{
    InputMode, InputOrigin, Output, SOURCE_MAP_ANNOTATION, TOOL_HINT_ANNOTATION,
};
use crate::engine::key_record::KeyReport;
use hcore::htvalue::Value;
use hcore::references::{Reference, Template};
use hmodel::htaddr::parse_addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::input_facts::{
    CREDENTIAL_ANNOTATION, DEFERRED_SRC_ANNOTATION, READ_ONLY_ANNOTATION, SCRATCH_ANNOTATION,
    STAGE_PER_FILE_ANNOTATION, UNPACK_ROOT_ANNOTATION,
};
use std::collections::{BTreeMap, BTreeSet};

fn noted(i: &mut Input, notes: &[(&str, &str)]) {
    let notes = notes.iter().map(|(k, v)| (k.to_string(), v.to_string()));
    i.annotations.extend(notes);
}

/// Keeps what it is given to hash.
struct Written<'a>(&'a mut Vec<u8>);

impl Hasher for Written<'_> {
    fn finish(&self) -> u64 {
        0
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
}

type Dep = (Input, Vec<ArtifactMeta>);

fn deps(of: &[Dep]) -> impl Iterator<Item = (&Input, DependentsKey, &[ArtifactMeta])> {
    of.iter().map(|(i, m)| (i, DependentsKey::Hashout, &**m))
}

/// What the key of `def` is the hash of.
fn written(def: &ExtendedTargetDef, inputs: &[Dep], later: Vec<LaterPart>) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut h = DebugHasher::new(Written(&mut bytes), || "k4".to_owned());
    write_key(&mut h, &KeyParts::of(def), deps(inputs), later).expect("a key");
    drop(h);
    bytes
}

/// What `heph inspect hashin --inputs` shows of that key.
fn shown(def: &ExtendedTargetDef, inputs: &[Dep]) -> String {
    let records = inputs.iter().map(|(i, m)| shown_record(i, m)).collect();
    let report = KeyReport::of("the key".to_owned(), KeyParts::of(def), records);
    format!("{report:?}")
}

fn shown_record(input: &Input, meta: &[ArtifactMeta]) -> KeyRecord {
    KeyRecord::of(input, DependentsKey::Hashout, meta, None).expect("a record")
}

/// Whatever moves a key is in what `heph inspect hashin --inputs` shows of it.
/// The compiler checks that a new field of a def or an input is shown too: see
/// [`KeyParts`].
#[test]
fn k4_the_report_shows_all_that_moves_the_key() {
    let with = |change: fn(&mut ExtendedTargetDef)| {
        let mut def = def_of(
            "exec",
            &[1],
            vec![output("g", vec![file("a")])],
            vec![file("s")],
        );
        def.references = references("${read://a:b} ${resource:cpu}");
        change(&mut def);
        def
    };
    fn target(def: &mut ExtendedTargetDef) -> &mut TargetDef {
        Arc::make_mut(&mut def.target_def)
    }
    let base = with(|_| {});
    type Change = fn(&mut ExtendedTargetDef);
    let moves: [(&str, Change); 11] = [
        ("the driver", |d| d.driver = "bash".to_owned()),
        ("the def hash", |d| target(d).hash = vec![2]),
        ("no reference", |d| d.references = Vec::new()),
        ("another kind of reference", |d| {
            d.references = references("${src://a:b} ${resource:cpu}");
        }),
        ("a reference more", |d| {
            d.references = references("${read://a:b} ${resource:cpu} ${endpoint:http}");
        }),
        ("another pool", |d| {
            d.references = references("${read://a:b} ${resource:memory}");
        }),
        ("a runtime_read", |d| {
            d.references = references("${read://a:b} ${resource:cpu} ${runtime_read://a:b}");
        }),
        ("an output", |d| {
            target(d).outputs = vec![output("g", vec![file("b")])];
        }),
        ("an output's group", |d| {
            target(d).outputs = vec![output("h", vec![file("a")])];
        }),
        ("a support file", |d| target(d).support_files = vec![]),
        ("a support file that is not collected", |d| {
            let content = Content::FilePath("s".to_owned());
            target(d).support_files = vec![path_of(content, false)];
        }),
    ];
    let mut seen = BTreeMap::from([(shown(&base, &[]), "nothing")]);
    for (what, change) in moves {
        let def = with(change);
        assert_ne!(
            written(&def, &[], Vec::new()),
            written(&base, &[], Vec::new()),
            "{what} moves no key"
        );
        if let Some(other) = seen.insert(shown(&def, &[]), what) {
            panic!("{what:?} is shown as {other:?} is");
        }
    }

    // What moves no key is not shown.
    let same = with(|d| d.references = references("${resource:cpu} ${read://x:y} ${read://a:b}"));
    assert_eq!(shown(&same, &[]), shown(&base, &[]));
}

fn file(path: &str) -> Path {
    path_of(Content::FilePath(path.to_owned()), true)
}

fn path_of(content: Content, collect: bool) -> Path {
    Path {
        content,
        codegen_tree: CodegenMode::None,
        collect,
    }
}

fn output(group: &str, paths: Vec<Path>) -> Output {
    Output {
        group: group.to_owned(),
        paths,
    }
}

/// A target of the driver `driver`, with these outputs and support files. Its
/// dependents are keyed on its output, so that what moves its own key is not
/// hidden behind what moves theirs.
fn def_of(
    driver: &str,
    hash: &[u8],
    outputs: Vec<Output>,
    support_files: Vec<Path>,
) -> ExtendedTargetDef {
    let mut def = ext_def(driver, hash.to_vec());
    let target_def = Arc::make_mut(&mut def.target_def);
    target_def.outputs = outputs;
    target_def.support_files = support_files;
    assert_eq!(target_def.dependents_key(), DependentsKey::Hashout);
    def
}

/// The references heph reads in `text`.
fn references(text: &str) -> Vec<Reference> {
    let read = Template::of(text);
    read.iter()
        .flat_map(Template::references)
        .cloned()
        .collect()
}

/// What is hashed for a target of a driver whose def hash holds everything but
/// its inputs, with these options. A producer's content is what its address
/// has in `contents`.
fn written_for(options: &[(&str, &str)], contents: &[(&str, &str)]) -> Vec<u8> {
    let config = options
        .iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect();
    let refs = deferred::collect(&config, &PkgBuf::from("p")).expect("options");
    let deps: Vec<Dep> = deferred::inputs_for(&refs)
        .into_iter()
        .filter(|i| i.hashed)
        .map(|i| {
            let addr = i.r#ref.r#ref.format();
            let content = contents.iter().find(|(a, _)| *a == addr);
            let (_, hashout) = content.expect("a producer with a content");
            (i, vec![out(hashout, "")])
        })
        .collect();
    let mut def = def_of("loaded", b"options", vec![], vec![]);
    def.references = refs.into_iter().flat_map(|r| r.references).collect();
    written(&def, &deps, Vec::new())
}

/// Each place that holds a reference has a record of its own. So the content
/// that the reference names there moves the key, although the def hash does not
/// hold it.
#[test]
fn k4_references_say_what_is_read_where() {
    let contents = [("//v:x", "one"), ("//v:y", "two")];
    let c = |c: &str| {
        let options = [("a", "${read://v:x}"), ("b", "${read://v:y}"), ("c", c)];
        written_for(&options, &contents)
    };
    assert_ne!(c("${read://v:x}"), c("${read://v:y}"));
}

/// Renaming a producer moves no key, also where one is named twice and the new
/// name sorts elsewhere.
#[test]
fn k4_references_hold_no_address() {
    let named = |a: &str| {
        let login = format!("${{read:{a}}}@${{read://i:m}}");
        let options = [
            ("login", login.as_str()),
            ("path", "${src://i:m}"),
            ("role", "${read://i:m}"),
        ];
        written_for(&options, &[(a, "one"), ("//i:m", "two")])
    };
    assert_eq!(named("//i:a"), named("//i:z"));
}

/// Each word is in the key once, however often the options hold it. Text that
/// this version does not read as a reference is not in the key.
#[test]
fn k4_references_words() {
    let key = |text: &str| {
        let mut def = def_of("exec", b"h", vec![], vec![]);
        def.references = references(text);
        written(&def, &[], Vec::new())
    };
    let words = [
        "${read://p:a}",
        "${runtime_read://p:a}",
        "${src://p:a}",
        "${resource:cpu}",
        "${resource:gpu}",
        "${endpoint:a}",
        "${endpoint:b}",
    ];
    let keys: BTreeSet<Vec<u8>> = words.iter().map(|w| key(w)).collect();
    assert_eq!(keys.len(), words.len());
    let none = key("");
    assert!(!keys.contains(&none));
    for text in ["${later://p:a}", "$${read://p:a}", "${runtime_read}"] {
        assert_eq!(key(text), none, "{text}");
    }
    assert_eq!(key("${read://p:a} ${read://p:b|g}"), key("${read://p:c}"));
}

/// Every byte of a key, written out by hand from the table in
/// `docs/CACHE_KEYS.md`. If this fails, every key of every user has moved:
/// either undo that, or it is a new format with a name of its own.
#[test]
fn key_golden_k4() {
    let mut def = def_of(
        "exec",
        &[0xde, 0xad, 0],
        vec![
            output(
                "g",
                vec![
                    path_of(Content::Glob("p/*.go".to_owned()), false),
                    path_of(Content::DirPath("p/d".to_owned()), true),
                    file("p/b"),
                ],
            ),
            output("", vec![file("p/f")]),
            output("e", vec![]),
            output(
                "g",
                vec![
                    file("p/a"),
                    path_of(Content::FilePath("p/b".to_owned()), false),
                ],
            ),
        ],
        vec![
            path_of(Content::DirPath("s".to_owned()), true),
            file("z.txt"),
        ],
    );

    def.references = references(
        "${src://s:s} ${resource:gpu} ${read://v:b} ${resource:cpu} ${read://v:a} \
         ${runtime_read://v:c} ${resource:cpu} ${endpoint:e} ${OUT}",
    );

    // A tool in the source map, with something in every field.
    let mut tool = input("//a/b:d@l=w,k=v|g");
    tool.origin_id = "in|2".to_owned();
    tool.mode = InputMode::Tool;
    tool.r#ref.filters = vec!["f2".to_owned(), "f1".to_owned()];
    noted(
        &mut tool,
        &[
            ("note", "v"),
            ("m", ""),
            (READ_ONLY_ANNOTATION, "true"),
            (UNPACK_ROOT_ANNOTATION, "r"),
            (SOURCE_MAP_ANNOTATION, "true"),
            (TOOL_HINT_ANNOTATION, "install it"),
        ],
    );
    let tool_meta = vec![
        sup("h2", "g"),
        out("h2", "g"),
        out("h9", "other"),
        sup("h1", ""),
    ];
    // A runner, with only the fields it needs.
    let mut runner = input("//r:r");
    runner.origin_id = "in|1".to_owned();
    runner.runtime = false;
    runner.origin = InputOrigin::Runner;
    let runner_meta = vec![out("h2", ""), out("h1", "g"), sup("h1", "")];
    // An input that only the driver knows of, with the same id as the runner.
    let mut own = input("//d:d");
    own.origin_id = "in|1".to_owned();
    own.origin = InputOrigin::Driver;
    // A `${src://…}` of an unnamed group, linked file by file.
    let mut src = input("//s:s");
    src.origin_id = "z".to_owned();
    src.mode = InputMode::Link;
    src.origin = InputOrigin::Src;
    src.r#ref.output = Some(String::new());
    noted(
        &mut src,
        &[
            (DEFERRED_SRC_ANNOTATION, ""),
            (READ_ONLY_ANNOTATION, "true"),
            (STAGE_PER_FILE_ANNOTATION, "true"),
            (UNPACK_ROOT_ANNOTATION, ""),
        ],
    );
    let inputs = [
        (tool, tool_meta),
        (own, vec![]),
        (runner, runner_meta),
        (src, vec![out("h3", "g"), out("h4", "")]),
    ];

    let golden: Vec<u8> = [
        // 1: the tag.
        &b"k4\0"[..],
        // 2: the driver's name.
        b"\x04\0\0\0\0\0\0\0exec",
        // 3: the def hash.
        b"\x03\0\0\0\0\0\0\0\xde\xad\0",
        // 4: the references in the options, six: no address, and the two
        // `read`s and the two shares of the cpu once each.
        b"\x06\0\0\0\0\0\0\0",
        b"\x08\0\0\0\0\0\0\0endpoint\x0d\0\0\0\0\0\0\0${endpoint:e}",
        b"\x04\0\0\0\0\0\0\0read\0\0\0\0\0\0\0\0",
        b"\x08\0\0\0\0\0\0\0resource\x0f\0\0\0\0\0\0\0${resource:cpu}",
        b"\x08\0\0\0\0\0\0\0resource\x0f\0\0\0\0\0\0\0${resource:gpu}",
        b"\x0c\0\0\0\0\0\0\0runtime_read\0\0\0\0\0\0\0\0",
        b"\x03\0\0\0\0\0\0\0src\0\0\0\0\0\0\0\0",
        // 5: the outputs, three groups.
        b"\x03\0\0\0\0\0\0\0",
        // The unnamed group: the file `p/f`, collected.
        b"\0\0\0\0\0\0\0\0",
        b"\x01\0\0\0\0\0\0\0",
        b"\0\x03\0\0\0\0\0\0\0p/f\x01",
        // `e`, without paths.
        b"\x01\0\0\0\0\0\0\0e",
        b"\0\0\0\0\0\0\0\0",
        // `g`: the files, one of them twice, then the directory and the pattern.
        b"\x01\0\0\0\0\0\0\0g",
        b"\x05\0\0\0\0\0\0\0",
        b"\0\x03\0\0\0\0\0\0\0p/a\x01",
        b"\0\x03\0\0\0\0\0\0\0p/b\0",
        b"\0\x03\0\0\0\0\0\0\0p/b\x01",
        b"\x01\x03\0\0\0\0\0\0\0p/d\x01",
        b"\x02\x06\0\0\0\0\0\0\0p/*.go\0",
        // 6: the support files, a file and a directory.
        b"\x02\0\0\0\0\0\0\0",
        b"\0\x05\0\0\0\0\0\0\0z.txt\x01",
        b"\x01\x01\0\0\0\0\0\0\0s\x01",
        // 7: the hashed inputs, four records.
        b"\x04\0\0\0\0\0\0\0",
        // The `${src://…}`, first since its id is the shortest.
        b"\x01\0\0\0\0\0\0\0z",                    // a: its id
        b"\0",                                     // b: not in the source map
        b"\x01",                                   // c: staged
        b"\x01",                                   // d: a link
        b"\x03",                                   // e: READ_ONLY_PER_FILE
        b"\x01\0\0\0\0\0\0\0\0",                   // f: an unpack root, empty
        b"\x06",                                   // g: SRC
        b"\0\0\0\0\0\0\0\0",                       // h: no annotations
        b"\x01\0\0\0\0\0\0\0\0",                   // i: the unnamed group
        b"\0\0\0\0\0\0\0\0",                       // j: no filters
        b"\x01\0\0\0\0\0\0\0",                     // k: one entry
        b"\0\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0h4", // an output of the unnamed group
        // The runner.
        b"\x04\0\0\0\0\0\0\0in|1",                    // a
        b"\0",                                        // b
        b"\0",                                        // c: not staged
        b"\0",                                        // d: standard
        b"\x01",                                      // e: COPIED, as it does not say
        b"\0",                                        // f: no unpack root
        b"\x04",                                      // g: RUNNER
        b"\0\0\0\0\0\0\0\0",                          // h
        b"\0",                                        // i: every group
        b"\0\0\0\0\0\0\0\0",                          // j
        b"\x03\0\0\0\0\0\0\0",                        // k: three entries
        b"\x01\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0h1",  // a support file
        b"\0\x01\0\0\0\0\0\0\0g\x02\0\0\0\0\0\0\0h1", // an output of `g`
        b"\0\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0h2",    // an output of the unnamed group
        // The driver's own, behind the runner since it is staged.
        b"\x04\0\0\0\0\0\0\0in|1", // a
        b"\0",                     // b
        b"\x01",                   // c: staged
        b"\0",                     // d
        b"\x01",                   // e
        b"\0",                     // f
        b"\x07",                   // g: DRIVER
        b"\0\0\0\0\0\0\0\0",       // h
        b"\0",                     // i
        b"\0\0\0\0\0\0\0\0",       // j
        b"\0\0\0\0\0\0\0\0",       // k: no entries
        // The tool.
        b"\x04\0\0\0\0\0\0\0in|2", // a
        b"\x01",                   // b: in the source map, its producer's
        b"\x03\0\0\0\0\0\0\0a/b",  //    package
        b"\x01\0\0\0\0\0\0\0d",    //    name
        b"\x02\0\0\0\0\0\0\0",     //    and two args
        b"\x01\0\0\0\0\0\0\0k\x01\0\0\0\0\0\0\0v",
        b"\x01\0\0\0\0\0\0\0l\x01\0\0\0\0\0\0\0w",
        b"\x01",                    // c: staged
        b"\x02",                    // d: a tool, with its package
        b"\x03\0\0\0\0\0\0\0a/b",   //
        b"\x02",                    // e: READ_ONLY
        b"\x01\x01\0\0\0\0\0\0\0r", // f: the unpack root `r`
        b"\x01",                    // g: DEP
        b"\x02\0\0\0\0\0\0\0",      // h: two annotations, `m` and `note`
        b"\x01\0\0\0\0\0\0\0m\0\0\0\0\0\0\0\0",
        b"\x04\0\0\0\0\0\0\0note\x01\0\0\0\0\0\0\0v",
        b"\x01\x01\0\0\0\0\0\0\0g", // i: the group `g`
        b"\x02\0\0\0\0\0\0\0",      // j: two filters
        b"\x02\0\0\0\0\0\0\0f1",
        b"\x02\0\0\0\0\0\0\0f2",
        b"\x03\0\0\0\0\0\0\0", // k: three entries, none of the group `other`
        b"\x01\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\0\0h1", // a support file
        b"\0\x01\0\0\0\0\0\0\0g\x02\0\0\0\0\0\0\0h2", // an output of `g`
        b"\x01\x01\0\0\0\0\0\0\0g\x02\0\0\0\0\0\0\0h2", // a support file of `g`
                               // 8: no later parts.
    ]
    .concat();

    let now = written(&def, &inputs, Vec::new());
    let same = now.iter().zip(&golden).take_while(|(a, b)| a == b).count();
    let from = |bytes: &[u8]| {
        bytes
            .get(same..)
            .unwrap_or_default()
            .escape_ascii()
            .to_string()
    };
    assert!(
        now == golden,
        "from byte {same} on, the key holds\n{}\nand the table says\n{}",
        from(&now),
        from(&golden),
    );

    // The key is the XXH3-64 of those bytes, seed 0. This one was computed
    // outside of heph: the bytes from the table by a script, the hash by
    // another implementation (Go's `zeebo/xxh3`).
    let (engine, _dir) = test_engine();
    assert_eq!(
        engine.hashin(&def, deps(&inputs)).expect("a key"),
        "k4-454ab67a977786a4",
    );
}

/// The end of one part cannot be read as the start of the next one. Each case
/// moves something over the border between two parts, and all the keys differ.
#[test]
fn k4_parts_do_not_run_together() {
    let of = |outputs, support| def_of("d", b"h", outputs, support);
    let defs = [
        ("driver | def hash", def_of("ab", b"c", vec![], vec![])),
        ("driver, def hash |", def_of("a", b"bc", vec![], vec![])),
        ("nothing", of(vec![], vec![])),
        (
            "a def hash like the empty parts behind it",
            def_of("d", b"h\0\0\0\0\0\0\0\0", vec![], vec![]),
        ),
        ("an output", of(vec![output("", vec![file("a")])], vec![])),
        ("a support file", of(vec![], vec![file("a")])),
        (
            "an empty group and a support file",
            of(vec![output("", vec![])], vec![file("a")]),
        ),
        ("an empty group", of(vec![output("", vec![])], vec![])),
        (
            "two in one group",
            of(vec![output("g", vec![file("a"), file("b")])], vec![]),
        ),
        (
            "one in each of two",
            of(
                vec![output("g", vec![file("a")]), output("h", vec![file("b")])],
                vec![],
            ),
        ),
        (
            "a path that holds what stands between two",
            of(vec![output("g", vec![file("a\x01\0b"), file("c")])], vec![]),
        ),
        (
            "and the other of the two",
            of(vec![output("g", vec![file("a"), file("b\x01\0c")])], vec![]),
        ),
        (
            "a path that goes on in its group's name",
            of(vec![output("ga", vec![file("b")])], vec![]),
        ),
        (
            "and one that does not",
            of(vec![output("g", vec![file("ab")])], vec![]),
        ),
    ];
    let inputs = [
        vec![],
        vec![(input("//x:y"), vec![out("h", "")])],
        vec![(input("//x:y"), vec![]), (input("//x:z"), vec![])],
    ];
    let (mut seen, mut seen_shown) = (BTreeMap::new(), BTreeMap::new());
    for (what, def) in &defs {
        for inputs in &inputs {
            let what = format!("{what}, with {} inputs", inputs.len());
            if let Some(other) = seen.insert(written(def, inputs, Vec::new()), what.clone()) {
                panic!("{what:?} writes what {other:?} does");
            }
            if let Some(other) = seen_shown.insert(shown(def, inputs), what.clone()) {
                panic!("{what:?} is shown as {other:?} is");
            }
        }
    }
}

/// Checks what in a list of paths moves the key and what does not. `outputs`
/// and `support_files` are lists of the same type, so both use this. `with`
/// makes a def from a list of paths.
fn paths_move_the_key(with: impl Fn(Vec<Path>) -> ExtendedTargetDef) {
    let (engine, _dir) = test_engine();
    // The key, and what is shown of it, which moves with it.
    let key = |paths| {
        let def = with(paths);
        (engine.hashin(&def, []).expect("a key"), shown(&def, &[]))
    };
    let glob = || path_of(Content::Glob("*.go".to_owned()), true);
    let a = || Content::FilePath("a".to_owned());
    let base = key(vec![file("a"), glob()]);
    let moves = [
        ("none", vec![]),
        ("one less", vec![file("a")]),
        ("one more", vec![file("a"), glob(), file("b")]),
        ("twice", vec![file("a"), file("a"), glob()]),
        ("another path", vec![file("b"), glob()]),
        (
            "a directory",
            vec![path_of(Content::DirPath("a".to_owned()), true), glob()],
        ),
        (
            "a pattern",
            vec![path_of(Content::Glob("a".to_owned()), true), glob()],
        ),
        ("not collected", vec![path_of(a(), false), glob()]),
    ];
    let mut seen = BTreeMap::from([(base.0.clone(), "nothing")]);
    let mut seen_shown = BTreeMap::from([(base.1.clone(), "nothing")]);
    for (what, paths) in moves {
        let (key, shown) = key(paths);
        if let Some(other) = seen.insert(key, what) {
            panic!("{what:?} has the key of {other:?}");
        }
        if let Some(other) = seen_shown.insert(shown, what) {
            panic!("{what:?} is shown as {other:?} is");
        }
    }
    assert_eq!(key(vec![glob(), file("a")]), base, "the order");
    let copied = Path {
        codegen_tree: CodegenMode::Copy,
        ..file("a")
    };
    assert_eq!(key(vec![copied, glob()]), base, "the codegen mode");
}

/// A driver that forgets an output in its def hash is not served an entry
/// that lacks it.
#[test]
fn k4_outputs_move_the_key() {
    let of = |outputs| def_of("exec", &[1], outputs, vec![]);
    paths_move_the_key(|paths| of(vec![output("g", paths)]));

    let (engine, _dir) = test_engine();
    let key = |outputs| engine.hashin(&of(outputs), []).expect("a key");
    let two = |g: &str, h: &str| vec![output(g, vec![file("a")]), output(h, vec![file("b")])];
    let base = key(two("g", "h"));
    assert_ne!(base, key(two("g", "i")), "another name");
    assert_ne!(base, key(two("h", "g")), "the names change places");
    assert_ne!(base, key(two("g", "g")), "one group");
    let mut more = two("g", "h");
    more.push(output("", vec![]));
    assert_ne!(base, key(more), "a group without paths");
    let mut turned = two("g", "h");
    turned.reverse();
    assert_eq!(base, key(turned), "the groups' order");
    let one = vec![output("g", vec![file("b"), file("a")])];
    assert_eq!(key(two("g", "g")), key(one), "a group in two outputs");
}

#[test]
fn k4_support_files_move_the_key() {
    paths_move_the_key(|paths| def_of("exec", &[1], vec![], paths));
}

/// What a later heph adds comes after the last record, sorted by name, and
/// changes no byte before it.
#[test]
fn k4_later_part() {
    let def = def_of("exec", &[1], vec![output("", vec![file("a")])], vec![]);
    let inputs = [(input("//x:y"), vec![out("h", "")])];
    let before = written(&def, &inputs, Vec::new());

    let two: Vec<LaterPart> = vec![("umask", b"022".to_vec()), ("net", vec![])];
    let mut expected = before.clone();
    expected.extend_from_slice(b"\x03\0\0\0\0\0\0\0net\0\0\0\0\0\0\0\0");
    expected.extend_from_slice(b"\x05\0\0\0\0\0\0\0umask\x03\0\0\0\0\0\0\x00022");
    assert_eq!(written(&def, &inputs, two), expected);
}

fn record(input: &Input, meta: &[ArtifactMeta]) -> Vec<u8> {
    let mut buf = Vec::new();
    put_record(&mut buf, &mut RecordScratch::default(), input, meta).expect("a record");
    buf
}

/// An input with something in every field of its record.
fn rich() -> (Input, Vec<ArtifactMeta>) {
    let mut i = input("//a/b:d@k=v|g");
    i.r#ref.filters = vec!["f2".to_owned(), "f1".to_owned()];
    i.origin_id = "dep|one".to_owned();
    noted(
        &mut i,
        &[
            ("note", "v"),
            (READ_ONLY_ANNOTATION, "true"),
            (UNPACK_ROOT_ANNOTATION, "r"),
            (SOURCE_MAP_ANNOTATION, "true"),
            (TOOL_HINT_ANNOTATION, "install it"),
        ],
    );
    (i, vec![out("h2", "g"), sup("h1", ""), out("h9", "other")])
}

/// Every field of a record moves it by itself, no two changes write the same
/// bytes, and what the table leaves out moves nothing.
#[test]
fn k4_records() {
    type Change = Box<dyn Fn(&mut Input, &mut Vec<ArtifactMeta>)>;
    let addr = |s: &'static str| -> Change {
        Box::new(move |i, _| i.r#ref.r#ref = parse_addr(s).expect("an addr"))
    };
    let mode = |mode: InputMode| -> Change { Box::new(move |i, _| i.mode = mode.clone()) };
    let origin = |origin: InputOrigin| -> Change { Box::new(move |i, _| i.origin = origin) };
    let note = |notes: &'static [(&str, &str)]| -> Change { Box::new(move |i, _| noted(i, notes)) };
    let without = |name: &'static str| -> Change {
        Box::new(move |i, _| {
            i.annotations.remove(name).expect("it was there");
        })
    };
    let output = |group: Option<&'static str>| -> Change {
        Box::new(move |i, _| i.r#ref.output = group.map(str::to_owned))
    };
    let filters = |filters: &'static [&str]| -> Change {
        Box::new(move |i, _| i.r#ref.filters = filters.iter().map(|f| f.to_string()).collect())
    };
    let meta = |meta: fn() -> Vec<ArtifactMeta>| -> Change { Box::new(move |_, m| *m = meta()) };

    let moves: Vec<(&str, Change)> = vec![
        ("a", Box::new(|i, _| i.origin_id = "dep|two".to_owned())),
        ("b: not in the source map", without(SOURCE_MAP_ANNOTATION)),
        ("b: package", addr("//a:d@k=v")),
        ("b: name", addr("//a/b:e@k=v")),
        ("b: no args", addr("//a/b:d")),
        ("b: another key", addr("//a/b:d@l=v")),
        ("b: another value", addr("//a/b:d@k=w")),
        ("c", Box::new(|i, _| i.runtime = false)),
        ("d: link", mode(InputMode::Link)),
        ("d: tool", mode(InputMode::Tool)),
        ("e: copied", without(READ_ONLY_ANNOTATION)),
        ("e: per file", note(&[(STAGE_PER_FILE_ANNOTATION, "true")])),
        ("f: another", note(&[(UNPACK_ROOT_ANNOTATION, "s")])),
        ("f: empty", note(&[(UNPACK_ROOT_ANNOTATION, "")])),
        ("f: absent", without(UNPACK_ROOT_ANNOTATION)),
        ("g: scratch", note(&[(SCRATCH_ANNOTATION, "true")])),
        ("g: credential", note(&[(CREDENTIAL_ANNOTATION, "true")])),
        ("g: src", note(&[(DEFERRED_SRC_ANNOTATION, "")])),
        ("g: runner", origin(InputOrigin::Runner)),
        ("g: runtime_read", origin(InputOrigin::RuntimeRead)),
        ("g: driver", origin(InputOrigin::Driver)),
        ("h: value", note(&[("note", "w")])),
        ("h: one more", note(&[("other", "")])),
        ("h: none", without("note")),
        ("i: another", output(Some("other"))),
        ("i: unnamed", output(Some(""))),
        ("i: every", output(None)),
        ("j: one less", filters(&["f1"])),
        ("j: one", filters(&["f1f2"])),
        ("j: twice", filters(&["f1", "f1", "f2"])),
        (
            "k: hashout",
            meta(|| vec![out("h3", "g"), sup("h1", ""), out("h9", "other")]),
        ),
        ("k: support", meta(|| vec![out("h2", "g"), sup("h3", "")])),
        ("k: kind", meta(|| vec![sup("h2", "g"), sup("h1", "")])),
        ("k: one less", meta(|| vec![out("h2", "g")])),
        (
            "k: twice",
            meta(|| vec![out("h2", "g"), out("h2", "g"), sup("h1", "")]),
        ),
        ("k: group", meta(|| vec![out("h2", "g"), sup("h1", "s")])),
    ];
    let (base_input, base_meta) = rich();
    let base = record(&base_input, &base_meta);
    let with = |change: &Change| {
        let (mut i, mut m) = rich();
        change(&mut i, &mut m);
        (i, m)
    };
    let changed = |change: &Change| {
        let (i, m) = with(change);
        record(&i, &m)
    };
    let mut seen = BTreeMap::from([(base.clone(), "nothing")]);
    // `heph inspect hashin --inputs` and the trace's line show each of them.
    let base_shown = shown_record(&base_input, &base_meta).to_string();
    let mut seen_shown = BTreeMap::from([(base_shown, "nothing")]);
    for (what, change) in &moves {
        if let Some(other) = seen.insert(changed(change), what) {
            panic!("{what:?} writes what {other:?} does");
        }
        let (i, m) = with(change);
        if let Some(other) = seen_shown.insert(shown_record(&i, &m).to_string(), what) {
            panic!("{what:?} is shown as {other:?} is");
        }
    }

    // Another group selects other entries. A group without entries moves the
    // record too.
    let groups = [None, Some(""), Some("g"), Some("other")].map(|group| {
        let mut i = base_input.clone();
        i.r#ref.output = group.map(str::to_owned);
        record(&i, &[sup("h1", "")])
    });
    assert_eq!(BTreeSet::from(groups).len(), 4, "i");

    let stays: Vec<(&str, Change)> = vec![
        ("the hint", note(&[(TOOL_HINT_ANNOTATION, "another")])),
        ("where it is declared", origin(InputOrigin::Tools)),
        ("its name", Box::new(|i, _| i.dep_name = "lib".to_owned())),
        ("the filters' order", filters(&["f1", "f2"])),
        (
            "the entries' order, and a group it does not select",
            meta(|| vec![sup("h1", ""), out("h8", "x"), out("h2", "g")]),
        ),
    ];
    for (what, change) in &stays {
        assert_eq!(changed(change), base, "{what}");
    }

    // Without the annotation, the input is COPIED: the run gets the same files.
    let mut copied = base_input.clone();
    noted(&mut copied, &[(READ_ONLY_ANNOTATION, "false")]);
    let mut unsaid = base_input.clone();
    unsaid.annotations.remove(READ_ONLY_ANNOTATION);
    assert_eq!(record(&copied, &base_meta), record(&unsaid, &base_meta));

    // Outside the source map, a rename moves nothing but a tool's package.
    let of = |addr: &str, mode: InputMode| {
        let mut i = unsaid.clone();
        i.annotations.remove(SOURCE_MAP_ANNOTATION);
        i.r#ref.r#ref = parse_addr(addr).expect("an addr");
        i.mode = mode;
        record(&i, &base_meta)
    };
    use InputMode::{Standard, Tool};
    assert_eq!(of("//a:x", Standard), of("//b:y@k=v", Standard));
    assert_eq!(of("//a:x", Tool), of("//a:y@k=v", Tool));
    assert_ne!(of("//a:x", Tool), of("//b:x", Tool));
}

/// The records are a sorted list. The order of the inputs in the def is in no
/// key, and an input that the def holds twice has two records.
#[test]
fn k4_records_are_sorted_and_counted() {
    let (engine, _dir) = test_engine();
    let (a, a_meta) = rich();
    let (b, b_meta) = (input("//x:y"), vec![out("h", "")]);
    let def = ext_def("exec", vec![1]);
    let key = |deps: &[(&Input, &[ArtifactMeta])]| {
        engine
            .hashin(
                &def,
                deps.iter().map(|(i, m)| (*i, DependentsKey::Hashout, *m)),
            )
            .expect("a key")
    };
    let (a, b) = ((&a, &*a_meta), (&b, &*b_meta));
    assert_eq!(key(&[a, b]), key(&[b, a]));
    assert_ne!(key(&[a, b]), key(&[a, b, b]));
    assert_eq!(key(&[a, b, b]), key(&[b, a, b]));
}
