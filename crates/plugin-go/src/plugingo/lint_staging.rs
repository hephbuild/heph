//! What a module's golangci-lint config makes its `_lint-analyze` targets
//! stage beyond their sources (spec D9, D15, D18).
//!
//! - **The Go toolchain and the module's go.mod** (D15), when the config could
//!   enable a linter that reads them: gocritic (its embedded ruleguard rules
//!   type-check against `$GOROOT/src`), depguard (its default `$gostd` rule
//!   lists `$GOROOT/src`), revive (its importer reads std export data),
//!   gomodguard, gomodguard_v2 and gomoddirectives (they read go.mod and run
//!   `go env -json` / `go list -m -json`). heph-govet then pins the
//!   environment those `go` calls see.
//! - **The files the config names** (D18): gocritic's ruleguard rule files,
//!   goheader's `template-path`, and the go.mod of each local `replace` target
//!   gomodguard_v2 reads. Each is a hashed input at its workspace path, so the
//!   config's relative paths resolve the same in the sandbox.
//!
//! The match is a substring match, not golangci-lint's group resolution (I2):
//! a config that only mentions a trigger linter (a comment, a `disable:`
//! entry) stages the toolchain anyway. That over-hashes, and is the documented
//! trade (D15). The read is only an optimization of the key: heph-govet exits
//! 2 when a trigger linter runs without the toolchain staged, so a miss here
//! fails loudly instead of linting wrong.

use std::path::{Component, Path, PathBuf};

use anyhow::Context as _;

/// Linters that need the toolchain and go.mod (D15 and the layer-3
/// additions). `gomodguard` also matches `gomodguard_v2`.
const TOOLCHAIN_TRIGGERS: &[&str] = &[
    "gocritic",
    "depguard",
    "revive",
    "gomodguard",
    "gomoddirectives",
];

/// `default:` groups that enable a trigger linter without naming it.
const TRIGGER_GROUPS: &[&str] = &["all", "fast"];

/// What a module's analyze targets stage because of its config.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct LintStaging {
    /// D15: stage the Go toolchain and the module's go.mod.
    pub toolchain: bool,
    /// D18: workspace-relative paths of the files the config names, sorted
    /// and deduplicated.
    pub named_files: Vec<String>,
}

/// Whether the config text could enable a D15 trigger linter.
pub(crate) fn needs_toolchain(config: &str) -> bool {
    TOOLCHAIN_TRIGGERS.iter().any(|t| config.contains(t))
        || config.lines().any(|line| {
            let Some(rest) = line.trim().strip_prefix("default:") else {
                return false;
            };
            let value = rest.split('#').next().unwrap_or("").trim();
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            TRIGGER_GROUPS.contains(&value)
        })
}

/// Read the module's config (and go.mod, for gomodguard_v2's replaces) and
/// say what its analyze targets stage. `module_root` holds both files, and is
/// heph-govet's working directory, so a relative path resolves against it as
/// golangci-lint resolves it against the directory it runs in.
pub(crate) fn lint_staging(
    workspace_root: &Path,
    module_root: &Path,
    config_path: &Path,
) -> anyhow::Result<LintStaging> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let mut staging = LintStaging {
        toolchain: needs_toolchain(&text),
        named_files: vec![],
    };
    let names_files = ["ruleguard", "template-path", "gomodguard_v2"]
        .iter()
        .any(|k| text.contains(k));
    if !names_files {
        return Ok(staging);
    }
    let yaml: serde_yaml::Value = serde_yaml::from_str(&text)
        .with_context(|| format!("parsing {}", config_path.display()))?;
    let resolver = PathResolver {
        workspace_root,
        module_root,
        config: config_path,
    };
    let settings = get(&yaml, &["linters", "settings"]);

    if let Some(rules) = settings
        .and_then(|s| get(s, &["gocritic", "settings"]))
        .and_then(|s| get_ci(s, "ruleguard"))
        .and_then(|s| get_ci(s, "rules"))
        .and_then(serde_yaml::Value::as_str)
    {
        for pattern in rules.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let what = format!("gocritic ruleguard rules `{pattern}`");
            let abs = resolver.resolve(pattern, &what)?;
            let abs_str = abs
                .to_str()
                .with_context(|| format!("{what}: the path is not UTF-8"))?;
            let matches =
                glob::glob(abs_str).with_context(|| format!("{what}: not a valid glob pattern"))?;
            for m in matches {
                let m = m.with_context(|| format!("{what}: reading a match"))?;
                staging.named_files.push(resolver.relative(&m, &what)?);
            }
        }
    }

    if let Some(template) = settings
        .and_then(|s| get(s, &["goheader", "template-path"]))
        .and_then(serde_yaml::Value::as_str)
        .filter(|p| !p.is_empty())
    {
        let what = format!("goheader template-path `{template}`");
        let abs = resolver.resolve(template, &what)?;
        // A missing template fails in heph-govet as it does in
        // golangci-lint; a missing input would fail the build earlier, with a
        // less useful message.
        if abs.exists() {
            staging.named_files.push(resolver.relative(&abs, &what)?);
        }
    }

    if text.contains("gomodguard_v2") {
        let go_mod = module_root.join("go.mod");
        if go_mod.exists() {
            let content = std::fs::read_to_string(&go_mod)
                .with_context(|| format!("reading {}", go_mod.display()))?;
            for dir in local_replace_dirs(&content) {
                let what = format!("gomodguard_v2: go.mod replace `=> {dir}`");
                let abs = resolver.resolve(&dir, &what)?.join("go.mod");
                // `=> .` is the module's own go.mod, which D15 already stages
                // (gomodguard_v2 is a trigger).
                if abs != normalize(&go_mod) && abs.exists() {
                    staging.named_files.push(resolver.relative(&abs, &what)?);
                }
            }
        }
    }

    staging.named_files.sort();
    staging.named_files.dedup();
    Ok(staging)
}

/// A config-named path's resolution, and its refusal when it leaves the
/// workspace (D18): heph-govet refuses the same paths, so the two sides agree.
struct PathResolver<'a> {
    workspace_root: &'a Path,
    module_root: &'a Path,
    config: &'a Path,
}

impl PathResolver<'_> {
    /// `raw` with golangci-lint's `${base-path}` and `${config-path}` replaced
    /// (both the config's directory: heph's config sits at the module root and
    /// its base path is `cfg`), made absolute against the module root, and
    /// lexically normalized. An absolute path or one that leaves the workspace
    /// is refused.
    fn resolve(&self, raw: &str, what: &str) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(
            !Path::new(raw).is_absolute(),
            "{}: {what} is an absolute path; heph stages only workspace files a config \
             names. Use a path relative to the config, or `${{base-path}}/…`",
            self.config.display()
        );
        let base = self.config.parent().unwrap_or(self.module_root);
        let base = base.to_string_lossy();
        let replaced = raw
            .replace("${base-path}", &base)
            .replace("${config-path}", &base);
        let path = Path::new(&replaced);
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.module_root.join(path)
        };
        let normalized = normalize(&joined);
        anyhow::ensure!(
            normalized.starts_with(self.workspace_root),
            "{}: {what} is outside the workspace; heph stages only workspace files a \
             config names",
            self.config.display()
        );
        Ok(normalized)
    }

    /// `abs` relative to the workspace root, refusing a symlink that resolves
    /// outside it.
    fn relative(&self, abs: &Path, what: &str) -> anyhow::Result<String> {
        let real = abs
            .canonicalize()
            .with_context(|| format!("{what}: resolving {}", abs.display()))?;
        let root = self
            .workspace_root
            .canonicalize()
            .with_context(|| format!("resolving {}", self.workspace_root.display()))?;
        anyhow::ensure!(
            real.starts_with(&root),
            "{}: {what}: {} links outside the workspace; heph stages only workspace files \
             a config names",
            self.config.display(),
            abs.display()
        );
        let rel = abs
            .strip_prefix(self.workspace_root)
            .with_context(|| format!("{what}: {} is outside the workspace", abs.display()))?;
        Ok(rel.to_string_lossy().into_owned())
    }
}

/// `path` with `.` dropped and `..` applied, without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The value at `keys` under `v`, each key matched exactly.
fn get<'a>(v: &'a serde_yaml::Value, keys: &[&str]) -> Option<&'a serde_yaml::Value> {
    keys.iter().try_fold(v, |v, k| v.get(*k))
}

/// The value at `key` under `v`, matched case-insensitively, as gocritic
/// matches its checks and their params.
fn get_ci<'a>(v: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    v.as_mapping()?.iter().find_map(|(k, v)| {
        k.as_str()
            .filter(|k| k.eq_ignore_ascii_case(key))
            .map(|_| v)
    })
}

/// The local directories go.mod's `replace` directives point at: a
/// replacement with no version whose path is `.` or `..` or starts with `./`,
/// `../` or `/`, as the go command defines a local path
/// (`modfile.IsDirectoryPath`, less its Windows forms).
fn local_replace_dirs(go_mod: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in go_mod.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        let directive = if in_block {
            if line == ")" {
                in_block = false;
                continue;
            }
            line
        } else if let Some(rest) = line.strip_prefix("replace") {
            let rest = rest.trim();
            if rest == "(" {
                in_block = true;
                continue;
            }
            rest
        } else {
            continue;
        };
        let Some((_, new)) = directive.split_once("=>") else {
            continue;
        };
        let mut parts = new.split_whitespace();
        let (Some(path), None) = (parts.next(), parts.next()) else {
            continue;
        };
        let path = path.trim_matches('"');
        if matches!(path, "." | "..")
            || path.starts_with("./")
            || path.starts_with("../")
            || path.starts_with('/')
        {
            out.push(path.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_toolchain_matches_each_trigger_and_the_all_and_fast_groups() {
        for linter in [
            "gocritic",
            "depguard",
            "revive",
            "gomodguard",
            "gomodguard_v2",
            "gomoddirectives",
        ] {
            let cfg = format!("version: \"2\"\nlinters:\n  enable:\n    - {linter}\n");
            assert!(needs_toolchain(&cfg), "{linter} must stage the toolchain");
        }
        for group in ["all", "fast", "\"all\"", "'fast'", "all # every linter"] {
            let cfg = format!("version: \"2\"\nlinters:\n  default: {group}\n");
            assert!(needs_toolchain(&cfg), "default: {group}");
        }
        for cfg in [
            "version: \"2\"\n",
            "version: \"2\"\nlinters:\n  default: standard\n  enable: [misspell]\n",
            "version: \"2\"\nlinters:\n  default: none\n  enable: [errcheck]\n",
            "version: \"2\"\nlinters:\n  default: allx\n",
        ] {
            assert!(!needs_toolchain(cfg), "{cfg:?} enables no trigger linter");
        }
    }

    #[test]
    fn local_replace_dirs_are_the_versionless_local_paths() {
        let go_mod = "module m\n\nreplace a => ../a\nreplace b v1.0.0 => ./b // why\n\
                      replace c => example.com/c v1.2.3\nreplace (\n\td => /abs/d\n\
                      \te => e.example/e v0.1.0\n\tf => \"../f\"\n\tg => .\n\th => ..\n\
                      \ti => .x v1.0.0\n\tj => ..x\n)\n";
        assert_eq!(
            local_replace_dirs(go_mod),
            ["../a", "./b", "/abs/d", "../f", ".", ".."]
        );
        assert!(local_replace_dirs("module m\nrequire x v1\n").is_empty());
    }

    /// A workspace with a module at `mod/` and its config.
    fn workspace(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("mod/rules")).expect("mkdir");
        std::fs::write(dir.path().join("mod/.golangci.yml"), config).expect("config");
        std::fs::write(dir.path().join("mod/go.mod"), "module m\n").expect("go.mod");
        dir
    }

    fn staging_of(dir: &Path) -> anyhow::Result<LintStaging> {
        lint_staging(dir, &dir.join("mod"), &dir.join("mod/.golangci.yml"))
    }

    #[test]
    fn ruleguard_globs_expand_relative_to_the_config_and_base_path() {
        let dir = workspace(
            "version: \"2\"\nlinters:\n  enable: [gocritic]\n  settings:\n    gocritic:\n      \
             enabled-checks: [ruleguard]\n      settings:\n        ruleGuard:\n          \
             Rules: \"rules/*.go, ${base-path}/top.go\"\n",
        );
        for f in ["mod/rules/a.go", "mod/rules/b.go", "mod/top.go"] {
            std::fs::write(dir.path().join(f), "package gorules\n").expect("rule");
        }
        let s = staging_of(dir.path()).expect("staging");
        assert!(s.toolchain, "gocritic stages the toolchain");
        assert_eq!(
            s.named_files,
            ["mod/rules/a.go", "mod/rules/b.go", "mod/top.go"]
        );
    }

    #[test]
    fn goheader_template_and_gomodguard_v2_replace_targets_are_staged() {
        let dir = workspace(
            "version: \"2\"\nlinters:\n  enable: [goheader, gomodguard_v2]\n  settings:\n    \
             goheader:\n      template-path: ${config-path}/header.tmpl\n",
        );
        std::fs::write(dir.path().join("mod/header.tmpl"), "Copyright\n").expect("tmpl");
        std::fs::create_dir_all(dir.path().join("sib")).expect("sib");
        std::fs::write(dir.path().join("sib/go.mod"), "module sib\n").expect("sib go.mod");
        std::fs::write(
            dir.path().join("mod/go.mod"),
            "module m\nreplace sib => ../sib\nreplace gone => ../gone\n",
        )
        .expect("go.mod");
        let s = staging_of(dir.path()).expect("staging");
        assert_eq!(s.named_files, ["mod/header.tmpl", "sib/go.mod"]);
    }

    /// `=> ..` is local, as the go command reads it: unstaged, the parent
    /// module's go.mod is missing and gomodguard_v2 reports a finding
    /// golangci-lint does not, cached. `=> .` is the module's own go.mod,
    /// staged by D15 already.
    #[test]
    fn gomodguard_v2_replace_to_dot_and_dot_dot_are_local() {
        let dir = workspace("version: \"2\"\nlinters:\n  enable: [gomodguard_v2]\n");
        std::fs::write(dir.path().join("go.mod"), "module parent\n").expect("parent go.mod");
        std::fs::write(
            dir.path().join("mod/go.mod"),
            "module m\nreplace parent => ..\nreplace m2 => .\n",
        )
        .expect("go.mod");
        let s = staging_of(dir.path()).expect("staging");
        assert!(s.toolchain, "gomodguard_v2 stages the toolchain and go.mod");
        assert_eq!(s.named_files, ["go.mod"]);
    }

    #[test]
    fn a_config_without_named_files_stages_none() {
        let dir = workspace("version: \"2\"\nlinters:\n  default: standard\n");
        assert_eq!(
            staging_of(dir.path()).expect("staging"),
            LintStaging::default()
        );
    }

    #[test]
    fn paths_leaving_the_workspace_are_refused() {
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("t.tmpl"), "x").expect("outside file");
        let cases = [
            ("../../t.tmpl", "outside the workspace"),
            ("/etc/hosts", "absolute path"),
            ("rules/../../../t.tmpl", "outside the workspace"),
            ("link.tmpl", "links outside the workspace"),
        ];
        for (path, want) in cases {
            let dir = workspace(&format!(
                "version: \"2\"\nlinters:\n  settings:\n    goheader:\n      template-path: {path}\n"
            ));
            std::os::unix::fs::symlink(
                outside.path().join("t.tmpl"),
                dir.path().join("mod/link.tmpl"),
            )
            .expect("symlink");
            let err = staging_of(dir.path()).expect_err(path).to_string();
            assert!(err.contains(want), "{path}: {err}");
            assert!(err.contains("goheader template-path"), "{path}: {err}");
        }
        let dir = workspace("version: \"2\"\nlinters:\n  enable: [gomodguard_v2]\n");
        std::fs::write(
            dir.path().join("mod/go.mod"),
            "module m\nreplace x => ../../x\n",
        )
        .expect("go.mod");
        let err = staging_of(dir.path()).expect_err("replace").to_string();
        assert!(err.contains("outside the workspace"), "{err}");
    }
}
