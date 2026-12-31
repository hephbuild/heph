//! The [`StoreKey`] that names a stored asset. It is the hash of a canonical,
//! length-prefixed preimage, which holds the `(encoding, executable, checksum)`
//! of the asset's [`Variant`] and the unpack version of each decoder that the
//! encoding runs.
//!
//! Neither the url nor the asset's name is in the key. So the same bytes are
//! stored once under any name, and a mirror that moves causes no new fetch.

use archive::decode::{Decoder, Encoding};
use sha2::Digest as _;

/// The unpack version of the `zstd` decoder. Raise it when a change to the
/// decoder, a normalization or a limit changes the bytes that a `zstd` or
/// `tar+zstd` asset unpacks to. `unpack_version_golden` pins it.
pub const ZSTD_UNPACK_VERSION: u32 = 1;
/// The unpack version of the `gzip` decoder (`gzip`, `tar+gzip`).
pub const GZIP_UNPACK_VERSION: u32 = 1;
/// The unpack version of the `tar` decoder (`tar`, `tar+zstd`, `tar+gzip`).
pub const TAR_UNPACK_VERSION: u32 = 1;
/// The unpack version of the `zip` decoder.
pub const ZIP_UNPACK_VERSION: u32 = 1;

/// The current unpack version of `decoder`. Each decoder has its own version,
/// so a change to one does not move the keys of assets that do not use it.
pub fn unpack_version(decoder: Decoder) -> u32 {
    match decoder {
        Decoder::Zstd => ZSTD_UNPACK_VERSION,
        Decoder::Gzip => GZIP_UNPACK_VERSION,
        Decoder::Tar => TAR_UNPACK_VERSION,
        Decoder::Zip => ZIP_UNPACK_VERSION,
    }
}

/// The first bytes of the preimage. They say what the digest is a key of, and
/// the version of the preimage format. A new format needs a new value.
const KEY_DOMAIN: &[u8] = b"heph-plugin-store-key/1";

/// The preimage's field tags, in the order the fields are written.
const TAG_ENCODING: u8 = 0x01;
const TAG_EXECUTABLE: u8 = 0x02;
const TAG_CHECKSUM: u8 = 0x03;
const TAG_DECODER: u8 = 0x04;

/// The digest that a manifest pins for the fetched bytes of an asset variant.
/// The only accepted form is `sha256:` and 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Checksum([u8; 32]);

impl Checksum {
    /// The prefix every checksum carries.
    pub const PREFIX: &'static str = "sha256:";

    /// Parse `sha256:<64 lowercase hex>`; anything else (another algorithm,
    /// uppercase, a short digest) is refused.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let hex_part = raw.strip_prefix(Self::PREFIX).ok_or_else(|| {
            anyhow::anyhow!(
                "checksum {raw:?} is not `sha256:<hex>`: only sha256 checksums are accepted"
            )
        })?;
        let well_formed = hex_part.len() == 64
            && hex_part
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !well_formed {
            anyhow::bail!("checksum {raw:?} must be `sha256:` and 64 lowercase hex digits");
        }
        let mut digest = [0u8; 32];
        hex::decode_to_slice(hex_part, &mut digest)
            .map_err(|e| anyhow::anyhow!("checksum {raw:?}: {e}"))?;
        Ok(Self(digest))
    }

    /// The checksum of a digest already computed.
    pub fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// The raw digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Display for Checksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", Self::PREFIX, hex::encode(self.0))
    }
}

impl std::fmt::Debug for Checksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// One asset variant as the store sees it: how its bytes decode, whether a
/// file encoding's file is executable, and what the bytes must hash to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Variant {
    pub encoding: Encoding,
    /// Whether the file of a file encoding is executable (0555 rather than
    /// 0444). The files of an archive have their own normalized modes. The key
    /// still holds the flag for an archive, as the manifest states it.
    pub executable: bool,
    pub checksum: Checksum,
}

impl Variant {
    /// The variant's store key under the current unpack versions.
    pub fn key(&self) -> StoreKey {
        StoreKey::of(self, unpack_version)
    }
}

/// The content address of a stored asset: the sha256 of its variant's
/// canonical preimage (see [`StoreKey::preimage`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StoreKey([u8; 32]);

impl StoreKey {
    /// The prefix of an entry's directory name.
    pub(crate) const DIR_PREFIX: &'static str = "sha256-";

    /// The canonical preimage of `variant`'s key: [`KEY_DOMAIN`], then each
    /// field as a tag byte, its length as a u64 big-endian and its bytes:
    /// `0x01` the encoding's spelling, `0x02` executable (one byte, 0 or 1),
    /// `0x03` the checksum as `sha256:<hex>`, then `0x04` once per decoder in
    /// the order they run, as `<family>=<unpack version>`. Without the length
    /// prefix, bytes that move from one field to the next would give the same
    /// preimage.
    ///
    /// The hashout of a `//@heph/plugin` file target includes a digest of these
    /// bytes, so they are frozen. A change needs a new [`KEY_DOMAIN`].
    pub fn preimage(variant: &Variant) -> Vec<u8> {
        preimage_with(variant, unpack_version)
    }

    fn of(variant: &Variant, versions: impl Fn(Decoder) -> u32) -> Self {
        Self(sha2::Sha256::digest(preimage_with(variant, versions)).into())
    }

    /// The key's digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.0
    }

    /// The entry's directory name: `sha256-<hex>`.
    pub fn dir_name(&self) -> String {
        format!("{}{}", Self::DIR_PREFIX, hex::encode(self.0))
    }

    /// The key for a directory name of the form `sha256-<64 lowercase hex>`, or
    /// `None` for any other name.
    pub(crate) fn from_dir_name(name: &str) -> Option<Self> {
        let hex_part = name.strip_prefix(Self::DIR_PREFIX)?;
        if hex_part.len() != 64 || hex_part.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let mut digest = [0u8; 32];
        hex::decode_to_slice(hex_part, &mut digest).ok()?;
        Some(Self(digest))
    }
}

impl std::fmt::Display for StoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.dir_name())
    }
}

impl std::fmt::Debug for StoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

fn preimage_with(variant: &Variant, versions: impl Fn(Decoder) -> u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    out.extend_from_slice(KEY_DOMAIN);
    field(&mut out, TAG_ENCODING, variant.encoding.as_str().as_bytes());
    field(&mut out, TAG_EXECUTABLE, &[u8::from(variant.executable)]);
    field(
        &mut out,
        TAG_CHECKSUM,
        variant.checksum.to_string().as_bytes(),
    );
    for &decoder in variant.encoding.decoders() {
        let entry = format!("{}={}", decoder.as_str(), versions(decoder));
        field(&mut out, TAG_DECODER, entry.as_bytes());
    }
    out
}

fn field(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn variant(encoding: Encoding) -> Variant {
        Variant {
            encoding,
            executable: false,
            checksum: Checksum::parse(SUM).unwrap(),
        }
    }

    /// The key under `versions`, with `bumped`'s version one higher.
    fn key_bumping(v: &Variant, bumped: Decoder) -> StoreKey {
        StoreKey::of(v, |d| unpack_version(d) + u32::from(d == bumped))
    }

    #[test]
    fn checksum_parse_accepts_only_lowercase_sha256() {
        assert_eq!(Checksum::parse(SUM).unwrap().to_string(), SUM);
        for bad in [
            "",
            "sha256:",
            &SUM.to_uppercase(),
            &SUM.replace("sha256:", "SHA256:"),
            &SUM.replace("sha256:", "sha512:"),
            SUM.strip_suffix('f').unwrap(),
            &format!("{SUM}0"),
            &SUM.replace('a', "g"),
            &SUM.replace("sha256:", ""),
            &format!(" {SUM}"),
        ] {
            assert!(Checksum::parse(bad).is_err(), "{bad:?} parsed");
        }
    }

    /// A change to the checksum, the encoding, `executable`, or the unpack
    /// version of a decoder that the encoding uses gives another key. The
    /// unpack version of any other decoder does not change the key. The name
    /// and the url cannot change it: a [`Variant`] has no field for them.
    #[test]
    fn store_key_from_variant() {
        let base = variant(Encoding::TarZstd);
        let k = base.key();
        let other_sum = Variant {
            checksum: Checksum::from_digest([7; 32]),
            ..base
        };
        let other_enc = Variant {
            encoding: Encoding::TarGzip,
            ..base
        };
        let exec = Variant {
            executable: true,
            ..base
        };
        for changed in [other_sum.key(), other_enc.key(), exec.key()] {
            assert_ne!(changed, k);
        }
        assert_ne!(key_bumping(&base, Decoder::Zstd), k);
        assert_ne!(key_bumping(&base, Decoder::Tar), k);
        assert_eq!(key_bumping(&base, Decoder::Zip), k);
        assert_eq!(key_bumping(&base, Decoder::Gzip), k);
        // The same variant, wherever it came from, is the same key.
        assert_eq!(variant(Encoding::TarZstd).key(), k);
    }

    /// The preimage bytes and the digest are frozen, because the hashout of
    /// every `//@heph/plugin` file target includes them. Fields that are split
    /// at another place, with the same concatenation, give another digest.
    #[test]
    fn store_key_preimage_golden() {
        let v = variant(Encoding::TarZstd);
        let mut want = b"heph-plugin-store-key/1".to_vec();
        want.extend_from_slice(b"\x01\x00\x00\x00\x00\x00\x00\x00\x08tar+zstd");
        want.extend_from_slice(b"\x02\x00\x00\x00\x00\x00\x00\x00\x01\x00");
        want.extend_from_slice(b"\x03\x00\x00\x00\x00\x00\x00\x00\x47");
        want.extend_from_slice(SUM.as_bytes());
        want.extend_from_slice(b"\x04\x00\x00\x00\x00\x00\x00\x00\x06zstd=1");
        want.extend_from_slice(b"\x04\x00\x00\x00\x00\x00\x00\x00\x05tar=1");
        assert_eq!(StoreKey::preimage(&v), want);
        assert_eq!(
            hex::encode(v.key().digest()),
            "0f03f81ec1780c0f18702c1751a97e2baf1e487f9bfed1f012e7e8dfbce16448",
            "the store key digest moved: every stored asset and every \
             `@heph/plugin` consumer key moves with it"
        );

        // `identity` has no decoder field at all.
        let id = variant(Encoding::Identity);
        assert_eq!(
            StoreKey::preimage(&id).len(),
            KEY_DOMAIN.len() + (9 + 8) + (9 + 1) + (9 + 71)
        );

        // The same bytes with the boundary between two fields moved, and with
        // length prefixes to match. Without the prefixes, both preimages would
        // be the same string.
        let mut resplit = b"heph-plugin-store-key/1".to_vec();
        resplit.extend_from_slice(b"\x01\x00\x00\x00\x00\x00\x00\x00\x07tar+zst");
        resplit.extend_from_slice(b"\x02\x00\x00\x00\x00\x00\x00\x00\x02d\x00");
        // From the checksum's tag on, unchanged.
        resplit.extend_from_slice(&want[KEY_DOMAIN.len() + (9 + 8) + (9 + 1)..]);
        let flat = |p: &[u8]| -> Vec<u8> {
            // Drop tags and length prefixes, keeping only the field bytes.
            let mut rest = &p[KEY_DOMAIN.len()..];
            let mut out = Vec::new();
            while let Some((_, tail)) = rest.split_first() {
                let (len, tail) = tail.split_at(8);
                let n = u64::from_be_bytes(len.try_into().unwrap()) as usize;
                out.extend_from_slice(&tail[..n]);
                rest = &tail[n..];
            }
            out
        };
        assert_eq!(flat(&resplit), flat(&want), "same concatenation");
        assert_ne!(
            sha2::Sha256::digest(&resplit).as_slice(),
            v.key().digest().as_slice()
        );
    }

    /// A new unpack version moves only the keys of the encodings that run that
    /// decoder. A new `zip` version moves the key of `zip`, but not those of
    /// `identity`, `zstd` and `tar+zstd`. A new `zstd` version moves the keys of
    /// `zstd` and `tar+zstd`.
    #[test]
    fn unpack_version_per_family() {
        let moved = |enc: Encoding, d: Decoder| {
            let v = variant(enc);
            key_bumping(&v, d) != v.key()
        };
        assert!(moved(Encoding::Zip, Decoder::Zip));
        for enc in [Encoding::Identity, Encoding::Zstd, Encoding::TarZstd] {
            assert!(!moved(enc, Decoder::Zip), "{enc} moved with zip");
        }
        assert!(moved(Encoding::Zstd, Decoder::Zstd));
        assert!(moved(Encoding::TarZstd, Decoder::Zstd));
        for enc in [Encoding::Identity, Encoding::Gzip, Encoding::Zip] {
            assert!(!moved(enc, Decoder::Zstd), "{enc} moved with zstd");
        }
        // Every family moves exactly the encodings that run it.
        for enc in Encoding::ALL {
            for d in Decoder::ALL {
                assert_eq!(moved(enc, d), enc.decoders().contains(&d), "{enc} / {d:?}");
            }
        }
    }

    #[test]
    fn dir_name_round_trips() {
        let k = variant(Encoding::Zip).key();
        assert_eq!(StoreKey::from_dir_name(&k.dir_name()), Some(k));
        assert_eq!(StoreKey::from_dir_name(&k.dir_name().to_uppercase()), None);
        assert_eq!(StoreKey::from_dir_name(&format!("{k}.ready")), None);
        assert_eq!(StoreKey::from_dir_name("sha256-00"), None);
    }
}
