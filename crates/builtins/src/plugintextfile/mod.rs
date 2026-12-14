use crate::raw_file::{pkg_out, raw_file_response};
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, RunRequest, RunResponse,
    targetdef::{
        Output, TargetDef,
        path::{CodegenMode, Content, Path},
    },
};
use hplugin::htspec::Spec;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub const DRIVER_NAME: &str = "textfile";

/// Config for a `textfile` target. `#[derive(Spec)]` provides the parser and
/// the LSP schema.
#[derive(Spec)]
struct TextFileSpec {
    /// File contents to write (required, trimmed).
    ///
    /// Deferrable: `${read://pkg:name}` is the contents of that target's single
    /// output, so `text = "version=${read://:version}"` composes a file from a
    /// value without a `template`. `${runtime_read://…}` stamps a label kept
    /// out of the key, as in `template`'s `vars`. `${src://…}` is refused: the
    /// file is written without a sandbox, so there is no path for it to name.
    #[spec(required)]
    text: Deferred<String>,
    /// Output filename; defaults to the target name.
    #[spec(ty = ParamType::String)]
    out: Option<String>,
    /// Mark the written file executable.
    executable: bool,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(serde::Serialize)]
struct TextFileDef {
    /// As written, untrimmed: the host keys a resolved value by the raw text,
    /// so the trim happens at run, on the resolved value.
    text: Deferred<String>,
    out: String,
    executable: bool,
}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        TextFileSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = TextFileSpec::from(&req.target_spec.config).context("parse textfile config")?;
        // `${src:}` is completed only in the managed-driver layer, which this
        // in-process driver does not go through: refused where it was written,
        // instead of failing at run with a message blaming heph.
        if let Some(r) =
            hcore::template::first_ref_of(spec.text.raw(), &[hcore::template::SRC_KIND])
        {
            anyhow::bail!(
                "`{}` in `text`: the textfile driver writes without a sandbox, so there is no \
                 path for `${{src://…}}` to name. Use `${{read://…}}` for a producer's contents",
                r.raw
            );
        }
        let text = spec.text;
        let out_rel = spec
            .out
            .unwrap_or_else(|| req.target_spec.addr.name.clone());
        let executable = spec.executable;

        let out = pkg_out(req.target_spec.addr.package.as_str(), out_rel);

        let mut h = Xxh3::new();
        h.update(req.target_spec.addr.format().as_bytes());
        h.update(out.as_bytes());
        h.update(&[executable as u8]);
        // The trimmed raw text, as before the field took references: a literal
        // keeps its def hash, and a reference's text reaches it unresolved.
        h.update(text.raw().trim().as_bytes());
        let hash = format!("{:016x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(TextFileDef {
                    text,
                    out: out.clone(),
                    executable,
                }),
                outputs: vec![Output {
                    group: "".to_string(),
                    paths: vec![Path {
                        content: Content::FilePath(out),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                }],
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let def = req.target.def::<TextFileDef>();
        let text = req.resolve(&def.text).context("resolve textfile `text`")?;
        Ok(raw_file_response(
            text.trim().as_bytes().to_vec(),
            &def.out,
            def.executable,
        ))
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("run_shell not implemented for textfile driver")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::Driver as EDriver;
    use hplugin::driver::outputartifact;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn ctoken() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    fn make_parse_req(addr_str: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr(addr_str).unwrap(),
                driver: DRIVER_NAME.to_string(),
                config,
                ..Default::default()
            }),
        }
    }

    fn make_run_request<'a>(
        target: &'a TargetDef,
        request_id: &'a String,
        sandbox_dir: &std::path::Path,
        hashin: &'a str,
    ) -> RunRequest<'a, 'static> {
        let mut req = RunRequest::new(request_id, target, sandbox_dir);
        req.tree_root_path = sandbox_dir.to_path_buf();
        req.hashin = hashin;
        req
    }

    fn basic_config(text: &str, out: &str) -> HashMap<String, Value> {
        HashMap::from([
            ("text".to_string(), Value::String(text.to_string())),
            ("out".to_string(), Value::String(out.to_string())),
        ])
    }

    #[tokio::test]
    async fn test_parse_requires_text() {
        let driver = Driver;
        let cfg = HashMap::from([("out".to_string(), Value::String("bin/x".to_string()))]);
        let err = driver
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .err()
            .expect("must error");
        assert!(err.to_string().contains("text"), "{err}");
    }

    #[tokio::test]
    async fn test_parse_out_defaults_to_addr_name() {
        let driver = Driver;
        let cfg = HashMap::from([("text".to_string(), Value::String("hello".to_string()))]);
        let res = driver
            .parse(make_parse_req("//pkg:wrapper", cfg), &ctoken())
            .await
            .unwrap();
        let def = res.target_def.def::<TextFileDef>();
        assert_eq!(def.out, "pkg/wrapper");
        match &res.target_def.outputs[0].paths[0].content {
            Content::FilePath(p) => assert_eq!(p, "pkg/wrapper"),
            other => panic!("expected FilePath, got {other}"),
        }
    }

    #[tokio::test]
    async fn test_parse_unknown_key_errors() {
        let driver = Driver;
        let mut cfg = basic_config("hi", "f.txt");
        cfg.insert("bogus".to_string(), Value::String("x".into()));
        let err = driver
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .err()
            .expect("must error");
        assert!(format!("{err:#}").contains("bogus"), "{err:#}");
    }

    #[tokio::test]
    async fn test_parse_basic_outputs() {
        let driver = Driver;
        let res = driver
            .parse(
                make_parse_req("//pkg:t", basic_config("hello", "bin/wrap")),
                &ctoken(),
            )
            .await
            .unwrap();
        assert!(res.target_def.inputs.is_empty());
        assert_eq!(res.target_def.outputs.len(), 1);
        let path = &res.target_def.outputs[0].paths[0];
        match &path.content {
            Content::FilePath(p) => assert_eq!(p, "pkg/bin/wrap"),
            other => panic!("expected FilePath, got {other}"),
        }
        let def = res.target_def.def::<TextFileDef>();
        assert_eq!(def.text.raw(), "hello");
        assert_eq!(def.out, "pkg/bin/wrap");
        assert!(!def.executable);
    }

    #[tokio::test]
    async fn test_parse_hash_changes_with_text() {
        let driver = Driver;
        let a = driver
            .parse(
                make_parse_req("//pkg:t", basic_config("aaa", "f")),
                &ctoken(),
            )
            .await
            .unwrap()
            .target_def
            .hash;
        let b = driver
            .parse(
                make_parse_req("//pkg:t", basic_config("bbb", "f")),
                &ctoken(),
            )
            .await
            .unwrap()
            .target_def
            .hash;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn test_parse_hash_changes_with_executable() {
        let driver = Driver;
        let a = driver
            .parse(
                make_parse_req("//pkg:t", basic_config("hi", "f")),
                &ctoken(),
            )
            .await
            .unwrap()
            .target_def
            .hash;
        let mut cfg = basic_config("hi", "f");
        cfg.insert("executable".to_string(), Value::Bool(true));
        let b = driver
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .unwrap()
            .target_def
            .hash;
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn test_run_produces_raw_artifact() {
        let driver = Driver;
        let mut cfg = basic_config("#!/bin/bash\necho hi\n", "bin/wrap");
        cfg.insert("executable".to_string(), Value::Bool(true));
        let parsed = driver
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();
        let req = make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin);

        let res = driver.run(req, &ctoken()).await.unwrap();
        assert_eq!(res.artifacts.len(), 1);
        let a = &res.artifacts[0];
        assert_eq!(a.name, "wrap");
        assert_eq!(a.r#type, outputartifact::Type::Output);
        match &a.content {
            outputartifact::Content::Raw(raw) => {
                assert!(raw.x);
                assert_eq!(raw.path, "pkg/bin/wrap");
                assert_eq!(raw.data, b"#!/bin/bash\necho hi");
            }
            _ => panic!("expected Raw content"),
        }
    }

    #[tokio::test]
    async fn test_run_hash_stable() {
        let driver = Driver;
        let parsed = driver
            .parse(
                make_parse_req("//pkg:t", basic_config("hello", "f")),
                &ctoken(),
            )
            .await
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();

        let r1 = driver
            .run(
                make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin),
                &ctoken(),
            )
            .await
            .unwrap();
        let r2 = driver
            .run(
                make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin),
                &ctoken(),
            )
            .await
            .unwrap();
        assert_eq!(r1.artifacts[0].hashout, r2.artifacts[0].hashout);
    }

    /// The def hash and the artifact's hashout, as literals: both reach cache
    async fn parse_text(text: &str) -> anyhow::Result<ParseResponse> {
        Driver
            .parse(
                make_parse_req("//pkg:t", basic_config(text, "f")),
                &ctoken(),
            )
            .await
    }

    fn raw_data(res: &RunResponse) -> &[u8] {
        match &res.artifacts[0].content {
            outputartifact::Content::Raw(raw) => &raw.data,
            _ => panic!("expected Raw content"),
        }
    }

    #[test]
    fn the_schema_accepts_deferred_values() {
        // Without it the host refuses every reference in `text` at parse.
        assert!(Driver.schema().accepts_deferred);
    }

    /// A reference is held unresolved at parse: its text reaches the def hash
    /// (the producer's content reaches `hashin` through the host's edge), and
    /// two references hash apart.
    #[tokio::test]
    async fn a_reference_in_text_is_held_unresolved() {
        for text in [
            "version=${read://pkg:ver}",
            "version=${runtime_read://pkg:ver}",
        ] {
            let parsed = parse_text(text).await.expect(text);
            let def = parsed.target_def.def::<TextFileDef>();
            assert_eq!(def.text.raw(), text);
        }
        let a = parse_text("${read://pkg:a}").await.expect("a");
        let b = parse_text("${read://pkg:b}").await.expect("b");
        assert_ne!(a.target_def.hash, b.target_def.hash);
    }

    /// `${src:}` is only ever completed in a sandbox, and this driver has none.
    /// A shell construct that is not heph's passes through as text.
    #[tokio::test]
    async fn a_src_reference_in_text_is_refused_at_parse() {
        let err = match parse_text("bin=${src://tools:cli}").await {
            Ok(_) => panic!("a `${{src:}}` in text must not parse"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("`text`") && msg.contains("${src://tools:cli}"),
            "{msg}"
        );

        for text in ["${src:0:3}", "${HOME}/x", "pid $$"] {
            let parsed = parse_text(text).await.expect(text);
            let def = parsed.target_def.def::<TextFileDef>();
            assert_eq!(def.text.raw(), text);
        }
    }

    /// The host fills `RunRequest.deferred`, keyed by the raw text as written
    /// (untrimmed), with the whole field substituted; the driver writes that,
    /// trimmed as a literal is.
    #[tokio::test]
    async fn a_reference_is_substituted_and_trimmed_at_run() {
        let raw = "  version=${read://pkg:ver}\n";
        let parsed = parse_text(raw).await.expect("parse");

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();
        let mut req = make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin);
        req.deferred = std::collections::BTreeMap::from([(
            raw.to_string(),
            hplugin::driver::DeferredValue::Ready("  version=1.4.2\n".to_string()),
        )]);
        let res = Driver.run(req, &ctoken()).await.expect("run");
        assert_eq!(raw_data(&res), b"version=1.4.2");

        // Unresolved is a host bug, and says so rather than writing the
        // reference text as the file.
        let req = make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin);
        let err = Driver.run(req, &ctoken()).await.err().expect("unresolved");
        assert!(format!("{err:#}").contains("did not resolve"), "{err:#}");
    }

    /// `text` became a `Deferred<String>` whose raw text is kept untrimmed; the
    /// hash is still fed the trimmed text, so padding a literal keeps both the
    /// key and the bytes it had (pinned below for `"hello"`).
    #[tokio::test]
    async fn a_padded_literal_hashes_and_writes_as_before() {
        let mut cfg = basic_config(" \nhello\n ", "bin/f");
        cfg.insert("executable".to_string(), Value::Bool(true));
        let parsed = Driver
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .unwrap();
        assert_eq!(parsed.target_def.hash, b"49e7360c376e0eed");

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();
        let req = make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin);
        let res = Driver.run(req, &ctoken()).await.unwrap();
        assert_eq!(raw_data(&res), b"hello");
        assert_eq!(res.artifacts[0].hashout, "f468b8f530a4b89e");
    }

    /// keys, so a change to how either is fed (the package join, the byte
    /// order of the hashout's stream) must show up here.
    #[tokio::test]
    async fn test_hashes_are_pinned() {
        let driver = Driver;
        let mut cfg = basic_config("hello", "bin/f");
        cfg.insert("executable".to_string(), Value::Bool(true));
        let parsed = driver
            .parse(make_parse_req("//pkg:t", cfg), &ctoken())
            .await
            .unwrap();
        assert_eq!(parsed.target_def.hash, b"49e7360c376e0eed");

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();
        let res = driver
            .run(
                make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin),
                &ctoken(),
            )
            .await
            .unwrap();
        assert_eq!(res.artifacts[0].hashout, "f468b8f530a4b89e");
    }
}
