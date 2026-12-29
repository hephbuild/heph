//! What a file is, by its header. It is read only to word a failure: the system
//! says "no such file" of a library for another architecture (Linux), or lists
//! every place it looked in (macOS).

use crate::error::{Reason, platform, this_platform};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// More than any header read here, and than 70 segments of an ELF file.
const HEADER: u64 = 4096;

/// What is wrong with the file at `path`, if its header tells. `None` is a
/// library for this platform.
pub(crate) fn wrong(path: &Path) -> Option<Reason> {
    let is = match File::open(path).and_then(|file| is(&file)) {
        Ok(is) => is,
        Err(why) => return Some(Reason::Unreadable(why)),
    };
    match is {
        Is::Other => Some(Reason::NotALibrary),
        Is::Program => Some(Reason::Program),
        Is::Library { built_for } if built_for.contains(&this_platform()) => None,
        Is::Library { built_for } => Some(Reason::OtherPlatform { built_for }),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Is {
    Library {
        built_for: Vec<String>,
    },
    /// For whatever platform: another build of it would be no better.
    Program,
    Other,
}

fn is(file: &File) -> std::io::Result<Is> {
    let header = read(file, 0)?;
    if let Some(slices) = universal(&header) {
        let Some((_, first)) = slices.first() else {
            return Ok(Is::Other);
        };
        // Every slice is the same kind of file.
        return Ok(match mach_o(&read(file, *first)?) {
            Some(Is::Library { .. }) => Is::Library {
                built_for: slices.into_iter().map(|(platform, _)| platform).collect(),
            },
            Some(other) => other,
            None => Is::Other,
        });
    }
    let elf = elf(file, &header)?;
    Ok(elf.or_else(|| mach_o(&header)).unwrap_or(Is::Other))
}

/// What there is of a header at `at`: less than [`HEADER`] at the file's end.
fn read(mut file: &File, at: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(at))?;
    let mut header = Vec::with_capacity(HEADER as usize);
    file.take(HEADER).read_to_end(&mut header)?;
    Ok(header)
}

fn bytes<const N: usize>(header: &[u8], at: usize) -> Option<[u8; N]> {
    header.get(at..)?.first_chunk().copied()
}

/// `elf.h`. Only what begins like an ELF file is `Some`.
fn elf(file: &File, header: &[u8]) -> std::io::Result<Option<Is>> {
    const ET_EXEC: u16 = 2;
    const ET_DYN: u16 = 3;
    if !header.starts_with(b"\x7fELF") {
        return Ok(None);
    }
    // These two are in the same place in 32 and 64 bits.
    let short = |at| match header.get(5) {
        Some(1) => bytes(header, at).map(u16::from_le_bytes),
        _ => bytes(header, at).map(u16::from_be_bytes),
    };
    let (Some(kind), Some(machine)) = (short(16), short(18)) else {
        return Ok(Some(Is::Other));
    };
    let bits = match header.get(4) {
        Some(2) => 64,
        _ => 32,
    };
    let arch = match (machine, bits) {
        (62, 64) => "x86_64".to_owned(),
        (183, 64) => "aarch64".to_owned(),
        _ => format!("machine {machine} of {bits} bits"),
    };
    let ours = matches!(machine, 62 | 183) && bits == 64;
    Ok(Some(match kind {
        ET_EXEC => Is::Program,
        ET_DYN if ours && names_a_loader(file, header)? => Is::Program,
        ET_DYN => Is::Library {
            built_for: vec![platform("linux", &arch)],
        },
        _ => Is::Other,
    }))
}

/// Whether an ELF file of 64 bits, little-endian, has a segment `PT_INTERP`.
/// Most programs are position-independent, and then only this tells them from a
/// library.
fn names_a_loader(file: &File, header: &[u8]) -> std::io::Result<bool> {
    const PT_INTERP: u32 = 3;
    let at = bytes(header, 32).map_or(0, u64::from_le_bytes);
    let count = bytes(header, 56).map_or(0, u16::from_le_bytes);
    let segments = read(file, at)?;
    let mut segments = segments.chunks(56).take(count.into());
    Ok(segments.any(|segment| bytes(segment, 0).map(u32::from_le_bytes) == Some(PT_INTERP)))
}

/// `mach-o/loader.h`, 64 bits.
fn mach_o(header: &[u8]) -> Option<Is> {
    let u32_at = |at| bytes(header, at).map(u32::from_le_bytes);
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 2;
    const MH_DYLIB: u32 = 6;
    const MH_BUNDLE: u32 = 8;
    if u32_at(0)? != MH_MAGIC_64 {
        return None;
    }
    Some(match u32_at(12)? {
        MH_EXECUTE => Is::Program,
        MH_DYLIB | MH_BUNDLE => Is::Library {
            built_for: vec![darwin(u32_at(4)?)],
        },
        _ => Is::Other,
    })
}

/// `mach-o/fat.h`: the platform and the place of each slice.
fn universal(header: &[u8]) -> Option<Vec<(String, u64)>> {
    const FAT_MAGIC: u32 = 0xcafe_babe;
    let u32_at = |at| bytes(header, at).map(u32::from_be_bytes);
    let count = u32_at(4)?;
    // A Java class begins with the same bytes, and then has its version there.
    if u32_at(0)? != FAT_MAGIC || count >= 40 {
        return None;
    }
    let slice = |n| Some((darwin(u32_at(8 + n * 20)?), u32_at(16 + n * 20)?.into()));
    (0..count as usize).map(slice).collect()
}

fn darwin(cpu: u32) -> String {
    match cpu {
        0x0100_0007 => platform("macos", "x86_64"),
        0x0100_000c => platform("macos", "aarch64"),
        other => platform("macos", &format!("cpu {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_bytes(bytes: &[u8]) -> Is {
        let mut file = tempfile::tempfile().expect("a file");
        std::io::Write::write_all(&mut file, bytes).expect("writing it");
        is(&file).expect("reading it")
    }

    fn library(built_for: &[&str]) -> Is {
        Is::Library {
            built_for: built_for.iter().map(ToString::to_string).collect(),
        }
    }

    /// A little-endian ELF file of 64 bits, with these program headers.
    fn elf_file(kind: u16, machine: u16, segments: &[u32]) -> Vec<u8> {
        let mut file = vec![0; 64 + segments.len() * 56];
        let mut put = |at: usize, bytes: &[u8]| {
            file[at..at + bytes.len()].copy_from_slice(bytes);
        };
        put(0, b"\x7fELF\x02\x01\x01");
        put(16, &kind.to_le_bytes());
        put(18, &machine.to_le_bytes());
        put(32, &64_u64.to_le_bytes());
        put(54, &56_u16.to_le_bytes());
        put(56, &(segments.len() as u16).to_le_bytes());
        for (n, segment) in segments.iter().enumerate() {
            put(64 + n * 56, &segment.to_le_bytes());
        }
        file
    }

    fn mach_o_file(cpu: u32, kind: u32) -> Vec<u8> {
        [0xfeed_facf, cpu, 0, kind]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    const X86_64: u32 = 0x0100_0007;
    const ARM64: u32 = 0x0100_000c;

    fn universal_file(kind: u32, cpus: &[u32]) -> Vec<u8> {
        let mut file: Vec<u8> = [0xcafe_babe, cpus.len() as u32]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        for (n, cpu) in cpus.iter().enumerate() {
            let at = 256 * (n as u32 + 1);
            file.extend([*cpu, 0, at, 16, 12].into_iter().flat_map(u32::to_be_bytes));
        }
        for (n, cpu) in cpus.iter().enumerate() {
            file.resize(256 * (n + 1), 0);
            file.extend(mach_o_file(*cpu, kind));
        }
        file
    }

    #[test]
    fn elf_files() {
        // PT_LOAD, PT_DYNAMIC; PT_PHDR, PT_INTERP.
        assert_eq!(
            is_bytes(&elf_file(3, 62, &[1, 1, 2])),
            library(&["linux/amd64"])
        );
        assert_eq!(is_bytes(&elf_file(3, 183, &[1])), library(&["linux/arm64"]));
        assert_eq!(
            is_bytes(&elf_file(3, 243, &[1])),
            library(&["linux/machine 243 of 64 bits"])
        );
        assert_eq!(is_bytes(&elf_file(3, 62, &[6, 3, 1])), Is::Program);
        assert_eq!(is_bytes(&elf_file(2, 183, &[1])), Is::Program);
        // An object file.
        assert_eq!(is_bytes(&elf_file(1, 62, &[])), Is::Other);
    }

    #[test]
    fn mach_o_files() {
        assert_eq!(
            is_bytes(&mach_o_file(X86_64, 6)),
            library(&["darwin/amd64"])
        );
        assert_eq!(is_bytes(&mach_o_file(ARM64, 8)), library(&["darwin/arm64"]));
        assert_eq!(is_bytes(&mach_o_file(ARM64, 2)), Is::Program);
        assert_eq!(is_bytes(&mach_o_file(ARM64, 1)), Is::Other);
        let both = library(&["darwin/amd64", "darwin/arm64"]);
        assert_eq!(is_bytes(&universal_file(6, &[X86_64, ARM64])), both);
        assert_eq!(is_bytes(&universal_file(2, &[X86_64, ARM64])), Is::Program);
    }

    /// Every header, cut anywhere, is still something, and nothing panics.
    #[test]
    fn other_files() {
        for text in [&b""[..], b"\x7f", b"#!/bin/sh\n", b"!<arch>\n", b"\x7fELF"] {
            assert_eq!(is_bytes(text), Is::Other, "{text:?}");
        }
        // A Java class, version 52.
        assert_eq!(is_bytes(b"\xca\xfe\xba\xbe\x00\x00\x00\x34"), Is::Other);
        assert_eq!(is_bytes(b"\xca\xfe\xba\xbe\x00\x00\x00\x00"), Is::Other);
        for whole in [
            elf_file(3, 62, &[1, 3]),
            mach_o_file(ARM64, 6),
            universal_file(6, &[ARM64]),
        ] {
            for len in 0..whole.len() {
                is_bytes(&whole[..len]);
            }
        }
    }

    /// The header of what runs this test, as this system's linker writes it.
    #[test]
    fn this_program() {
        let exe = std::env::current_exe().expect("this test's path");
        assert!(matches!(wrong(&exe), Some(Reason::Program)));
    }
}
