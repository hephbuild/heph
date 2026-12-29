use crate::raw_file::{hash_field, pkg_out, raw_file_response};
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse,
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
    #[spec(required)]
    text: String,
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
    text: String,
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
        let text = spec.text.trim().to_string();
        let out_rel = spec
            .out
            .unwrap_or_else(|| req.target_spec.addr.name.clone());
        let executable = spec.executable;

        let out = pkg_out(req.target_spec.addr.package.as_str(), out_rel);

        let mut h = Xxh3::new();
        h.update(req.target_spec.addr.format().as_bytes());
        hash_field(&mut h, out.as_bytes());
        h.update(&[executable as u8]);
        h.update(text.as_bytes());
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
        Ok(raw_file_response(
            def.text.as_bytes().to_vec(),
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
        req.hashin = Some(hashin);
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
        assert_eq!(def.text, "hello");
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

    /// Without a boundary after `out`, the second file's name could spell the
    /// first one's executable bit, and its text the rest.
    #[tokio::test]
    async fn test_parse_hash_tells_out_from_the_fields_after_it() {
        let hash = async |text: &str, out: &str, executable: bool| {
            let mut cfg = basic_config(text, out);
            cfg.insert("executable".to_string(), Value::Bool(executable));
            Driver
                .parse(make_parse_req("//pkg:t", cfg), &ctoken())
                .await
                .unwrap()
                .target_def
                .hash
        };
        assert_ne!(
            hash("b\0c", "a", true).await,
            hash("c", "a\u{1}b", false).await
        );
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

        let first = driver
            .run(
                make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin),
                &ctoken(),
            )
            .await
            .unwrap();
        let second = driver
            .run(
                make_run_request(&parsed.target_def, &request_id, tmp.path(), &hashin),
                &ctoken(),
            )
            .await
            .unwrap();
        assert_eq!(first.artifacts[0].hashout, second.artifacts[0].hashout);
    }

    /// The def hash and the artifact's hashout, as literals: both reach cache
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
        assert_eq!(parsed.target_def.hash, b"3be3efafd145567a");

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
        assert_eq!(res.artifacts[0].hashout, "6e4f10b6f6f80e74");
    }
}
