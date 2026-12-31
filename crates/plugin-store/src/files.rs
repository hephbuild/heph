//! `<key>.files` lists the regular files of a stored asset, with their digests
//! and executable bits. The store records it while it decodes the asset, so
//! nothing has to read the tree again to get them.
//!
//! ```text
//! heph-plugin-store-files 1
//! <sha256 hex>\t<x|->\t<relpath>
//! ```
//!
//! One line per file, sorted by the relpath's raw bytes. A relpath holds no
//! tab, newline or other control character (the tree rules refuse them), so
//! the line format needs no escaping. The one file of a file asset is listed as
//! [`FILE_TOKEN`], so the entry does not hold the asset's name. The host maps
//! the token to that name.

use archive::DecodedFile;

/// The first line of a `<key>.files` this heph writes and reads. Any other
/// first line means the entry is not ready, and it is rebuilt.
pub const FILES_HEADER: &str = "heph-plugin-store-files 1";

/// The name of the one file of a file asset, in `<key>.files` and on disk
/// inside its entry.
pub const FILE_TOKEN: &str = "@file";

/// Render `files`, which must be sorted by relpath bytes.
pub(crate) fn render(files: &[DecodedFile]) -> String {
    let mut out = String::with_capacity(FILES_HEADER.len() + 1 + files.len() * 80);
    out.push_str(FILES_HEADER);
    out.push('\n');
    for f in files {
        out.push_str(&hex::encode(f.sha256));
        out.push('\t');
        out.push(if f.executable { 'x' } else { '-' });
        out.push('\t');
        out.push_str(&f.relpath);
        out.push('\n');
    }
    out
}

/// Parse a `<key>.files`; `None` for an unknown version or a malformed or
/// unsorted list, which the caller treats as "not ready".
pub(crate) fn parse(text: &str) -> Option<Vec<DecodedFile>> {
    let body = text.strip_prefix(FILES_HEADER)?.strip_prefix('\n')?;
    let mut files: Vec<DecodedFile> = Vec::new();
    for line in body.split_terminator('\n') {
        let (hex_part, rest) = line.split_once('\t')?;
        let (exec, relpath) = rest.split_once('\t')?;
        if hex_part.len() != 64 || hex_part.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let mut sha256 = [0u8; 32];
        hex::decode_to_slice(hex_part, &mut sha256).ok()?;
        let executable = match exec {
            "x" => true,
            "-" => false,
            _ => return None,
        };
        if relpath.is_empty() || relpath.contains('\t') {
            return None;
        }
        if files
            .last()
            .is_some_and(|prev| prev.relpath.as_bytes() >= relpath.as_bytes())
        {
            return None;
        }
        files.push(DecodedFile {
            relpath: relpath.to_owned(),
            sha256,
            executable,
        });
    }
    (!files.is_empty() && body.ends_with('\n')).then_some(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(relpath: &str, byte: u8, executable: bool) -> DecodedFile {
        DecodedFile {
            relpath: relpath.to_owned(),
            sha256: [byte; 32],
            executable,
        }
    }

    #[test]
    fn render_parse_round_trip() {
        let files = vec![
            file("a/b", 1, true),
            file("a/c", 2, false),
            file("é", 3, false),
        ];
        let text = render(&files);
        assert!(
            text.starts_with("heph-plugin-store-files 1\n0101"),
            "{text}"
        );
        assert_eq!(parse(&text), Some(files));
    }

    #[test]
    fn refuses_what_it_did_not_write() {
        let good = render(&[file("a", 1, false), file("b", 2, true)]);
        for bad in [
            String::new(),
            good.replace("files 1", "files 2"),
            good.replace("\tx\t", "\ty\t"),
            good.replace("0101", "01G1"),
            good.trim_end().to_owned(),
            // Unsorted, and a duplicate.
            render(&[file("b", 1, false), file("a", 2, false)]),
            render(&[file("a", 1, false), file("a", 2, false)]),
            // A header with no file.
            format!("{FILES_HEADER}\n"),
        ] {
            assert_eq!(parse(&bad), None, "{bad:?}");
        }
    }
}
