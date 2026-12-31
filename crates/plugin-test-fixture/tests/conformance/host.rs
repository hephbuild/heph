//! heph's side of a scenario: the executor that answers a provider's callbacks,
//! and the artifacts in its answers.

use crate::harness::Record;
use anyhow::Context as _;
use futures::future::BoxFuture;
use hcore::hartifactcontent::tar::{TarPacker, TarWalker};
use hcore::hartifactcontent::{Content, Origin, WalkEntry};
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::eresult::EResult;
use hplugin::provider::{ProviderExecutor, State};
use plugin_test_fixture::plain::Plain;
use plugin_test_fixture::provider::keyed;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

/// An executor that records each request and answers from data. `says` is
/// `{"note_dep" | "result": {address: null | {"error": …}}, "query" |
/// "states_under" | "states_at": reply | {"error": …}}`. `results` holds the
/// builds that succeed.
pub struct Answers {
    pub record: Record,
    pub says: Json,
    pub results: BTreeMap<String, Arc<EResult>>,
}

impl Answers {
    fn answer<T: Plain>(&self, op: &str, asked: Json, reply: Option<&Json>) -> anyhow::Result<T> {
        self.record.push(json!({"asked": op, "of": asked}));
        let reply = reply.unwrap_or(&Json::Null);
        match reply.get("error") {
            Some(e) => Err(self.record.fails(op, e)),
            None => T::from_plain(reply),
        }
    }
}

impl ProviderExecutor for Answers {
    fn note_dep<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        let says = self.says.get("note_dep").map(|s| keyed(s, &addr.format()));
        let r: anyhow::Result<Json> = self.answer("note_dep", addr.to_plain(), says);
        Box::pin(std::future::ready(r.map(|_| ())))
    }

    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        let says = self.says.get("result").map(|s| keyed(s, &addr.format()));
        let r: anyhow::Result<Json> = self.answer("result", addr.to_plain(), says);
        Box::pin(std::future::ready(r.and_then(|_| {
            let built = self.results.get(&addr.format());
            built.cloned().context("the scenario has no such build")
        })))
    }

    fn query<'a>(
        &'a self,
        m: &'a Matcher,
        extra_skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        let asked = json!({"matcher": m.to_plain(), "extra_skip": extra_skip});
        let r = self.answer("query", asked, self.says.get("query"));
        Box::pin(std::future::ready(r))
    }

    fn states_under<'a>(&'a self, prefix: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        let says = self.says.get("states_under");
        let r = self.answer("states_under", prefix.to_plain(), says);
        Box::pin(std::future::ready(r))
    }

    fn states_at<'a>(&'a self, pkg: &'a PkgBuf) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        let r = self.answer("states_at", pkg.to_plain(), self.says.get("states_at"));
        Box::pin(std::future::ready(r))
    }
}

/// An artifact in memory. With `at`, it is also in that file, as in heph's cache.
pub struct Tar {
    pub bytes: Vec<u8>,
    pub at: Option<PathBuf>,
    /// A read past the last byte fails, instead of reporting the end.
    pub breaks: bool,
    /// Its hash fails, and its size is unknown.
    pub vague: bool,
}

impl Tar {
    pub fn pack(files: TarPacker) -> anyhow::Result<Self> {
        let mut bytes = Vec::new();
        files.pack(&mut bytes).context("packing an artifact")?;
        Ok(Self {
            bytes,
            at: None,
            breaks: false,
            vague: false,
        })
    }
}

/// A reader that always fails. [`Tar`] puts it after its bytes.
struct Broken;

impl Read for Broken {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("the disk went away"))
    }
}

impl Content for Tar {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        let bytes = std::io::Cursor::new(self.bytes.clone());
        Ok(if self.breaks {
            Box::new(bytes.chain(Broken))
        } else {
            Box::new(bytes)
        })
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(TarWalker::new(self.reader()?)?))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        anyhow::ensure!(!self.vague, "nobody knows its hash");
        Ok("0123".to_owned())
    }

    fn byte_size(&self) -> Option<u64> {
        if self.vague {
            return None;
        }
        u64::try_from(self.bytes.len()).ok()
    }

    fn file_path(&self) -> Option<PathBuf> {
        self.at.clone()
    }

    /// The origin must be heph's cache, which holds archives. heph sends the bytes
    /// of an artifact unchanged only if it comes from there.
    fn origin(&self) -> Option<Origin> {
        Some(Origin::Cache {
            addr: "//p:built".to_owned(),
            revision: "1".to_owned(),
            hashout: "0123".to_owned(),
        })
    }
}
