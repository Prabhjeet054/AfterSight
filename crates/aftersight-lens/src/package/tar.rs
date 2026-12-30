//! The `.alens` container: a strict subset of POSIX ustar (ADR 0051).
//!
//! A package is written one way only: entries sorted by name, each a regular
//! file with mode 0644, owner and group 0, empty user and group names, mtime
//! 0, no prefix or link name, followed by two zero blocks. The reader accepts
//! exactly that. It never touches the file system: entries are checked
//! against a fixed list of names, so a `../`, absolute or nested path, a
//! symlink, hard link, directory, device or extension header (pax, GNU long
//! names) is refused before any content is used. Building the same files
//! twice gives the same bytes.

use super::PackageError;

const BLOCK: usize = 512;

/// The entries a package may hold, in the order they are written.
pub const ENTRY_NAMES: [&str; 5] =
    ["README.md", "component.wasm", "icon.png", "manifest.toml", "signature"];

/// Largest package, bytes.
pub const MAX_PACKAGE_BYTES: usize = 40 * 1024 * 1024;

/// One entry: its name (from [`ENTRY_NAMES`]) and content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The entry's name.
    pub name: &'static str,
    /// Its bytes.
    pub data: Vec<u8>,
}

/// Writes `entries` as a package. Names must be on [`ENTRY_NAMES`]; they are
/// sorted, and a duplicate is refused.
///
/// # Errors
///
/// [`PackageError::UnknownEntry`], [`PackageError::Duplicate`] or
/// [`PackageError::TooLarge`].
pub fn write(entries: &[Entry]) -> Result<Vec<u8>, PackageError> {
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by_key(|entry| entry.name);
    for pair in sorted.windows(2) {
        if pair[0].name == pair[1].name {
            return Err(PackageError::Duplicate);
        }
    }
    let mut out = Vec::new();
    for entry in sorted {
        if !ENTRY_NAMES.contains(&entry.name) {
            return Err(PackageError::UnknownEntry);
        }
        out.extend_from_slice(&header(entry.name, entry.data.len())?);
        out.extend_from_slice(&entry.data);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
    }
    out.resize(out.len() + 2 * BLOCK, 0);
    if out.len() > MAX_PACKAGE_BYTES {
        return Err(PackageError::TooLarge);
    }
    Ok(out)
}

fn octal(field: &mut [u8], value: u64) -> Result<(), PackageError> {
    // `width - 1` octal digits, zero-padded, then NUL.
    let digits = field.len() - 1;
    let mut text = format!("{value:o}");
    if text.len() > digits {
        return Err(PackageError::TooLarge);
    }
    while text.len() < digits {
        text.insert(0, '0');
    }
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
    Ok(())
}

fn header(name: &str, size: usize) -> Result<[u8; BLOCK], PackageError> {
    let mut block = [0u8; BLOCK];
    block[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut block[100..108], 0o644)?;
    octal(&mut block[108..116], 0)?;
    octal(&mut block[116..124], 0)?;
    octal(&mut block[124..136], size as u64)?;
    octal(&mut block[136..148], 0)?;
    block[156] = b'0';
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[148..156].copy_from_slice(b"        ");
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    octal(&mut block[148..155], u64::from(sum))?;
    block[155] = b' ';
    Ok(block)
}

/// Reads a package written by [`write`]. Anything else is refused.
///
/// # Errors
///
/// A [`PackageError`] naming the first problem: [`PackageError::TooLarge`],
/// [`PackageError::BadTar`], [`PackageError::NotCanonical`],
/// [`PackageError::PathTraversal`], [`PackageError::Link`],
/// [`PackageError::UnknownEntry`] or [`PackageError::Duplicate`].
pub fn read(bytes: &[u8]) -> Result<Vec<Entry>, PackageError> {
    if bytes.len() > MAX_PACKAGE_BYTES {
        return Err(PackageError::TooLarge);
    }
    if !bytes.len().is_multiple_of(BLOCK) || bytes.len() < 2 * BLOCK {
        return Err(PackageError::BadTar);
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut at = 0;
    loop {
        let block = bytes.get(at..at + BLOCK).ok_or(PackageError::BadTar)?;
        if block.iter().all(|&b| b == 0) {
            // The end: exactly one more zero block, then nothing.
            if bytes.len() != at + 2 * BLOCK || bytes[at + BLOCK..].iter().any(|&b| b != 0) {
                return Err(PackageError::NotCanonical);
            }
            return Ok(entries);
        }
        let (name, size) = parse_header(block)?;
        if let Some(last) = entries.last() {
            match last.name.cmp(name) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => return Err(PackageError::Duplicate),
                std::cmp::Ordering::Greater => return Err(PackageError::NotCanonical),
            }
        }
        at += BLOCK;
        let end = at.checked_add(size).ok_or(PackageError::BadTar)?;
        let padded = end.div_ceil(BLOCK) * BLOCK;
        let data = bytes.get(at..end).ok_or(PackageError::BadTar)?;
        let padding = bytes.get(end..padded).ok_or(PackageError::BadTar)?;
        if padding.iter().any(|&b| b != 0) {
            return Err(PackageError::NotCanonical);
        }
        entries.push(Entry { name, data: data.to_vec() });
        at = padded;
    }
}

fn parse_octal(field: &[u8]) -> Result<u64, PackageError> {
    let (digits, terminator) = field.split_at(field.len() - 1);
    if terminator != [0] || digits.is_empty() {
        return Err(PackageError::NotCanonical);
    }
    let mut value: u64 = 0;
    for &digit in digits {
        if !(b'0'..=b'7').contains(&digit) {
            return Err(PackageError::BadTar);
        }
        value = value.checked_mul(8).ok_or(PackageError::BadTar)? + u64::from(digit - b'0');
    }
    Ok(value)
}

fn parse_header(block: &[u8]) -> Result<(&'static str, usize), PackageError> {
    if &block[257..263] != b"ustar\0" || &block[263..265] != b"00" {
        return Err(PackageError::BadTar);
    }
    // The checksum covers the header with its own field read as spaces.
    let stored = &block[148..156];
    if stored[6] != 0 || stored[7] != b' ' {
        return Err(PackageError::BadTar);
    }
    let expected = parse_octal(&stored[..7])?;
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| if (148..156).contains(&i) { u64::from(b' ') } else { u64::from(b) })
        .sum();
    if sum != expected {
        return Err(PackageError::BadTar);
    }
    // Links, directories, devices, FIFOs and pax/GNU extension headers.
    match block[156] {
        b'0' => {}
        b'1' | b'2' => return Err(PackageError::Link),
        _ => return Err(PackageError::UnknownEntry),
    }
    if block[157..257].iter().any(|&b| b != 0) {
        return Err(PackageError::Link);
    }
    let raw = &block[..100];
    let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    if raw[len..].iter().any(|&b| b != 0) || block[345..500].iter().any(|&b| b != 0) {
        return Err(PackageError::PathTraversal);
    }
    let name = &raw[..len];
    let Some(&known) = ENTRY_NAMES.iter().find(|known| known.as_bytes() == name) else {
        let traversal = name.is_empty()
            || name.contains(&b'/')
            || name.contains(&b'\\')
            || name.windows(2).any(|w| w == b"..")
            || name.iter().any(|&b| !(0x20..0x7f).contains(&b));
        return Err(if traversal {
            PackageError::PathTraversal
        } else {
            PackageError::UnknownEntry
        });
    };
    let canonical = parse_octal(&block[100..108])? == 0o644
        && parse_octal(&block[108..116])? == 0
        && parse_octal(&block[116..124])? == 0
        && parse_octal(&block[136..148])? == 0
        && block[265..345].iter().all(|&b| b == 0)
        && block[500..].iter().all(|&b| b == 0);
    if !canonical {
        return Err(PackageError::NotCanonical);
    }
    let size =
        usize::try_from(parse_octal(&block[124..136])?).map_err(|_| PackageError::TooLarge)?;
    if size > MAX_PACKAGE_BYTES {
        return Err(PackageError::TooLarge);
    }
    Ok((known, size))
}
