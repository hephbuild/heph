//! The engine's listing as the BUILD-file LSP sees it (`EngineLsp`): every
//! provider answers, so a package with no BUILD file is listed with its
//! targets. The tests call it from a thread that has entered a runtime but is
//! not one of its workers, as the LSP's loop does.

use heph::engine::EngineLsp;
use heph::engine::fault_provider::{FaultProvider, Faults};
use heph::htaddr::parse_addr;
use heph::pluginexec;
use heph::pluginstatictarget::Target;
use hplugin::lsp::LspEngine as _;
use std::collections::HashMap;
use std::sync::Arc;

fn bash(addr: &str) -> Target {
    Target {
        addr: addr.to_string(),
        driver: "bash".to_string(),
        run: Some("echo ok > $OUT".to_string()),
        out: HashMap::from([(String::new(), vec!["out.txt".to_string()])]),
        ..Default::default()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

/// The listing holds what resolves, not what providers list. It leaves out a
/// candidate whose `get` says it does not exist (go's `test` in a package with
/// no tests) and one whose `get` fails. The other targets stay.
#[test]
fn engine_lists_only_targets_that_resolve() {
    let rt = runtime();
    let _rt = rt.enter();
    let provider = FaultProvider::new(
        vec![bash("//pkg:a"), bash("//pkg:b")],
        Faults {
            vanished: vec![(parse_addr("//pkg:ghost").expect("addr"), Vec::new())],
            broken: vec![parse_addr("//pkg:broken").expect("addr")],
            ..Default::default()
        },
    )
    .expect("provider");
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("workspace")
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .build()
        .expect("engine");
    let lsp = EngineLsp::new(Arc::clone(&ws.engine));

    assert_eq!(lsp.list_targets("pkg").expect("list_targets"), ["a", "b"]);
}

#[test]
fn engine_lists_a_package_with_no_build_file() {
    let rt = runtime();
    let _rt = rt.enter();
    // `//gen/x:b` before `:a`: the listing sorts.
    let provider = FaultProvider::new(
        vec![bash("//gen/x:b"), bash("//gen/x:a"), bash("//other:c")],
        Faults::default(),
    )
    .expect("provider");
    let ws = htestkit::WorkspaceBuilder::new()
        .expect("workspace")
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .build()
        .expect("engine");
    assert!(
        !ws.dir.path().join("gen/x").exists(),
        "the package has no directory, let alone a BUILD file"
    );
    let lsp = EngineLsp::new(Arc::clone(&ws.engine));

    let packages = |prefix: &str| lsp.list_packages(prefix).expect("list_packages");
    let targets = |package: &str| lsp.list_targets(package).expect("list_targets");
    assert_eq!(packages("ge"), ["gen/x"]);
    assert_eq!(packages("gen/"), ["gen/x"]);
    assert_eq!(targets("gen/x"), ["a", "b"]);
    assert!(targets("gen").is_empty(), "a package, not a prefix");
}
