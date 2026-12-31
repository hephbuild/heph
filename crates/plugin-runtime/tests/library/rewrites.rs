//! A credential that expires during a run: heph asks the plugin's presenter again, and rewrites the
//! document that the presenter merged from several credentials.

use super::*;
use anyhow::Context as _;
use hbuiltins::pluginstatictarget::Target;
use hcore::hasync::Cancellable;
use hengine::engine::credential_refresh::Timing;
use hengine::engine::engine::PluginDriver;
use hengine::engine::fault_provider::{FaultProvider, Faults};
use hplugin::credential::Material;
use hplugin::credential::source::{
    Acquired, CredentialSource, MaterialKindDecl, ProbeOutcome, SourceContext, Yield,
};
use hplugin::driver::targetdef::{CacheConfig, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse,
    CredentialMount, Driver, DriverSchema, ParseRequest, ParseResponse, RunRequest, RunResponse,
};
use serde_json::Value as Json;
use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

/// A source whose `n`th answer for `of` is the token `<of>-<n>`. The first token expires after a few
/// seconds, unless `of` is `lasting`.
#[derive(Default)]
pub(super) struct Counts(Mutex<BTreeMap<String, u32>>);

#[async_trait::async_trait]
impl CredentialSource for Counts {
    fn name(&self) -> &str {
        "counts"
    }

    async fn yields(&self, _: &Json, _: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        Ok(Yield::Fields(["token".to_owned()].into()))
    }

    async fn probe(&self, _: &dyn SourceContext, _: &Json) -> anyhow::Result<ProbeOutcome> {
        Ok(ProbeOutcome::Applies)
    }

    async fn acquire(&self, _: &dyn SourceContext, config: &Json) -> anyhow::Result<Acquired> {
        let of = config["of"].as_str().unwrap_or_default().to_owned();
        let token = {
            let mut runs = self.0.lock().expect("the counts");
            let run = runs.entry(of.clone()).or_default();
            *run += 1;
            format!("{of}-{run}")
        };
        let soon = token.ends_with("-1") && of != "lasting";
        let lives = if soon { 8 } else { 3600 };
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
        Ok(Acquired::Material(Material {
            fields: [("token".to_owned(), token)].into(),
            expires_at: Some(now.as_secs() + lives),
            ..Material::default()
        }))
    }
}

/// The driver `x.uses`. Its run passes the presented credentials of the target to `run`.
pub(super) struct Uses {
    /// The addresses of the credentials.
    pub of: &'static [&'static str],
    pub run:
        Box<dyn Fn(Vec<CredentialMount>) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
}

/// Reads the merged document until both credentials in it are renewed. Sends each state of the document
/// to `tells`.
async fn reads(tells: Sender<String>, credentials: Vec<CredentialMount>) -> anyhow::Result<()> {
    let [a, b] = &credentials[..] else {
        anyhow::bail!("it has {credentials:?}");
    };
    // Both credentials are in the same document.
    let merged = a.env.get("MERGED").context("no document")?;
    assert_eq!(b.env.get("MERGED"), Some(merged));
    let mut last = String::new();
    while last != "a-2\nb-2" {
        let now = std::fs::read_to_string(merged)?;
        if now != last {
            tells.send(now.clone())?;
            last = now;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(())
}

#[async_trait::async_trait]
impl Driver for Uses {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "uses".to_owned(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = request.target_spec.addr.clone();
        let of: Vec<String> = self.of.iter().map(|addr| (*addr).to_owned()).collect();
        let target_def = TargetDef {
            inputs: hdriver_support::credential::inputs(&of, &addr.package)?,
            addr,
            cache: CacheConfig::off(),
            hash: vec![1],
            ..Default::default()
        };
        Ok(ParseResponse { target_def })
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let target_def = request.target_def;
        Ok(ApplyTransitiveResponse { target_def })
    }

    async fn run<'a, 'io>(
        &self,
        request: RunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        (self.run)(request.credentials).await?;
        Ok(RunResponse::default())
    }

    async fn run_shell<'a, 'io>(
        &self,
        _: RunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("it has no shell")
    }
}

pub(super) fn map(entries: &[(&str, Value)]) -> Value {
    let entries = entries.iter().map(|(k, v)| ((*k).to_owned(), v.clone()));
    Value::Map(entries.collect())
}

pub(super) fn text(text: &str) -> Value {
    Value::String(text.to_owned())
}

/// A credential that comes from [`Counts`] and is presented by the presenter that `helper` names.
pub(super) fn credential(name: &str, helper: Value) -> Target {
    let config = map(&[("of", text(name))]);
    let source = map(&[("kind", text("x.counts")), ("config", config)]);
    Target {
        addr: format!("//auth:{name}"),
        driver: "auth.credential".to_owned(),
        raw_config: HashMap::from([
            ("sources".to_owned(), Value::List(vec![source])),
            ("present".to_owned(), map(&[("helper", helper)])),
        ]),
        ..Target::default()
    }
}

/// Both credentials expire at the same time. Whichever heph rewrites first, the line of the other stays
/// as it is, and a line never goes back to an old token.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewritten_document_keeps_what_the_other_credential_has_in_it() {
    let home = hcore::fsutil::tempdir().expect("heph's home");
    let mut engine = Engine::new(Config::for_tests(home.path())).expect("an engine");
    let second = Duration::from_secs(1);
    engine.set_refresh_timing(Timing {
        floor: second,
        slice: second,
    });
    let given = given("acts", home.path());
    let loaded = load(&library(), &given, Handle::current()).expect("a plugin");
    let acts = |_: &PluginInit| {
        Ok(PluginParts {
            presenters: loaded.presenters,
            ..PluginParts::default()
        })
    };
    engine.register_plugin("acts", acts).expect("the presenter");
    let (tells, told) = channel();
    let uses = Target {
        addr: "//app:uses".to_owned(),
        driver: "x.uses".to_owned(),
        ..Target::default()
    };
    let acts = map(&[("presenter", text("acts"))]);
    let targets = vec![credential("a", acts.clone()), credential("b", acts), uses];
    let x = |_: &PluginInit| {
        let driver = Uses {
            of: &["//auth:a", "//auth:b"],
            run: Box::new(move |all| reads(tells.clone(), all).boxed()),
        };
        Ok(PluginParts {
            provider: Some(Box::new(FaultProvider::new(targets, Faults::default())?)),
            drivers: vec![PluginDriver::Plain(Box::new(driver))],
            sources: vec![Arc::new(Counts::default())],
            ..PluginParts::default()
        })
    };
    engine.register_plugin("x", x).expect("heph's own half");
    let engine = Arc::new(engine);

    let addr = parse_addr("//app:uses").expect("an address");
    let state = engine.new_state();
    let all = ResultOptions::default();
    let run = engine.result_addr(state.clone(), &addr, OutputMatcher::All, &all);
    let run = tokio::time::timeout(LONG, run).await;
    let states: Vec<String> = told.try_iter().collect();
    let run = run.unwrap_or_else(|_| panic!("it is not rewritten: {states:?}"));
    if let Err(why) = run {
        panic!("{why:#}: {:?}", state.take_failures());
    }
    // heph rewrites the lines one after the other, or both at once.
    let between = match &states[..] {
        [first, .., last] => {
            assert_eq!((&**first, &**last), ("a-1\nb-1", "a-2\nb-2"));
            &states[1..states.len() - 1]
        }
        _ => panic!("{states:?}"),
    };
    assert!(between.len() <= 1, "{states:?}");
    let one = between.iter().all(|s| s == "a-2\nb-1" || s == "a-1\nb-2");
    assert!(one, "{states:?}");
}
