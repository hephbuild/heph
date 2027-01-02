//! The commands of the builtin `nix` driver get the CAs added to this machine, and
//! no key or output depends on them.
//!
//! nix is a shell script that writes down its environment, so nothing here needs nix.
//! `execrunner`'s `machine` tests what is in the bundle.
//!
//! A separate binary, not a module of `tests/e2e`: the driver reads the environment
//! of this process, which each test sets.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use heph::commands::bootstrap;
use heph::engine::execrunner_host::NetworkOutcome;
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use hexecrunner::machine::certs::{parse, read_source};
use hexecrunner::machine::settings::{MachineConfig, Mode};
use hexecrunner::machine::store::{OsCas, OsStore};
use htestkit::{WorkspaceBuilder, output_facts};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tls_testkit::rsa_ca_pem;

/// Held by every test: each sets the environment of this process.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const NIX_VAR: &str = "NIX_SSL_CERT_FILE";

/// The CA variables that the driver passes to nix. A developer's shell can set them.
const PASSED: [&str; 4] = [NIX_VAR, "SSL_CERT_FILE", "SSL_CERT_DIR", "CURL_CA_BUNDLE"];

/// The ref is a branch, so the key of `top` has the content of `env`'s output. A CA
/// setting in that output would change the key of `top`.
const BUILD: &str = r#"
target(name = "env", driver = "nix", nixpkgs = "github:NixOS/nixpkgs/nixos-unstable",
       packages = ["pkgs.greet"], programs = ["greet"])
target(name = "top", driver = "bash", tools = [":env"], run = "greet > $OUT", out = "t.txt")
"#;

#[derive(Clone)]
struct Store(OsCas);

impl OsStore for Store {
    fn read(&self) -> anyhow::Result<OsCas> {
        Ok(self.0.clone())
    }
}

/// A machine with a stand-in for nix and one public CA.
struct Machine {
    dir: tempfile::TempDir,
    public: String,
}

/// What must be the same with every CA, or none.
#[derive(Debug, PartialEq)]
struct Same {
    /// The def hash, the key, and the hashes and bytes of the outputs, first of `env`
    /// and then of `top`.
    targets: Vec<(Vec<u8>, String, BTreeMap<String, String>)>,
}

/// What came of one build.
struct Got {
    /// The environment of `nix flake metadata`, then that of `nix build`.
    commands: [BTreeMap<String, String>; 2],
    same: Same,
    /// Whether `heph inspect network` says that `env` gets a bundle.
    reported: bool,
    /// Has the bundle, so it must outlive the checks.
    _ws: htestkit::Workspace,
}

impl Machine {
    fn new() -> anyhow::Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().display();
        let store = dir.path().join("store/bin");
        std::fs::create_dir_all(&store)?;
        std::fs::create_dir_all(dir.path().join("bin"))?;
        hcore::fsutil::write_executable(&store.join("greet"), b"#!/bin/sh\necho hello\n")?;
        let nix = format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *'flake metadata'*) env > '{root}/metadata.env'\n\
               echo '{{\"url\":\"github:NixOS/nixpkgs/0123456789abcdef0123456789abcdef01234567\"}}' ;;\n\
             *) env > '{root}/build.env'; echo '{root}/store' ;;\n\
             esac\n"
        );
        hcore::fsutil::write_executable(&dir.path().join("bin/nix"), nix.as_bytes())?;
        Ok(Self {
            public: rsa_ca_pem("public")?,
            dir,
        })
    }

    /// Build in a new workspace, on this machine with the CA `added`, by a heph whose
    /// environment has only the CA variables `vars`. The caller holds [`ENV_LOCK`].
    async fn build(&self, added: Option<&str>, vars: &[(&str, &str)]) -> anyhow::Result<Got> {
        let path = format!("{}:/usr/bin:/bin", self.dir.path().join("bin").display());
        for name in PASSED {
            // SAFETY: nextest runs each test in a process of its own, and under `cargo
            // test` every test of this binary holds `ENV_LOCK`.
            unsafe { std::env::remove_var(name) };
        }
        for (name, value) in [("PATH", path.as_str())].iter().chain(vars) {
            // SAFETY: as above.
            unsafe { std::env::set_var(name, value) };
        }
        let certs = |pem: &str| parse(pem.as_bytes());
        let mut cas = OsCas {
            public: certs(&self.public)?.into_iter().collect(),
            ..OsCas::default()
        };
        if let Some(added) = added {
            cas.added = certs(added)?.into_iter().collect();
        }
        let machine = MachineConfig {
            mode: Mode::Auto,
            store: Arc::new(Store(cas)),
            env: vars.iter().map(|(k, v)| (k.into(), v.into())).collect(),
            ..MachineConfig::default()
        };
        let home = self.dir.path().join("home");
        let ws = WorkspaceBuilder::new()?
            .with_machine(machine)
            .with_provider(|init| {
                Box::new(pluginbuildfile::Provider::new(
                    init.root.to_path_buf(),
                    init.runtime.clone(),
                    Arc::clone(&init.functions),
                ))
            })
            .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .with_engine(move |e| {
                bootstrap::register_builtin_plugins(e, &home).expect("the builtin plugins");
            })
            .build()?;
        ws.write_build_file("pkg", BUILD);

        let mut targets = Vec::new();
        for name in ["//pkg:env", "//pkg:top"] {
            let addr = parse_addr(name)?;
            let result = ws.run_drained(name).await?;
            let outputs = output_facts(&ws.engine, &addr, &result)?;
            let rs = ws.engine.new_state();
            let def = Arc::clone(&ws.engine).get_def(rs, &addr).await?;
            let rs = ws.engine.new_state();
            let key = Arc::clone(&ws.engine).meta(rs, &addr).await?.hashin;
            targets.push((def.target_def.hash.clone(), key, outputs));
        }
        let rs = ws.engine.new_state();
        let env = parse_addr("//pkg:env")?;
        let report = ws.engine.network_report(Some((&rs, &env))).await?;
        Ok(Got {
            commands: [self.written("metadata.env")?, self.written("build.env")?],
            same: Same { targets },
            reported: matches!(report.outcome, NetworkOutcome::Bundle(_)),
            _ws: ws,
        })
    }

    /// The environment that the stand-in wrote to `file`. Removes the file, so that
    /// the next build cannot pass with this one's.
    fn written(&self, file: &str) -> anyhow::Result<BTreeMap<String, String>> {
        let path = self.dir.path().join(file);
        let text = std::fs::read_to_string(&path)?;
        std::fs::remove_file(path)?;
        let pairs = text.lines().filter_map(|line| line.split_once('='));
        Ok(pairs.map(|(k, v)| (k.into(), v.into())).collect())
    }
}

/// The bundle has another path and other CAs on each machine, and some machines have
/// none. An output or a key with any of it would be another one on each machine.
///
/// The installers of nix set the variable in every shell. So nix would never trust an
/// added CA if the value of the host stayed.
#[tokio::test(flavor = "multi_thread")]
async fn nix_gets_the_added_cas_and_no_key_or_output_has_them() -> anyhow::Result<()> {
    let _env = ENV_LOCK.lock().await;
    let machine = Machine::new()?;
    let installers = [(NIX_VAR, "/installed/by/nix.pem")];
    let without = machine.build(None, &[]).await?;
    for outputs in without.same.targets.iter().map(|(_, _, outputs)| outputs) {
        assert!(!outputs.is_empty(), "nothing to compare");
    }
    let mut bundles = Vec::new();
    for (added, vars) in [
        (rsa_ca_pem("one")?, &[][..]),
        (rsa_ca_pem("another")?, &installers),
    ] {
        let got = machine.build(Some(&added), vars).await?;
        let [metadata, build] = &got.commands;
        let bundle = metadata.get(NIX_VAR).expect("a value for nix");
        for command in [metadata, build] {
            assert_eq!(command.get(NIX_VAR), Some(bundle));
            assert_eq!(command.get("SSL_CERT_FILE"), Some(bundle));
        }
        let trusted = read_source(Path::new(bundle))?;
        for ca in [&added, &machine.public] {
            for cert in parse(ca.as_bytes())? {
                assert!(trusted.contains(&cert), "{bundle} misses a CA");
            }
        }
        assert_eq!(got.same, without.same, "{vars:?}");
        assert!(got.reported);
        bundles.push(trusted);
    }
    assert_ne!(bundles[0], bundles[1], "the CAs did not change");
    Ok(())
}

/// Without a CA to add, nix uses the CAs that it uses without heph: its own, or those
/// that the host's variables name.
#[tokio::test(flavor = "multi_thread")]
async fn with_nothing_to_add_nix_keeps_the_cas_of_the_host() -> anyhow::Result<()> {
    let _env = ENV_LOCK.lock().await;
    let machine = Machine::new()?;
    let without = machine.build(None, &[]).await?;
    for command in &without.commands {
        assert!(PASSED.iter().all(|name| !command.contains_key(*name)));
    }
    assert!(!without.reported);

    let vars = [(NIX_VAR, "/host/nix.pem")];
    let got = machine.build(None, &vars).await?;
    for command in &got.commands {
        let passed = PASSED.iter().filter_map(|k| Some((*k, command.get(*k)?)));
        let passed: Vec<_> = passed.map(|(k, v)| (k, v.as_str())).collect();
        assert_eq!(passed, vars);
    }
    assert_eq!(got.same, without.same);
    Ok(())
}
