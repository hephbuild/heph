//! Which `heph-govet` the lint and format targets run.
//!
//! `heph-govet` is the `x/tools` unitchecker plus the formatter backends; its
//! source is heph's own `tools/heph-govet`. The provider's `govet` option names
//! it, as **an addr**, so the tool is an ordinary target like any other.
//!
//! - **Default**: [`GOVET_FILE`], a file of this plugin's own package. The asset
//!   `govet` is lazy: heph fetches it when something first lints or formats. It
//!   has a variant for each platform, so the address has none, and a consumer's
//!   key holds the bytes that this platform runs.
//! - **From source**: any addr that produces one executable, such as
//!   `//tools/heph-govet:build` in heph's own repo.
//!
//! A `path:` plugin may have no `heph-govet` built beside its manifest. It loads
//! and its targets can be listed all the same: only heph, when it stages the
//! file for a lint or format target, finds that it is not there and says where
//! to build it.

use anyhow::Context as _;
use hmodel::htaddr::Addr;
use hplugin::config::Options;

/// The provider option that names the tool.
pub const GOVET_OPTION: &str = "govet";
/// The plugin path of the binary. The asset, `govet`, is a directory with the
/// license, the notices and the source beside it (`tools/heph-govet/package.sh`).
const GOVET_FILE: &str = "govet/heph-govet";

/// Where a release published a `heph-govet` for download, before the plugin had
/// it: `//@heph/go/govet/<tag>:heph-govet`.
const OLD_DOWNLOADS: &str = "//@heph/go/govet/";

/// The addr that the `govet` option defaults to. A plugin made in process has no
/// recorded name, and is `go`.
pub fn default_addr() -> String {
    let plugin = plugin_sdk::plugin_name().unwrap_or_else(|| "go".to_owned());
    hmodel::htaddr::plugin_file_addr(&plugin, GOVET_FILE).format()
}

/// The `govet` option, or its default.
pub fn read_option(options: &Options) -> anyhow::Result<String> {
    let set: Option<String> = hplugin::config::decode_opt(options, "go provider", GOVET_OPTION)?;
    let Some(addr) = set else {
        return Ok(default_addr());
    };
    anyhow::ensure!(
        !addr.starts_with(OLD_DOWNLOADS),
        "go provider: `govet` is {addr:?}, and heph-govet is no longer downloaded by itself: it is \
         part of the go plugin. Remove the option to use the plugin's own, or name a target that \
         builds one from source. For another release's heph-govet, use the go plugin of that \
         release"
    );
    Ok(addr)
}

/// The addr in the `govet` option's value `addr`.
pub fn parse(addr: &str) -> anyhow::Result<Addr> {
    hmodel::htaddr::parse_addr(addr).with_context(|| {
        format!(
            "go provider: `govet` must be a target addr (got {addr:?}): omit it to use the go \
             plugin's own heph-govet, or point it at a build target like \
             \"//tools/heph-govet:build\""
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(govet: &str) -> Options {
        let mut options = Options::new();
        options.insert(GOVET_OPTION.to_owned(), govet.into());
        options
    }

    /// The default is the file of the plugin's own package, and says nothing of
    /// a platform, a release or a commit: only the asset's bytes key a consumer.
    #[test]
    fn the_default_is_the_plugins_own_file() {
        let addr = read_option(&Options::new()).expect("the default");
        assert_eq!(addr, "//@heph/plugin/go:file@path=govet/heph-govet");
        assert_eq!(parse(&addr).expect("parses").format(), addr);
    }

    #[test]
    fn a_target_built_from_source_is_taken_as_written() {
        let addr = "//tools/heph-govet:build";
        assert_eq!(read_option(&options(addr)).expect("taken"), addr);
        // Near the old address, and somebody's own.
        let own = "//@heph/go/govetted:heph-govet";
        assert_eq!(read_option(&options(own)).expect("taken"), own);
    }

    #[test]
    fn another_releases_download_says_what_to_write_instead() {
        for addr in [
            "//@heph/go/govet/v0.1.234:heph-govet",
            "//@heph/go/govet/v0.1.234:heph-govet@goarch=amd64,goos=linux",
        ] {
            let err = format!("{:#}", read_option(&options(addr)).expect_err(addr));
            assert!(err.contains(addr), "{err}");
            assert!(err.contains("Remove the option"), "{err}");
            assert!(err.contains("builds one from source"), "{err}");
        }
    }
}
