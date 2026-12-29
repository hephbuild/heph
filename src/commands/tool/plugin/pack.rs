//! `heph tool plugin pack`: a development manifest's `local` assets
//! published beside an all-`url` manifest, ready to upload together.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use crate::engine::plugin_pack::{self, DirEncoding, PackOptions, Packed, PackedRole};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The plugin's directory, holding one `plugin.json` or
    /// `plugin-<name>.json`, or the development manifest itself
    pub dir: PathBuf,
    /// Where the published files go; default `dist` beside the manifest
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// How a directory asset is written; a file is always `zstd`
    #[arg(long, value_enum, default_value_t = EncodingArg::TarZstd)]
    pub encoding: EncodingArg,
    /// Publish this version, not the one in the development manifest
    #[arg(long)]
    pub version: Option<String>,
    /// Write absolute urls under this base instead of relative ones, for
    /// assets hosted apart from the manifest
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,
    #[command(flatten)]
    pub out_json: output::JsonArgs<PackReport>,
}

/// `--encoding`: what `pack` writes a directory as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum EncodingArg {
    #[value(name = "tar+zstd")]
    TarZstd,
    #[value(name = "tar")]
    Tar,
}

impl From<EncodingArg> for DirEncoding {
    fn from(e: EncodingArg) -> Self {
        match e {
            EncodingArg::TarZstd => Self::TarZstd,
            EncodingArg::Tar => Self::Tar,
        }
    }
}

/// `heph tool plugin pack --json`: what was published, for a release
/// script to upload and pin.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct PackReport {
    /// The plugin's name.
    name: String,
    /// The plugin's version.
    version: String,
    /// The published manifest's path, under `--out`.
    manifest: String,
    /// The published manifest's checksum, `sha256:<hex>`: what a
    /// `.hephconfig` `url:` entry pins.
    checksum: String,
    /// Every file written, assets in name and platform order, then the
    /// manifest and its `.sha256`: `{path, kind, asset, platform, encoding,
    /// checksum}`.
    files: Vec<PackFileRow>,
    /// Publisher warnings on the published manifest (plain `http`, a
    /// `requires` not checked against the library).
    warnings: Vec<String>,
}

/// One file `pack` wrote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct PackFileRow {
    /// Its path, under `--out`.
    path: String,
    /// `asset`, `manifest` or `checksum` (the manifest's `.sha256`).
    kind: String,
    /// The asset it publishes; `null` for the manifest and its checksum.
    asset: Option<String>,
    /// The asset variant's platform, `linux/amd64`; `null` for a
    /// platform-less variant and for the manifest.
    platform: Option<String>,
    /// The asset's encoding, `zstd`, `tar+zstd` or `tar`; `null` for the
    /// manifest.
    encoding: Option<String>,
    /// The file's checksum, `sha256:<hex>`; `null` for the `.sha256` file.
    checksum: Option<String>,
}

impl PackReport {
    pub fn new(p: &Packed) -> Self {
        let files = p
            .files
            .iter()
            .map(|f| {
                let path = f.path.display().to_string();
                match &f.role {
                    PackedRole::Asset {
                        name,
                        platform,
                        encoding,
                        checksum,
                    } => PackFileRow {
                        path,
                        kind: "asset".to_owned(),
                        asset: Some(name.clone()),
                        platform: platform.as_ref().map(ToString::to_string),
                        encoding: Some(encoding.as_str().to_owned()),
                        checksum: Some(checksum.clone()),
                    },
                    PackedRole::Manifest { checksum } => PackFileRow {
                        path,
                        kind: "manifest".to_owned(),
                        asset: None,
                        platform: None,
                        encoding: None,
                        checksum: Some(checksum.clone()),
                    },
                    PackedRole::Checksum => PackFileRow {
                        path,
                        kind: "checksum".to_owned(),
                        asset: None,
                        platform: None,
                        encoding: None,
                        checksum: None,
                    },
                }
            })
            .collect();
        Self {
            name: p.name.clone(),
            version: p.version.clone(),
            manifest: p.manifest.display().to_string(),
            checksum: p.checksum.clone(),
            files,
            warnings: p.warnings.clone(),
        }
    }
}

/// The options `args` asks for, the manifest found in `args.dir`.
pub fn options(args: &Args) -> anyhow::Result<(PathBuf, PackOptions)> {
    let manifest = plugin_pack::find_manifest(&args.dir)?;
    let out = match &args.out {
        Some(out) => out.clone(),
        None => manifest
            .parent()
            .map_or_else(|| PathBuf::from("dist"), |d| d.join("dist")),
    };
    Ok((
        manifest,
        PackOptions {
            out,
            dir_encoding: args.encoding.into(),
            version: args.version.clone(),
            base_url: args.base_url.clone(),
        },
    ))
}

/// [`plugin_pack::pack`], with a warning for each host of another plugin: no
/// workspace is read here, so nothing can ask that host.
pub fn pack(manifest: &Path, opts: &PackOptions) -> anyhow::Result<Packed> {
    let mut packed = plugin_pack::pack(manifest, opts)?;
    let of_heph = format!("buildfile.{}", crate::pluginbuildfile::scripted::HOST_LOCAL);
    let unknown = packed.other_hosts.iter().filter(|host| **host != of_heph);
    packed.warnings.extend(unknown.map(|host| {
        format!(
            "warning: plugin {:?}: host {host:?} is not known here, so its requires was not checked",
            packed.name
        )
    }));
    Ok(packed)
}

/// The text `pack` prints: each file written, then the upload line.
pub fn render_text(p: &Packed) -> Vec<String> {
    p.files
        .iter()
        .map(|f| display(&f.path))
        .chain(["upload these together with the manifest".to_owned()])
        .collect()
}

fn display(p: &Path) -> String {
    p.display().to_string()
}

pub fn execute(args: &Args) -> anyhow::Result<()> {
    let (manifest, opts) = options(args)?;
    let packed = pack(&manifest, &opts)?;
    {
        let mut err = std::io::stderr().lock();
        for w in &packed.warnings {
            writeln!(err, "{w}").context("writing pack's warnings")?;
        }
    }
    if args.out_json.enabled() {
        return args
            .out_json
            .record(&PackReport::new(&packed), &output::never_cancelled);
    }
    let mut out = std::io::stdout().lock();
    for line in render_text(&packed) {
        writeln!(out, "{line}").context("writing what pack wrote")?;
    }
    Ok(())
}
