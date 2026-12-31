//! The published builds of `fixtures/plugins.lock`, and the workspace that `old_plugins` and
//! `old_hephs` run with them.
//!
//! The lock has one file per line, `r<N> <url> sha256=<hex>`: a file of the first release whose
//! newest protocol number is N. Lines are only ever added (`scripts/protocol-frozen.sh`). How to
//! pin the next one: `docs/PLUGIN_PROTOCOL.md`, "Pinning a published build".

use super::{Dist, RUN_DEADLINE, Workspace, describe, host_go, host_os_arch, wait_output};
use anyhow::{Context as _, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LOCK: &str = include_str!("../../fixtures/plugins.lock");

/// Where a pinned file may come from: what CI on `master` publishes.
const RELEASES: &str = "https://github.com/hephbuild/heph-artifacts-v1/releases/download/";

/// What is pinned of each number: heph itself, and these plugins. The lock's own test holds the
/// lock to it, so a number that is pinned and that no test runs fails there.
pub const PINNED: &[(u32, &[&str])] = &[(1, &["gh", "go"])];

/// Every platform heph has, in the spelling of the published files.
pub const PLATFORMS: [(&str, &str); 3] =
    [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub number: u32,
    pub url: String,
    pub sha256: String,
}

impl Pin {
    fn parse(line: &str) -> Result<Self> {
        let parts: Vec<&str> = line.split(' ').collect();
        let &[number, url, sha256] = parts.as_slice() else {
            anyhow::bail!("not `r<N> <url> sha256=<hex>`");
        };
        let number = number
            .strip_prefix('r')
            .and_then(|n| n.parse().ok())
            .context("does not start with `r<N>`")?;
        let path = url
            .strip_prefix(RELEASES)
            .with_context(|| format!("the url is not below {RELEASES}"))?;
        anyhow::ensure!(
            path.split('/').count() == 2 && path.split('/').all(|part| !part.is_empty()),
            "the url is not `{RELEASES}<version>/<file>`"
        );
        let sha256 = sha256
            .strip_prefix("sha256=")
            .filter(|hex| hex.len() == 64)
            .filter(|hex| hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .context("does not end with `sha256=` and 64 lowercase hex digits")?;
        Ok(Self {
            number,
            url: url.to_owned(),
            sha256: sha256.to_owned(),
        })
    }

    /// The name it was published under.
    pub fn file(&self) -> &str {
        self.url.rsplit('/').next().unwrap_or_default()
    }

    /// The version of heph that it is a file of.
    pub fn release(&self) -> &str {
        self.url.rsplit('/').nth(1).unwrap_or_default()
    }

    /// Its path in the suite's cache folder, where it is downloaded once. Its bytes are the pinned
    /// ones whenever this is `Ok`, also when it was there already.
    fn fetch(&self) -> Result<PathBuf> {
        // Of cargo, for the integration tests of this workspace: below `target/`, so it outlives a
        // run and goes with the worktree.
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("plugins-lock")
            .join(&self.sha256);
        let path = dir.join(self.file());
        if path.is_file() {
            self.check(&path)?;
            return Ok(path);
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        // Beside where it goes, then moved: two tests may want one file at once.
        let part = tempfile::NamedTempFile::new_in(&dir).context("create a file to download to")?;
        let curl = Command::new("curl")
            .args(["-fsSL", "--retry", "5", "--retry-all-errors"])
            .args(["--connect-timeout", "20", "--max-time", "240", "-o"])
            .arg(part.path())
            .arg(&self.url)
            .stdin(Stdio::null())
            .output()
            .context("run curl, which downloads the pinned builds")?;
        anyhow::ensure!(
            curl.status.success(),
            "a pinned build could not be downloaded. This test needs the network, or the file in {}\n{}\n{}",
            dir.display(),
            self.url,
            describe(&curl)
        );
        self.check(part.path())?;
        part.persist(&path)
            .with_context(|| format!("move the download to {}", path.display()))?;
        Ok(path)
    }

    fn check(&self, path: &Path) -> Result<()> {
        let got = super::sha256_file(path)?;
        anyhow::ensure!(
            got == format!("sha256:{}", self.sha256),
            "{} is not the build that was pinned: fixtures/plugins.lock has sha256:{}, and {} has \
             {got}",
            self.url,
            self.sha256,
            path.display()
        );
        Ok(())
    }
}

/// The lines of a lock. One that is not a pin is an error, never left out.
pub fn parse(lock: &str) -> Result<Vec<Pin>> {
    lock.lines()
        .zip(1..)
        .map(|(line, at)| Pin::parse(line).with_context(|| format!("plugins.lock:{at}: `{line}`")))
        .collect()
}

pub fn lock() -> Result<Vec<Pin>> {
    parse(LOCK)
}

/// The files that are pinned of a number, by the names of [`PINNED`].
pub fn files_of(plugins: &[&str]) -> Vec<String> {
    let mut files: Vec<String> = plugins.iter().map(|p| format!("plugin-{p}.json")).collect();
    for (os, arch) in PLATFORMS {
        files.push(format!("heph_{os}_{arch}.zst"));
        files.extend(plugins.iter().map(|p| lib_file(p, os, arch)));
    }
    files.sort();
    files
}

fn lib_file(plugin: &str, os: &str, arch: &str) -> String {
    format!("plugin-{plugin}-lib_{os}_{arch}.zst")
}

fn fetch(number: u32, file: &str) -> Result<PathBuf> {
    lock()?
        .iter()
        .find(|pin| pin.number == number && pin.file() == file)
        .with_context(|| format!("plugins.lock pins no {file} of number {number}"))?
        .fetch()
}

/// The plugins that are pinned of a number. None is an error, so that a test of a number that
/// nothing is pinned of can't pass.
pub fn plugins(number: u32) -> Result<&'static [&'static str]> {
    PINNED
        .iter()
        .find(|(n, _)| *n == number)
        .map(|(_, plugins)| *plugins)
        .filter(|plugins| !plugins.is_empty())
        .with_context(|| format!("no plugin is pinned of number {number}"))
}

/// Puts the published manifest of a pinned plugin into `dir`, as it is, with this platform's
/// library beside it. heph checks the library against the manifest.
pub fn place_plugin(number: u32, plugin: &str, dir: &Path) -> Result<PathBuf> {
    let (os, arch) = host_os_arch();
    let mut placed = Vec::new();
    for file in [format!("plugin-{plugin}.json"), lib_file(plugin, os, arch)] {
        let to = dir.join(&file);
        // Never a link: a test that writes to it would change the cache folder.
        std::fs::copy(fetch(number, &file)?, &to)
            .with_context(|| format!("place {}", to.display()))?;
        placed.push(to);
    }
    Ok(placed.swap_remove(0))
}

/// The pinned heph of a number, ready to run, in `dir`.
pub fn place_heph(number: u32, dir: &Path) -> Result<Dist> {
    use std::os::unix::fs::PermissionsExt as _;
    let (os, arch) = host_os_arch();
    let packed = std::fs::File::open(fetch(number, &format!("heph_{os}_{arch}.zst"))?)
        .context("open the pinned heph")?;
    let to = dir.join("heph");
    let mut heph = std::fs::File::create(&to).context("create the pinned heph")?;
    zstd::stream::copy_decode(packed, &mut heph).context("unpack the pinned heph")?;
    heph.set_permissions(std::fs::Permissions::from_mode(0o755))
        .context("make the pinned heph executable")?;
    Ok(Dist::at(dir.to_owned()))
}

/// The targets of the workspace that a pinned plugin runs or stands behind, with what the plugin
/// does for each.
fn targets(plugin: &str) -> Result<&'static [&'static str]> {
    Ok(match plugin {
        // A driver; a credential's presentation, which a target of heph's own driver gets.
        "gh" => &["//gh:url", "//gh:presented"],
        // A provider that finds the package, and the drivers behind its target.
        "go" => &["//lib:build_lib@v=host"],
        other => anyhow::bail!("there is no target for the pinned plugin {other}"),
    })
}

/// What a plugin did in the workspace: all that must be the same with every build of it.
#[derive(Debug, PartialEq, Eq)]
pub struct Observed {
    /// Of each target, its input and its output hashes.
    pub keys: BTreeMap<&'static str, (String, String)>,
    /// Of each target, its files with their content.
    pub outputs: BTreeMap<&'static str, BTreeMap<PathBuf, Vec<u8>>>,
    /// The drivers of the targets that a function of the plugin declares.
    pub declared: Vec<String>,
}

/// One plugin in a workspace of its own.
pub struct Fixture<'a> {
    pub ws: Workspace,
    heph: &'a Dist,
    plugin: &'a str,
    protocol_max: Option<u32>,
}

impl<'a> Fixture<'a> {
    /// `place` puts the plugin's manifest into the folder it is given.
    pub fn new(
        heph: &'a Dist,
        plugin: &'a str,
        place: impl FnOnce(&Path) -> Result<PathBuf>,
    ) -> Result<Self> {
        let ws = Workspace::new()?;
        let manifest = place(ws.root())?;
        let options = match plugin {
            "gh" => "      hook:\n        enable: true\n",
            "go" => "      gotool: \"//tools:go\"\n",
            other => anyhow::bail!("there are no options for the pinned plugin {other}"),
        };
        ws.config(&format!(
            "{}  - path: {}\n    options:\n{options}",
            super::BASE_CONFIG,
            manifest.display()
        ))?;
        match plugin {
            "gh" => write_gh(&ws)?,
            _ => write_go(&ws)?,
        }
        Ok(Self {
            ws,
            heph,
            plugin,
            protocol_max: None,
        })
    }

    /// heph speaks no number above `max`, so what came after it is off: a new build of a plugin
    /// can then be compared with one that has `max` as its newest.
    pub fn protocol_max(mut self, max: u32) -> Self {
        self.protocol_max = Some(max);
        self
    }

    pub fn run(&self, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = self.ws.cmd(self.heph, args);
        super::clear_actions_env(&mut cmd);
        if let Some(max) = self.protocol_max {
            cmd.env("HEPH_PROTOCOL_MAX", max.to_string());
        }
        let child = cmd
            .env("HEPH_NO_SESSION", "1")
            .env("GITHUB_STEP_SUMMARY", self.summary())
            .env("PINNED_TOKEN", "t")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawn heph {}", args.join(" ")))?;
        wait_output(child, RUN_DEADLINE)
    }

    fn summary(&self) -> PathBuf {
        self.ws.root().join("summary.md")
    }

    fn ok(&self, args: &[&str]) -> Result<String> {
        let out = self.run(args)?;
        anyhow::ensure!(
            out.status.success(),
            "heph {} with the plugin {}: {}",
            args.join(" "),
            self.plugin,
            describe(&out)
        );
        String::from_utf8(out.stdout).context("heph's stdout is not UTF-8")
    }

    /// `outcome` of each record of `heph run --json`.
    fn outcomes(&self, target: &str) -> Result<Vec<String>> {
        let out = self.ok(&["run", "--json", target])?;
        let records: Vec<serde_json::Value> = serde_json::from_str(&out)
            .with_context(|| format!("the records of {target}: {out}"))?;
        let outcomes: Option<Vec<String>> = records
            .iter()
            .map(|r| r.get("outcome")?.as_str().map(str::to_owned))
            .collect();
        outcomes
            .filter(|all| !all.is_empty())
            .with_context(|| format!("no outcome of {target} in {out}"))
    }

    /// Builds the plugin's targets, checks that the first run runs and that a second one is a cache
    /// hit, and gives what there is to compare.
    pub fn observe(&self) -> Result<Observed> {
        let mut seen = Observed {
            keys: BTreeMap::new(),
            outputs: BTreeMap::new(),
            declared: Vec::new(),
        };
        for &target in targets(self.plugin)? {
            let first = self.outcomes(target)?;
            anyhow::ensure!(first.contains(&"ran".to_owned()), "{target}: {first:?}");
            let second = self.outcomes(target)?;
            // `gh.asset_url` never keeps its result.
            let kept = target != "//gh:url";
            anyhow::ensure!(
                !kept || second.iter().all(|outcome| outcome == "cached"),
                "{target}: a second run is no cache hit: {second:?}"
            );
            let hashes = (
                self.ok(&["inspect", "hashin", target])?,
                self.ok(&["inspect", "hashout", target])?,
            );
            anyhow::ensure!(!hashes.0.is_empty() && !hashes.1.is_empty(), "{hashes:?}");
            seen.keys.insert(target, hashes);
            let dir = tempfile::tempdir().context("a folder for the outputs")?;
            let to = dir.path().to_str().context("the tempdir is not UTF-8")?;
            self.ok(&["run", target, "--copy-out", to])?;
            seen.outputs.insert(target, contents(dir.path())?);
        }
        match self.plugin {
            "gh" => {
                for target in ["//gh:tool", "//gh:tool_archive"] {
                    let spec: serde_json::Value =
                        serde_json::from_str(&self.ok(&["inspect", "spec", target])?)?;
                    let driver = spec.pointer("/spec/driver").and_then(|d| d.as_str());
                    seen.declared
                        .push(driver.context("a spec without a driver")?.to_owned());
                }
                let texts = [text(&seen, "//gh:url"), text(&seen, "//gh:presented")];
                anyhow::ensure!(
                    seen.declared == ["archive.extract", "http_fetch"]
                        && texts
                            == [
                                ["https://api.example.com/repos/o/r/releases/assets/7"],
                                ["1 credential.https://example.com.helper"],
                            ],
                    "the plugin gave {:?} and {texts:?}",
                    seen.declared
                );
                // The hook heard of the run and wrote its report.
                anyhow::ensure!(self.summary().is_file(), "the plugin's hook wrote nothing");
            }
            _ => {
                let files: Vec<_> = seen
                    .outputs
                    .values()
                    .flat_map(BTreeMap::iter)
                    .filter(|(_, bytes)| !bytes.is_empty())
                    .map(|(path, _)| path.extension().unwrap_or_default())
                    .collect();
                anyhow::ensure!(
                    files == ["a", "x"],
                    "not a compiled package and its export data: {files:?}"
                );
            }
        }
        Ok(seen)
    }
}

/// The content of `target`'s files, without the newlines around it.
fn text(seen: &Observed, target: &str) -> Vec<String> {
    let files = seen.outputs.get(target).into_iter().flatten();
    files
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).trim().to_owned())
        .collect()
}

/// Every file below `dir`, by its path there.
fn contents(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    super::walk_files(dir)
        .into_iter()
        .map(|file| {
            let bytes = std::fs::read(&file).with_context(|| format!("read {}", file.display()))?;
            Ok((file.strip_prefix(dir)?.to_owned(), bytes))
        })
        .collect()
}

/// Nothing here is on the network: the release is a text file, and nothing asks for the token.
fn write_gh(ws: &Workspace) -> Result<()> {
    ws.write(
        "gh/BUILD",
        r#"
target(
    name = "release",
    driver = "textfile",
    text = '{"assets": [{"name": "t.tar.gz", "url": "https://api.example.com/repos/o/r/releases/assets/7"}]}',
    out = "release.json",
)
target(
    name = "url",
    driver = "gh.asset_url",
    src = ":release",
    asset = "t.tar.gz",
    api = "https://api.example.com",
)

target(
    name = "git",
    driver = "auth.credential",
    sources = [heph.auth.env(["PINNED_TOKEN"], kind = "bearer")],
    present = heph.gh.git(["example.com"]),
)
target(
    name = "presented",
    driver = "bash",
    credentials = [":git"],
    run = 'echo "$GIT_CONFIG_COUNT $GIT_CONFIG_KEY_0" > $OUT',
    out = "presented",
)

heph.gh.release_asset(name = "tool", repo = "o/r", tag = "v1", asset = "t.tar.gz", extract = True)
"#,
    )
}

/// A package without imports, so that nothing of Go's standard library is compiled. The toolchain
/// is a launcher of the host's Go, which CI's devenv shell provides.
fn write_go(ws: &Workspace) -> Result<()> {
    let go = host_go().context("go is not on PATH; the devenv shell provides it")?;
    let (goos, goarch) = host_os_arch();
    ws.write(
        "tools/BUILD",
        &format!(
            r#"target(
    name = "go",
    driver = "bash",
    run = ["mkdir -p bin", "printf '#!/bin/sh\nexec \"%s\" \"$@\"\n' '{}' > bin/go", "chmod +x bin/go"],
    out = "bin/go",
)
"#,
            go.display()
        ),
    )?;
    ws.write(
        "BUILD",
        &format!(
            "provider_state(provider = \"go\", variants = {{\"host\": {{\"goos\": \"{goos}\", \"goarch\": \"{goarch}\"}}}})\n"
        ),
    )?;
    ws.write("go.mod", "module example.com/pinned\n\ngo 1.21\n")?;
    ws.write(
        "lib/lib.go",
        "package lib\n\nfunc Answer() int { return 42 }\n",
    )
}
