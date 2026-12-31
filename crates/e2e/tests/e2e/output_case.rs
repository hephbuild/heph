//! A target whose output has two paths that are one file on a Mac. On a Mac the
//! target fails. On Linux it has two files, and every consumer gets both.

use crate::common;
use heph::{pluginbuildfile, pluginexec};
use std::sync::Arc;

fn workspace() -> htestkit::Workspace {
    let builder = htestkit::WorkspaceBuilder::new().expect("a workspace");
    crate::archive::archive_plugin(builder)
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .build()
        .expect("an engine")
}

/// A consumer sees both files, each with its own bytes, from a run and from the
/// cache. This holds for declared files, a folder, support files, two deps, and
/// an archive that is made and unpacked.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(target_os = "macos", ignore = "a Mac refuses such names")]
async fn both_files_arrive_on_linux() {
    let ws = workspace();
    let two = "mkdir -p t/2 && printf upper > t/2/2621A && printf lower > t/2/2621a";
    let reads = "cat t/2/2621A t/2/2621a > $OUT";
    ws.write_build_file(
        "p",
        &format!(
            r#"
target(name = "files", driver = "bash", run = "{two}", out = ["t/2/2621A", "t/2/2621a"])
target(name = "folder", driver = "bash", run = "{two}", out = "t/")
target(name = "support", driver = "bash", run = "{two}; echo x > x", out = "x", support_files = "t/")
target(name = "upper", driver = "bash", run = "{two}", out = "t/2/2621A")
target(name = "lower", driver = "bash", run = "{two}", out = "t/2/2621a")
target(name = "tar", driver = "archive.create", deps = ":folder", out = "t.tar")
target(name = "untar", driver = "archive.extract", src = ":tar", strip_components = 1)

target(name = "of_files", driver = "bash", deps = ":files", run = "{reads}", out = "1")
target(name = "of_folder", driver = "bash", deps = ":folder", run = "{reads}", out = "2")
target(name = "of_support", driver = "bash", deps = ":support", run = "{reads}", out = "3")
target(name = "of_two", driver = "bash", deps = [":upper", ":lower"], run = "{reads}", out = "4")
target(name = "of_untar", driver = "bash", deps = ":untar", out = "5",
       run = "cat $(find . -name 2621A) $(find . -name 2621a) > $OUT")
# An output beside an input that differs only so.
target(name = "beside", driver = "bash", deps = ":upper", out = "t/2/2621a",
       run = "cat t/2/2621A > t/2/2621a; printf ' beside' >> t/2/2621a")
"#
        ),
    );
    // Twice: the second reads what the first stored.
    for _ in 0..2 {
        for of in ["files", "folder", "support", "two", "untar"] {
            let made = ws.run_drained(&format!("//p:of_{of}")).await;
            let made = common::artifact_string(&made.expect("two files"));
            assert!(made.contains("upperlower"), "{of}: {made}");
        }
        let made = ws.run_drained("//p:beside").await.expect("two files");
        let made = common::artifact_string(&made);
        assert!(made.contains("upper beside"), "{made}");
    }
}

/// The names come back from a remote cache too, into an empty local one.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(target_os = "macos", ignore = "a Mac refuses such names")]
async fn both_files_come_back_from_a_remote_cache_on_linux() {
    let root = hcore::fsutil::tempdir().expect("a directory");
    let remote = hcore::fsutil::tempdir().expect("a directory");
    std::fs::create_dir(root.path().join("p")).expect("the package");
    // The numbers differ on every run.
    std::fs::write(
        root.path().join("p/BUILD"),
        r#"
target(name = "two", driver = "bash", out = ["d/A", "d/a"],
       run = "mkdir -p d; printf upper$RANDOM$RANDOM > d/A; printf lower$RANDOM$RANDOM > d/a")
target(name = "use", driver = "bash", deps = ":two", out = "r", cache = False,
       run = "cat p/d/A p/d/a > $OUT || cat d/A d/a > $OUT")
"#,
    )
    .expect("the BUILD file");
    let uri = format!("file://{}", remote.path().display());
    let made = common::run_drain(&common::build_engine(root.path(), &uri), "//p:use").await;
    assert!(made.contains("upper") && made.contains("lower"), "{made}");
    let cache = heph::engine::HomeDir::for_tests(root.path()).join("cache");
    hcore::fsutil::remove_dir_all(&cache).expect("no local cache");
    let again = common::run_drain(&common::build_engine(root.path(), &uri), "//p:use").await;
    assert_eq!(made, again);
}

/// On a Mac's disk the run makes one file of the two, and heph finds it under
/// both of the declared paths.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn a_target_with_two_names_of_one_file_fails_on_a_mac() {
    let ws = workspace();
    let target = |name: &str, made: [&str; 2], more: &str| {
        let [a, b] = made;
        format!(
            r#"
target(
    name = "{name}",
    driver = "bash",
    run = "mkdir -p {name}/D && echo x > {name}/{a} && echo x > {name}/{b}",
    {more}
)
"#
        )
    };
    let clash = ["A.h", "a.h"];
    let build = [
        target("cached", clash, r#"out = ["cached/A.h", "cached/a.h"]"#),
        target(
            "uncached",
            clash,
            r#"out = ["uncached/A.h", "uncached/a.h"], cache = False"#,
        ),
        target(
            "copied",
            clash,
            r#"out = ["copied/A.h", "copied/a.h"], codegen = "copy""#,
        ),
        target(
            "groups",
            clash,
            r#"out = {"x": "groups/A.h", "y": "groups/a.h"}"#,
        ),
        target(
            "support",
            clash,
            r#"out = "support/A.h", support_files = "support/a.h""#,
        ),
        target(
            "two",
            ["D/x", "D/y"],
            r#"out = ["two/D/x", "two/D/y"], codegen = "copy""#,
        ),
    ];
    ws.write_build_file("p", &build.concat());

    let one = "the unnamed output group holds p/N/A.h and p/N/a.h,";
    for (name, holds) in [
        ("cached", one),
        ("uncached", one),
        ("copied", one),
        (
            "groups",
            r#"the target holds p/N/A.h of the output group "x" and p/N/a.h of the output group "y","#,
        ),
        (
            "support",
            "the target holds p/N/A.h of the unnamed output group and p/N/a.h of the unnamed \
             support files group,",
        ),
    ] {
        let failed = ws.run_drained(&format!("//p:{name}")).await;
        let says = format!("{:#}", failed.err().expect("a refusal"));
        let holds = holds.replace("/N/", &format!("/{name}/"));
        assert!(says.contains(&holds), "{says}");
        assert!(!common::root(&ws).join("p").join(name).exists(), "{name}");
    }
    let two = ws.run_drained("//p:two").await;
    two.expect("two files everywhere");
    assert!(common::root(&ws).join("p/two/D/x").exists());
}
