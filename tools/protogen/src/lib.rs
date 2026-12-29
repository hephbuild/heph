//! Reads the plugin protocol's schema: the `.proto` files under `proto/protocol`, with the
//! annotations of `proto/protocol/options.proto`, become one checked [`Protocol`].
//!
//! ```text
//! descriptor::build          the .proto files, through `buf build`, as descriptors
//!   → Protocol::read         the model; what one element cannot say is refused here
//!   → check::schema          the rules that need the whole schema
//!   → check::marks           `protocol/marks.txt` against the schema
//!   → vectors::read          what each converter does is recorded
//!   → check::merged          nothing under a number of the ledger has moved
//!   → digest::lines          the text a number's digest covers
//! ```
//!
//! [`load`] does the first six; [`seal::seal`] writes the ledger that the sixth reads. A generator
//! takes the [`Protocol`] it returns and needs no check of its own: every rule listed under
//! "Changing it" in the spec has failed by then. [`generate::checkout`] runs all of them. What they
//! write is in no commit: `gen` writes it, and [`stamp`] tells a build when it has to run again.
//!
//! What the model promises a generator is on the types in [`model`]; the short form:
//! - Elements are in the order of their numbers, messages and enums in the order of their names.
//! - [`model::Life`] says from which number an element is live, up to which, and behind which
//!   feature. An element that replaces a retired one already carries the feature it inherits.
//! - Names are without the package, nested ones with dots, exactly as the digest writes them.

mod ability;
pub mod check;
pub mod codec;
pub mod descriptor;
pub mod digest;
pub mod frozen;
pub mod generate;
#[path = "../../../crates/plugin-abi/src/ledger.rs"]
pub mod ledger;
mod line;
pub mod marks;
pub mod model;
pub mod ops;
mod place;
mod read;
pub mod reshape;
pub mod seal;
pub mod stamp;
pub mod tree;
pub mod vectors;

use anyhow::Context;
use ledger::{Exception, Ledger};
use std::path::Path;
use vectors::{REVS, Vectors};

pub use marks::Marks;
pub use model::Protocol;

/// The package of the plugin protocol's own schema.
pub const PACKAGE: &str = "heph.protocol";

/// The ledger, below the checkout.
pub const LEDGER: &str = "crates/plugin-abi/protocol/ledger.txt";
const EXCEPTIONS: &str = "crates/plugin-abi/protocol/exceptions.txt";

/// Everything that is wrong with a schema, one sentence each, starting with the element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Problems(pub Vec<String>);

impl Problems {
    pub(crate) fn add(&mut self, at: impl std::fmt::Display, what: impl std::fmt::Display) {
        self.0.push(format!("{at}: {what}"));
    }

    /// `Ok` when there is none.
    pub fn into_result(self) -> Result<(), Self> {
        if self.0.is_empty() { Ok(()) } else { Err(self) }
    }
}

impl std::fmt::Display for Problems {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("\n"))
    }
}

impl std::error::Error for Problems {}

/// The plugin protocol, as a checkout has it.
#[derive(Debug)]
pub struct Schema {
    /// What the protocol was read from, for buffa's own generator.
    pub set: Vec<u8>,
    pub protocol: Protocol,
    pub marks: Marks,
}

/// Reads the schema of a heph checkout and `protocol/marks.txt`, and checks one against the other. What
/// is merged is not looked at: [`load`] does that.
pub fn read_schema(root: &Path) -> anyhow::Result<Schema> {
    let set = descriptor::build(root, Path::new("proto/protocol"))?;
    let protocol = Protocol::read(&set, PACKAGE).context("reading the plugin protocol's schema")?;
    check::schema(&protocol).context("checking the plugin protocol's schema")?;
    let path = root.join("crates/plugin-abi/protocol/marks.txt");
    let text = read_file(&path)?;
    let marks = Marks::parse(&text).with_context(|| format!("reading {}", path.display()))?;
    check::marks(&protocol, &marks).context("checking protocol/marks.txt against the schema")?;
    Ok(Schema {
        set,
        protocol,
        marks,
    })
}

/// Reads and checks the protocol of a heph checkout, the ledger and the converters' vectors with it.
pub fn load(root: &Path) -> anyhow::Result<Schema> {
    let schema = read_schema(root)?;
    let vectors = vectors::read(&root.join(REVS), &schema.protocol)?;
    let recorded = vectors.wrong.clone().into_result();
    recorded.with_context(|| format!("checking the converters' vectors in {REVS}"))?;
    ledger_fits(root, &schema.protocol, &vectors)?;
    Ok(schema)
}

/// [`load`] for the generator: vectors may still be missing, as only the generated code can write
/// them.
pub(crate) fn load_unrecorded(root: &Path) -> anyhow::Result<Schema> {
    let schema = read_schema(root)?;
    let vectors = vectors::read(&root.join(REVS), &schema.protocol)?;
    ledger_fits(root, &schema.protocol, &vectors)?;
    Ok(schema)
}

fn ledger_fits(root: &Path, protocol: &Protocol, vectors: &Vectors) -> anyhow::Result<()> {
    let ledger = Ledger::parse(&read_file(&root.join(LEDGER))?)
        .with_context(|| format!("reading {LEDGER}"))?;
    let exceptions = Exception::parse_all(&read_file(&root.join(EXCEPTIONS))?, &ledger)
        .with_context(|| format!("reading {EXCEPTIONS}"))?;
    anyhow::ensure!(
        ledger.newest() == protocol.top,
        "the schema goes up to number {}, and {LEDGER} to {}",
        protocol.top,
        ledger.newest()
    );
    check::merged(protocol, &vectors.hashes, &ledger, &exceptions).with_context(|| {
        format!("checking {LEDGER} (for a number that is not on master yet, run `cargo run -p protogen -- seal`)")
    })
}

fn read_file(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}
