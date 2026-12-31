#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The builtin `archive` plugin end to end: `archive.create` packs two
//! targets' outputs, `archive.extract` unpacks the result, and the real engine
//! stages, hashes and caches both. See `docs/ARCHIVE.md`.

use heph::{pluginarchive, pluginbuildfile, pluginexec};
use std::io::Read as _;
use std::sync::Arc;

/// The builtin `archive` plugin, registered as `register_builtin_plugins`
/// does.
pub(crate) fn archive_plugin(builder: htestkit::WorkspaceBuilder) -> htestkit::WorkspaceBuilder {
    builder.with_plugin(pluginarchive::PLUGIN_NAME, |_| {
        Ok(crate::common::archive_parts())
    })
}

/// A workspace with BUILD files, `bash` and the `archive` plugin.
fn workspace() -> anyhow::Result<htestkit::Workspace> {
    archive_plugin(
        htestkit::WorkspaceBuilder::new()?
            .with_provider(|init| {
                Box::new(pluginbuildfile::Provider::new(
                    init.root.to_path_buf(),
                    init.runtime.clone(),
                    Arc::clone(&init.functions),
                ))
            })
            .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path())),
    )
    .build()
}

/// Two producers under `p/out`, one of them an executable one directory
/// down, and a file outside it.
const PRODUCERS: &str = r##"
target(
    name = "a",
    driver = "bash",
    run = 'mkdir -p "$(dirname "$OUT")" && printf aye > "$OUT"',
    out = "out/a.txt",
)
target(
    name = "b",
    driver = "bash",
    run = 'mkdir -p "$(dirname "$OUT")" && printf "#!/bin/sh\necho bee\n" > "$OUT" && chmod +x "$OUT"',
    out = "out/sub/b.sh",
)
target(
    name = "stray",
    driver = "bash",
    run = 'printf stray > "$OUT"',
    out = "stray.txt",
)
"##;

/// Every file of a result, by path, with its contents and executable bit.
fn files(result: &heph::engine::EResult) -> Vec<(String, String, bool)> {
    files_in(&result.artifacts)
}

/// Every file of `artifacts`, as [`files`] lists a result's.
fn files_in(artifacts: &[Arc<dyn heph::hartifactcontent::Content>]) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    for artifact in artifacts {
        for entry in artifact.walk().expect("walk") {
            let entry = entry.expect("entry");
            if let heph::hartifactcontent::WalkEntryKind::File { mut data, x, .. } = entry.kind {
                let mut s = String::new();
                data.read_to_string(&mut s).expect("utf8 file");
                out.push((entry.path.to_string_lossy().into_owned(), s, x));
            }
        }
    }
    out.sort();
    out
}

/// Every symlink of a result, by path, with its target.
fn links(result: &heph::engine::EResult) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk") {
            let entry = entry.expect("entry");
            if let heph::hartifactcontent::WalkEntryKind::Symlink { target } = entry.kind {
                out.push((
                    entry.path.to_string_lossy().into_owned(),
                    target.to_string_lossy().into_owned(),
                ));
            }
        }
    }
    out.sort();
    out
}

/// The output hashes of a result, one per artifact.
fn hashouts(result: &heph::engine::EResult) -> Vec<String> {
    result
        .artifacts_meta
        .iter()
        .map(|m| m.hashout.clone())
        .collect()
}

/// `create` → `extract` gives back the producers' files, laid out by
/// `strip_prefix`/`prefix`, with their executable bit, in every format.
#[tokio::test]
async fn create_then_extract_round_trips_in_every_format() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = PRODUCERS.to_string();
    for (name, format) in [
        ("tar", "tar"),
        ("tgz", "tar.gz"),
        ("tzst", "tar.zst"),
        ("zip", "zip"),
    ] {
        build.push_str(&format!(
            r#"
target(
    name = "pack_{name}",
    driver = "archive.create",
    deps = [":a", ":b"],
    strip_prefix = "p/out",
    prefix = "tool-1.0",
    out = "pack.{format}",
)
target(
    name = "unpacked_{name}",
    driver = "archive.extract",
    src = ":pack_{name}",
    format = "{format}",
    strip_components = 1,
)
"#
        ));
    }
    ws.write_build_file("p", &build);

    for name in ["tar", "tgz", "tzst", "zip"] {
        let result = ws.run(&format!("//p:unpacked_{name}")).await?;
        let dir = format!("p/unpacked_{name}");
        assert_eq!(
            files(&result),
            vec![
                (format!("{dir}/a.txt"), "aye".to_string(), false),
                (
                    format!("{dir}/sub/b.sh"),
                    "#!/bin/sh\necho bee\n".to_string(),
                    true
                ),
            ],
            "{name}"
        );
    }
    Ok(())
}

/// An `archive.extract` with no `format` reads it off the archive: here
/// from `src`'s file name, in every format.
#[tokio::test]
async fn extract_infers_an_omitted_format() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = PRODUCERS.to_string();
    for (name, format) in [
        ("tar", "tar"),
        ("tgz", "tar.gz"),
        ("tzst", "tar.zst"),
        ("zip", "zip"),
    ] {
        build.push_str(&format!(
            r#"
target(
    name = "pack_{name}",
    driver = "archive.create",
    deps = [":a"],
    strip_prefix = "p/out",
    out = "pack.{format}",
)
target(
    name = "unpacked_{name}",
    driver = "archive.extract",
    src = ":pack_{name}",
)
"#
        ));
    }
    ws.write_build_file("p", &build);

    for name in ["tar", "tgz", "tzst", "zip"] {
        let result = ws.run(&format!("//p:unpacked_{name}")).await?;
        assert_eq!(
            files(&result),
            vec![(format!("p/unpacked_{name}/a.txt"), "aye".to_string(), false)],
            "{name}"
        );
    }
    Ok(())
}

/// A dep's directory tree, with nested files, an empty file and a relative
/// symlink, comes back from `create` → `extract` as it went in.
#[tokio::test]
async fn a_tree_with_a_symlink_and_an_empty_file_round_trips() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = r#"
target(
    name = "tree",
    driver = "bash",
    run = 'mkdir -p tree/x/y && printf deep > tree/x/y/z.txt && printf top > tree/top.txt && : > tree/x/empty && ln -s y/z.txt tree/x/link',
    out = "tree/",
)
"#
    .to_string();
    for (name, format) in [("tgz", "tar.gz"), ("zip", "zip")] {
        build.push_str(&format!(
            r#"
target(
    name = "pack_{name}",
    driver = "archive.create",
    deps = [":tree"],
    strip_prefix = "p/tree",
    out = "pack.{format}",
)
target(
    name = "unpacked_{name}",
    driver = "archive.extract",
    src = ":pack_{name}",
)
"#
        ));
    }
    ws.write_build_file("p", &build);

    for name in ["tgz", "zip"] {
        let result = ws.run(&format!("//p:unpacked_{name}")).await?;
        let dir = format!("p/unpacked_{name}");
        assert_eq!(
            files(&result),
            vec![
                (format!("{dir}/top.txt"), "top".to_string(), false),
                (format!("{dir}/x/empty"), String::new(), false),
                (format!("{dir}/x/y/z.txt"), "deep".to_string(), false),
            ],
            "{name}"
        );
        assert_eq!(
            links(&result),
            vec![(format!("{dir}/x/link"), "y/z.txt".to_string())],
            "{name}"
        );
    }
    Ok(())
}

/// A chain of 32 links goes through a whole target: extracted, packed as its
/// output, staged for a dependent and opened there. One link more, or a loop,
/// fails the extraction with a text that names the link and the limit, not
/// the packing after it.
#[tokio::test]
async fn an_archive_may_chain_32_symlinks() -> anyhow::Result<()> {
    let ws = workspace()?;
    ws.write_build_file(
        "p",
        r#"
[
    [
        target(
            name = "tar%d" % n,
            driver = "bash",
            run = 'mkdir t && printf end > t/a.txt && for i in $(seq 1 %d); do ln -s l$((i + 1)) t/l$i; done && ln -sfn a.txt t/l%d && tar -C t -cf "$OUT" .' % (n, n),
            out = "chain%d.tar" % n,
        ),
        target(name = "x%d" % n, driver = "archive.extract", src = ":tar%d" % n),
    ]
    for n in [32, 33]
]
target(
    name = "loop_tar",
    driver = "bash",
    run = 'mkdir t && ln -s m t/l && ln -s l t/m && tar -C t -cf "$OUT" l m',
    out = "loop.tar",
)
target(name = "loop", driver = "archive.extract", src = ":loop_tar")
target(
    name = "read",
    driver = "bash",
    deps = [":x32"],
    run = 'cat x32/l1 > "$OUT"',
    out = "read.txt",
)
"#,
    );

    let extracted = ws.run("//p:x32").await?;
    let links = links(&extracted);
    assert_eq!(links.len(), 32);
    assert!(links.contains(&("p/x32/l1".to_string(), "l2".to_string())));
    assert!(links.contains(&("p/x32/l32".to_string(), "a.txt".to_string())));
    let read = ws.run("//p:read").await?;
    assert_eq!(
        files(&read),
        vec![("p/read.txt".to_string(), "end".to_string(), false)]
    );

    for (addr, link) in [("//p:x33", "l1"), ("//p:loop", "l")] {
        let err = ws
            .run(addr)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("{addr} must fail"))?;
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("symlink {link:?}")) && msg.contains("more than 32 symlinks"),
            "{addr}: {msg}"
        );
    }
    Ok(())
}

/// One file reached through two deps (directly and through a group) is
/// packed once, not refused as a clash nor written twice.
#[tokio::test]
async fn a_diamond_dep_is_packed_once() -> anyhow::Result<()> {
    let ws = workspace()?;
    ws.write_build_file(
        "p",
        &format!(
            r#"{PRODUCERS}
target(name = "g", driver = "group", deps = [":a"])
target(
    name = "pack",
    driver = "archive.create",
    deps = [":a", ":g"],
    strip_prefix = "p/out",
    out = "pack.tar",
)
target(
    name = "unpacked",
    driver = "archive.extract",
    src = ":pack",
)
"#
        ),
    );
    let result = ws.run("//p:unpacked").await?;
    assert_eq!(
        files(&result),
        vec![("p/unpacked/a.txt".to_string(), "aye".to_string(), false)]
    );
    Ok(())
}

/// `out` at the path a dep's file is staged at fails the target through the
/// engine, rather than truncating the dep's file and packing that.
#[tokio::test]
async fn create_refuses_an_out_a_dep_staged() -> anyhow::Result<()> {
    let ws = workspace()?;
    ws.write_build_file(
        "p",
        &format!(
            r#"{PRODUCERS}
target(
    name = "pack",
    driver = "archive.create",
    deps = [":stray"],
    format = "tar",
    out = "stray.txt",
)
"#
        ),
    );
    let Err(err) = ws.run("//p:pack").await else {
        anyhow::bail!("an `out` a dep staged must fail");
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains("`out` \"stray.txt\" is the path a dep staged"),
        "{msg}"
    );
    Ok(())
}

/// The same deps packed in two fresh workspaces give byte-identical archives with
/// the same output hash. The caches are fresh and the producers run again at a
/// different time, so nothing about the run reaches the bytes.
#[tokio::test]
async fn create_is_reproducible_across_workspaces() -> anyhow::Result<()> {
    let build = format!(
        r#"{PRODUCERS}
target(
    name = "pack",
    driver = "archive.create",
    deps = [":a", ":b"],
    out = "pack.tar.gz",
)
"#
    );
    let mut runs = Vec::new();
    for _ in 0..2 {
        let ws = workspace()?;
        ws.write_build_file("p", &build);
        let result = ws.run("//p:pack").await?;
        runs.push((htestkit::artifact_bytes(&result), hashouts(&result)));
    }
    assert!(!runs[0].0.is_empty());
    assert_eq!(runs[0].0, runs[1].0, "archive bytes differ");
    assert_eq!(runs[0].1, runs[1].1, "output hashes differ");
    Ok(())
}

/// A packed file not under `strip_prefix` fails the target through the
/// engine, naming the file and the option.
#[tokio::test]
async fn create_refuses_a_file_outside_strip_prefix() -> anyhow::Result<()> {
    let ws = workspace()?;
    ws.write_build_file(
        "p",
        &format!(
            r#"{PRODUCERS}
target(
    name = "pack",
    driver = "archive.create",
    deps = [":a", ":stray"],
    strip_prefix = "p/out",
    out = "pack.tar",
)
"#
        ),
    );
    let Err(err) = ws.run("//p:pack").await else {
        anyhow::bail!("a file outside strip_prefix must fail");
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains("1 of the staged files is not under `strip_prefix` \"p/out\":\n  p/stray.txt"),
        "{msg}"
    );
    assert!(
        msg.contains("did you mean `strip_prefix = \"p\"`?"),
        "{msg}"
    );
    Ok(())
}

/// One binary out of an unpacked archive is a tool: `archive.extract`'s
/// output is a directory, and a `relocate` with `include` picks the binary
/// out of it.
#[tokio::test]
async fn a_file_picked_out_of_an_extracted_archive_is_a_tool() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = PRODUCERS.to_string();
    build.push_str(
        r#"
target(
    name = "pack",
    driver = "archive.create",
    deps = [":a", ":b"],
    strip_prefix = "p/out",
    out = "pack.tar.gz",
)
target(name = "unpacked", driver = "archive.extract", src = ":pack")
target(name = "b_tool", driver = "relocate", dep = ":unpacked", include = ["p/unpacked/sub/b.sh"])
target(
    name = "use",
    driver = "bash",
    run = ["b.sh > $OUT"],
    out = "out.txt",
    tools = [":b_tool"],
)
"#,
    );
    ws.write_build_file("p", &build);

    let result = ws.run("//p:use").await?;
    assert_eq!(
        files(&result),
        vec![("p/out.txt".to_string(), "bee\n".to_string(), false)]
    );
    Ok(())
}

/// An `archive.extract` used directly as a tool must hold one file when the
/// consumer runs. A one-file archive is a tool, and a two-file one fails naming
/// the extract. A `[filter]` on the reference that leaves one file makes it a
/// tool again, because the count covers only what staging places.
#[tokio::test]
async fn an_extracted_directory_is_a_tool_when_it_holds_one_file() -> anyhow::Result<()> {
    let ws = workspace()?;
    let mut build = PRODUCERS.to_string();
    build.push_str(
        r#"
target(name = "pack1", driver = "archive.create", deps = [":b"], strip_prefix = "p/out", out = "pack1.tar.gz")
target(name = "pack2", driver = "archive.create", deps = [":a", ":b"], strip_prefix = "p/out", out = "pack2.tar.gz")
target(name = "one", driver = "archive.extract", src = ":pack1")
target(name = "two", driver = "archive.extract", src = ":pack2")
[
    target(name = "use_" + n, driver = "bash", run = ["b.sh > $OUT"], out = "out.txt", tools = [t])
    for n, t in [("one", ":one"), ("two", ":two"), ("filtered", ":two[p/two/sub/b.sh]")]
]
"#,
    );
    ws.write_build_file("p", &build);

    for addr in ["//p:use_one", "//p:use_filtered"] {
        let result = ws.run(addr).await?;
        assert_eq!(
            files(&result),
            vec![("p/out.txt".to_string(), "bee\n".to_string(), false)],
            "{addr}"
        );
    }

    let err = ws
        .run("//p:use_two")
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("a two-file extract must not be a tool"))?;
    let msg = format!("{err:#}");
    assert!(
        msg.contains("tool target '//p:two' must produce exactly 1 file, found 2: p/two/a.txt, p/two/sub/b.sh"),
        "{msg}"
    );
    Ok(())
}

/// With `support_files`, `include`'s files are the output, so the extract is
/// a tool on its own. The support files are staged beside it in the tool tree
/// (`$HEPH_TOOLS_DIR/<pkg>/<out>/…`). A protoc release has this layout:
/// `bin/protoc` and `include/`. A cache hit serves the same artifacts. With
/// no `include`, or a file both lists match, it fails, naming why.
#[tokio::test]
async fn support_files_ride_beside_a_one_file_tool() -> anyhow::Result<()> {
    const SCRIPT: &str = "#!/bin/sh\ncat \"$HEPH_TOOLS_DIR/p/tool/include/a.h\"\n";
    let ws = workspace()?;
    ws.write_build_file(
        "p",
        r##"
target(
    name = "bin",
    driver = "bash",
    run = """mkdir -p "$(dirname "$OUT")" && printf '%s\\n' '#!/bin/sh' 'cat "$HEPH_TOOLS_DIR/p/tool/include/a.h"' > "$OUT" && chmod +x "$OUT" """,
    out = "out/bin/tool",
)
target(
    name = "hdr",
    driver = "bash",
    run = 'mkdir -p "$(dirname "$OUT")" && printf header > "$OUT"',
    out = "out/include/a.h",
)
target(
    name = "doc",
    driver = "bash",
    run = 'printf doc > "$OUT"',
    out = "out/README",
)
target(name = "pack", driver = "archive.create", deps = [":bin", ":hdr", ":doc"], strip_prefix = "p/out", out = "pack.zip")
target(
    name = "tool",
    driver = "archive.extract",
    src = ":pack",
    include = "bin/tool",
    support_files = "include/**",
)
target(name = "use", driver = "bash", run = ["tool > $OUT"], out = "out.txt", tools = [":tool"])
target(name = "no_include", driver = "archive.extract", src = ":pack", support_files = "**")
target(
    name = "overlap",
    driver = "archive.extract",
    src = ":pack",
    include = ["bin/tool", "include/a.h"],
    support_files = "include/**",
)
"##,
    );

    for (addr, want) in [
        ("//p:no_include", "`support_files` needs `include`"),
        (
            "//p:overlap",
            r#""include/a.h" matches both `include` and `support_files`"#,
        ),
    ] {
        let err = ws
            .run(addr)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("{addr} must fail"))?;
        let msg = format!("{err:#}");
        assert!(msg.contains(want), "{addr}: {msg}");
    }

    let tool = ws.run("//p:tool").await?;
    assert_eq!(
        files(&tool),
        vec![("p/tool/bin/tool".to_string(), SCRIPT.to_string(), true)],
        "only the binary is the output; README is not extracted"
    );
    assert_eq!(
        files_in(&tool.support_artifacts),
        vec![(
            "p/tool/include/a.h".to_string(),
            "header".to_string(),
            false
        )]
    );

    let result = ws.run("//p:use").await?;
    assert_eq!(
        files(&result),
        vec![("p/out.txt".to_string(), "header".to_string(), false)]
    );

    let again = ws.run("//p:tool").await?;
    assert_eq!(
        hashouts(&again),
        hashouts(&tool),
        "a hit serves the same artifacts"
    );
    assert_eq!(
        files_in(&again.support_artifacts),
        files_in(&tool.support_artifacts)
    );
    Ok(())
}

/// The cases `support_files` has to get right on a real release tree:
///
/// - a top-level directory stripped first (protoc's layout, matched after
///   `strip_components`);
/// - a support file beside the output in the same directory;
/// - a symlink inside one artifact, which is kept;
/// - a symlink from either artifact into the other, which the packer refuses,
///   naming the link.
///
/// A plain dependent gets the output in `$SRC` and the support files on disk.
#[tokio::test]
async fn support_files_divide_a_stripped_tree_and_refuse_links_across_it() -> anyhow::Result<()> {
    let ws = workspace()?;
    ws.write_build_file(
        "p",
        r#"
target(
    name = "tree",
    driver = "bash",
    run = 'mkdir -p tree/bin tree/include/sub && printf tool > tree/bin/tool && printf helper > tree/bin/helper && printf a > tree/include/a.h && ln -s ../a.h tree/include/sub/a.h',
    out = "tree/",
)
target(name = "pack", driver = "archive.create", deps = [":tree"], strip_prefix = "p/tree", prefix = "rel-1", out = "pack.tar.gz")
target(
    name = "split",
    driver = "archive.extract",
    src = ":pack",
    strip_components = 1,
    include = "bin/tool",
    support_files = ["include/**", "bin/helper"],
)
target(
    name = "dep",
    driver = "bash",
    deps = [":split"],
    run = 'echo "$SRC" > $OUT && d="$(dirname "$SRC")/.." && cat "$d/include/a.h" "$d/include/sub/a.h" "$d/bin/helper" >> $OUT',
    out = "dep.txt",
)
target(
    name = "out_to_support",
    driver = "bash",
    run = 'mkdir -p t/bin t/include && printf a > t/include/a.h && ln -s ../include/a.h t/bin/tool',
    out = "t/",
)
target(
    name = "support_to_out",
    driver = "bash",
    run = 'mkdir -p t/bin t/include && printf tool > t/bin/tool && ln -s ../bin/tool t/include/tool',
    out = "t/",
)
[
    [
        target(name = n + "_pack", driver = "archive.create", deps = [":" + n], strip_prefix = "p/t", out = n + ".tar"),
        target(name = n + "_x", driver = "archive.extract", src = ":" + n + "_pack", include = "bin/tool", support_files = "include/**"),
    ]
    for n in ["out_to_support", "support_to_out"]
]
"#,
    );

    let split = ws.run("//p:split").await?;
    assert_eq!(
        files(&split),
        vec![("p/split/bin/tool".to_string(), "tool".to_string(), false)],
        "`bin/helper` is a support file beside the output"
    );
    assert_eq!(
        files_in(&split.support_artifacts),
        vec![
            (
                "p/split/bin/helper".to_string(),
                "helper".to_string(),
                false
            ),
            ("p/split/include/a.h".to_string(), "a".to_string(), false),
        ]
    );

    let dep = ws.run("//p:dep").await?;
    let [(_, text, _)] = files(&dep)
        .try_into()
        .map_err(|f| anyhow::anyhow!("{f:?}"))?;
    let (src, staged) = text.split_once('\n').unwrap_or_default();
    assert!(
        src.ends_with("p/split/bin/tool") && !src.contains("include") && !src.contains("helper"),
        "$SRC names the output only: {src:?}"
    );
    assert_eq!(staged, "aahelper", "the support files are staged for a dep");

    for (addr, link) in [
        ("//p:out_to_support_x", "bin/tool"),
        ("//p:support_to_out_x", "include/tool"),
    ] {
        let err = ws
            .run(addr)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("{addr}: a link across the split must fail"))?;
        let msg = format!("{err:#}");
        assert!(
            msg.contains(
                "must be relative and resolve to a file or directory packed in the same artifact"
            ) && msg.contains(link),
            "{addr}: {msg}"
        );
    }
    Ok(())
}
