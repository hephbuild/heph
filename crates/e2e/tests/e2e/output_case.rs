//! A target whose output has two paths that are one file on a Mac fails, on
//! every system.

use crate::common;
use heph::{pluginbuildfile, pluginexec};
use std::sync::Arc;

/// On a Mac's disk the run makes one file of the two, and heph finds it under
/// both of the declared paths; on Linux there are two files.
#[tokio::test(flavor = "multi_thread")]
async fn a_target_with_two_names_of_one_file_fails() {
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("a workspace")
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .build()
        .expect("an engine");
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
