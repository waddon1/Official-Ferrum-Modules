//! Project Milan LMP target vanilla database (VDB2).
//!
//! This is a direct Rust port of ME3TweaksCore-Next
//! VanillaDatabaseService.WriteTargetDatabase / ParseDatabase. Keep the wire
//! format byte-for-byte compatible: VDB2, version 1, one algorithm byte,
//! decompressed table length, then an LZMA-alone compressed table.

use crate::install_plan::FinalFileExpectation;
use std::{
    fs::{self, OpenOptions},
    io::{Cursor, Read, Write},
    path::Path,
};

pub const TARGET_DATABASE_FILENAME: &str = "cmm_vanilladb.bin";
const MAGIC: &[u8; 4] = b"VDB2";
const VERSION: i32 = 1;
const HASH_MD5: u8 = 0;
const HASH_SHA256: u8 = 1;
const MAX_TABLE_BYTES: usize = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_FILENAME_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetHashAlgorithm {
    Md5,
    Sha256,
}

impl TargetHashAlgorithm {
    fn wire_value(self) -> u8 {
        match self {
            Self::Md5 => HASH_MD5,
            Self::Sha256 => HASH_SHA256,
        }
    }

    fn hash_length(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha256 => 32,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetDatabaseEntry {
    pub filename: String,
    pub size: u32,
    pub hash: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetDatabase {
    pub algorithm: TargetHashAlgorithm,
    pub entries: Vec<TargetDatabaseEntry>,
}

/// Encode a VDB2 target database using the exact ME3Tweaks algorithm choice:
/// use MD5 only if every included final-state file has an MD5; otherwise use
/// SHA-256 for every record.
pub fn encode_target_database(final_files: &[FinalFileExpectation]) -> Result<Vec<u8>, String> {
    let included: Vec<&FinalFileExpectation> = final_files.iter()
        .filter(|file| !crate::final_validation::is_excluded_final_state_path(&file.filename))
        .collect();
    if included.len() > MAX_ENTRIES {
        return Err(format!("target database contains too many entries: {}", included.len()));
    }

    let algorithm = if included.iter().all(|file| file.md5.as_deref().is_some_and(|hash| !hash.is_empty())) {
        TargetHashAlgorithm::Md5
    } else {
        TargetHashAlgorithm::Sha256
    };

    let mut table = Vec::new();
    write_i32(&mut table, included.len() as i32);
    for file in &included {
        crate::validate_relative_path(&file.filename)
            .map_err(|e| format!("unsafe target database filename {}: {e}", file.filename))?;
        if !file.filename.is_ascii() {
            return Err(format!("target database filename is not ASCII: {}", file.filename));
        }
        if file.filename.len() > MAX_FILENAME_BYTES {
            return Err(format!("target database filename is too long: {}", file.filename));
        }
        table.extend_from_slice(file.filename.as_bytes());
        table.push(0);
    }

    write_i32(&mut table, included.len() as i32);
    for (index, file) in included.iter().enumerate() {
        let size = i32::try_from(file.size)
            .map_err(|_| format!("target database file is too large for VDB2: {}", file.filename))?;
        let hash_text = match algorithm {
            TargetHashAlgorithm::Md5 => file.md5.as_deref().filter(|hash| !hash.is_empty())
                .ok_or_else(|| format!("MD5 unexpectedly missing for {}", file.filename))?,
            TargetHashAlgorithm::Sha256 => file.sha256.as_str(),
        };
        let hash = decode_hex(hash_text, algorithm.hash_length(), &file.filename)?;
        write_i32(&mut table, index as i32);
        write_i32(&mut table, size);
        table.extend_from_slice(&hash);
    }

    if table.len() > MAX_TABLE_BYTES {
        return Err(format!("target database table exceeds {} bytes", MAX_TABLE_BYTES));
    }
    // LEC's LZMA.Compress emits the 5-byte LZMA properties followed by the
    // raw stream; unlike CompressToLZMAFile it does not include the 8-byte
    // uncompressed-size field. lzma-rs emits an LZMA-alone header, so strip
    // that size field to match the exact VDB2 payload expected by LEC.
    let mut lzma_alone = Vec::new();
    lzma_rs::lzma_compress(&mut Cursor::new(&table), &mut lzma_alone)
        .map_err(|e| format!("cannot LZMA-compress VDB2 table: {e}"))?;
    if lzma_alone.len() < 13 {
        return Err("LZMA encoder returned a truncated VDB2 stream".into());
    }
    let mut compressed = Vec::with_capacity(lzma_alone.len() - 8);
    compressed.extend_from_slice(&lzma_alone[..5]);
    compressed.extend_from_slice(&lzma_alone[13..]);

    let mut output = Vec::with_capacity(13 + compressed.len());
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&VERSION.to_le_bytes());
    output.push(algorithm.wire_value());
    output.extend_from_slice(&(table.len() as i32).to_le_bytes());
    output.extend_from_slice(&compressed);
    Ok(output)
}

/// Write the VDB2 file after final-state verification. The file is an upstream
/// generated artifact and is excluded from the final-state inventory.
pub fn write_target_database(
    staging_root: &Path,
    final_files: &[FinalFileExpectation],
 ) -> Result<Option<String>, String> {
    if final_files.is_empty() {
        return Ok(None);
    }
    let root_metadata = fs::symlink_metadata(staging_root)
        .map_err(|e| format!("cannot inspect LMP staging root for VDB2: {e}"))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("VDB2 target root must be a real staging directory".into());
    }
    let bytes = encode_target_database(final_files)?;
    let destination = staging_root.join(TARGET_DATABASE_FILENAME);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err("refusing to replace a non-regular VDB2 target database".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect VDB2 target database: {error}")),
    }
    let temp = staging_root.join(format!(".{TARGET_DATABASE_FILENAME}.ferrum-{}.tmp", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)
        .map_err(|e| format!("cannot create temporary VDB2 database: {e}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write temporary VDB2 database: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, &destination) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot publish VDB2 database: {error}"));
    }
    Ok(Some(TARGET_DATABASE_FILENAME.to_owned()))
}

/// Parse and validate a VDB2 file. This parser is also used by tests to verify
/// the Rust writer's header, compressed table, indices and hash widths.
pub fn parse_target_database(bytes: &[u8]) -> Result<TargetDatabase, String> {
    if bytes.len() < 13 || &bytes[..4] != MAGIC {
        return Err("target vanilla database has an invalid VDB2 header".into());
    }
    let version = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != VERSION {
        return Err(format!("unsupported VDB2 version: {version}"));
    }
    let algorithm = match bytes[8] {
        HASH_MD5 => TargetHashAlgorithm::Md5,
        HASH_SHA256 => TargetHashAlgorithm::Sha256,
        value => return Err(format!("unsupported VDB2 hash algorithm: {value}")),
    };
    let declared_size = i32::from_le_bytes(bytes[9..13].try_into().unwrap());
    if declared_size <= 0 || declared_size as usize > MAX_TABLE_BYTES {
        return Err(format!("VDB2 declares an invalid decompressed table size: {declared_size}"));
    }
    let raw_lzma = &bytes[13..];
    if raw_lzma.len() < 5 {
        return Err("VDB2 compressed payload is truncated".into());
    }
    // Reconstruct the LZMA-alone size field required by lzma-rs. The VDB2
    // format stores this length in its own header and LEC's LZMA.Decompress
    // expects the raw 5-byte-properties stream.
    let mut lzma_alone = Vec::with_capacity(raw_lzma.len() + 8);
    lzma_alone.extend_from_slice(&raw_lzma[..5]);
    lzma_alone.extend_from_slice(&(declared_size as u64).to_le_bytes());
    lzma_alone.extend_from_slice(&raw_lzma[5..]);
    let mut input = Cursor::new(&lzma_alone);
    let mut output = BoundedWriter {
        bytes: Vec::with_capacity(declared_size as usize),
        limit: declared_size as usize,
    };
    lzma_rs::lzma_decompress(&mut input, &mut output)
        .map_err(|e| format!("cannot decompress VDB2 table: {e}"))?;
    if output.bytes.len() != declared_size as usize {
        return Err(format!("VDB2 table size mismatch: expected {declared_size}, found {}", output.bytes.len()));
    }
    parse_table(&output.bytes, algorithm)
}

fn parse_table(bytes: &[u8], algorithm: TargetHashAlgorithm) -> Result<TargetDatabase, String> {
    let mut cursor = Cursor::new(bytes);
    let name_count = read_i32(&mut cursor, "filename count")?;
    if name_count < 0 || name_count as usize > MAX_ENTRIES {
        return Err(format!("VDB2 has an invalid filename count: {name_count}"));
    }
    let mut names = Vec::with_capacity(name_count as usize);
    let mut unique = std::collections::HashSet::new();
    for _ in 0..name_count {
        let name = read_ascii_cstring(&mut cursor)?;
        crate::validate_relative_path(&name)
            .map_err(|e| format!("VDB2 contains an unsafe filename {name}: {e}"))?;
        let key = name.to_ascii_lowercase();
        if !unique.insert(key) {
            return Err(format!("VDB2 contains a duplicate filename: {name}"));
        }
        names.push(name);
    }

    let record_count = read_i32(&mut cursor, "record count")?;
    if record_count < 0 || record_count as usize != names.len() {
        return Err(format!("VDB2 record count {record_count} does not match filename count {}", names.len()));
    }
    let mut entries: Vec<Option<TargetDatabaseEntry>> = vec![None; record_count as usize];
    let mut seen = std::collections::HashSet::new();
    for _ in 0..record_count {
        let index = read_i32(&mut cursor, "filename index")?;
        if index < 0 || index as usize >= names.len() || !seen.insert(index) {
            return Err(format!("VDB2 contains an invalid or duplicate filename index: {index}"));
        }
        let size = read_i32(&mut cursor, "file size")?;
        if size < 0 {
            return Err(format!("VDB2 contains a negative file size for {}", names[index as usize]));
        }
        let mut hash = vec![0u8; algorithm.hash_length()];
        cursor.read_exact(&mut hash)
            .map_err(|e| format!("truncated VDB2 hash for {}: {e}", names[index as usize]))?;
        entries[index as usize] = Some(TargetDatabaseEntry {
            filename: names[index as usize].clone(),
            size: size as u32,
            hash,
        });
    }
    if cursor.position() as usize != bytes.len() {
        return Err("VDB2 table contains trailing data".into());
    }
    let entries = entries.into_iter().enumerate().map(|(index, entry)| {
        entry.ok_or_else(|| format!("VDB2 is missing a record for filename index {index}"))
    }).collect::<Result<Vec<_>, _>>()?;
    Ok(TargetDatabase { algorithm, entries })
}

fn read_ascii_cstring(cursor: &mut Cursor<&[u8]>) -> Result<String, String> {
    let start = cursor.position() as usize;
    let remaining = cursor.get_ref().len().saturating_sub(start);
    let search_len = remaining.min(MAX_FILENAME_BYTES + 1);
    let slice = &cursor.get_ref()[start..start + search_len];
    let Some(end) = slice.iter().position(|byte| *byte == 0) else {
        return Err("VDB2 filename is unterminated or exceeds the length limit".into());
    };
    if !slice[..end].is_ascii() {
        return Err("VDB2 filename table contains non-ASCII bytes".into());
    }
    cursor.set_position((start + end + 1) as u64);
    String::from_utf8(slice[..end].to_vec())
        .map_err(|e| format!("VDB2 filename is not valid ASCII: {e}"))
}

fn read_i32(cursor: &mut Cursor<&[u8]>, label: &str) -> Result<i32, String> {
    let mut raw = [0u8; 4];
    cursor.read_exact(&mut raw)
        .map_err(|e| format!("truncated VDB2 table while reading {label}: {e}"))?;
    Ok(i32::from_le_bytes(raw))
}

fn write_i32(output: &mut Vec<u8>, value: i32) {
    output.extend_from_slice(&value.to_le_bytes());
}

fn decode_hex(value: &str, expected_bytes: usize, filename: &str) -> Result<Vec<u8>, String> {
    if value.len() != expected_bytes * 2 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("invalid {} hash for target database file {filename}", expected_bytes * 8));
    }
    let mut decoded = Vec::with_capacity(expected_bytes);
    for pair in value.as_bytes().chunks_exact(2) {
        let high = hex_nibble(pair[0]).ok_or_else(|| format!("invalid hash hex for {filename}"))?;
        let low = hex_nibble(pair[1]).ok_or_else(|| format!("invalid hash hex for {filename}"))?;
        decoded.push((high << 4) | low);
    }
    Ok(decoded)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let new_len = self.bytes.len().checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "VDB2 decompressed size overflow"))?;
        if new_len > self.limit {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "VDB2 decompressed size exceeds declared length"));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture_file(name: &str, bytes: &[u8], with_md5: bool) -> FinalFileExpectation {
        FinalFileExpectation {
            filename: name.to_owned(),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
            md5: with_md5.then(|| format!("{:x}", md5::Md5::digest(bytes))),
        }
    }

    #[test]
    fn emits_vdb2_fixtures_for_pinned_lec_interop_when_requested() {
        let (Ok(md5_path), Ok(sha256_path)) = (
            std::env::var("FERRUM_VDB2_MD5_FIXTURE_PATH"),
            std::env::var("FERRUM_VDB2_SHA256_FIXTURE_PATH"),
        ) else { return; };

        let md5_files = vec![
            fixture_file("BioGame/CookedPCConsole/interop-md5.pcc", b"LEC VDB2 MD5 fixture", true),
        ];
        let sha256_files = vec![
            fixture_file("BioGame/CookedPCConsole/interop-sha256-a.pcc", b"LEC VDB2 SHA256 A", true),
            fixture_file("BioGame/CookedPCConsole/interop-sha256-b.pcc", b"LEC VDB2 SHA256 B", false),
        ];
        fs::write(md5_path, encode_target_database(&md5_files).unwrap()).unwrap();
        fs::write(sha256_path, encode_target_database(&sha256_files).unwrap()).unwrap();
    }

    #[test]
    fn round_trips_md5_vdb2_when_every_file_has_md5() {
        let files = vec![
            fixture_file("BioGame/CookedPCConsole/a.pcc", b"first", true),
            fixture_file("BioGame/CookedPCConsole/b.pcc", b"second", true),
        ];
        let encoded = encode_target_database(&files).unwrap();
        let parsed = parse_target_database(&encoded).unwrap();
        assert_eq!(parsed.algorithm, TargetHashAlgorithm::Md5);
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].filename, files[0].filename);
        assert_eq!(parsed.entries[0].hash, decode_hex(files[0].md5.as_deref().unwrap(), 16, "a").unwrap());
    }

    #[test]
    fn switches_entire_vdb2_table_to_sha256_if_one_md5_is_missing() {
        let files = vec![
            fixture_file("BioGame/CookedPCConsole/a.pcc", b"first", true),
            fixture_file("BioGame/CookedPCConsole/b.pcc", b"second", false),
        ];
        let encoded = encode_target_database(&files).unwrap();
        let parsed = parse_target_database(&encoded).unwrap();
        assert_eq!(parsed.algorithm, TargetHashAlgorithm::Sha256);
        assert_eq!(parsed.entries.len(), 2);
        assert!(parsed.entries.iter().all(|entry| entry.hash.len() == 32));
    }

    #[test]
    fn excludes_upstream_generated_files_from_vdb2_table() {
        let files = vec![
            fixture_file("BioGame/CookedPCConsole/a.pcc", b"first", true),
            fixture_file("cmm_vanilladb.bin", b"database", true),
            fixture_file("Binaries/Win64/bink2w64.dll", b"bink", true),
            fixture_file("Binaries/Win64/ASI/LMPMilanHost-v25.0.asi", b"asi", true),
            fixture_file("BioGame/LinkerPatches/_m3linkerpatches.json", b"record", true),
        ];
        let encoded = encode_target_database(&files).unwrap();
        let parsed = parse_target_database(&encoded).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].filename, "BioGame/CookedPCConsole/a.pcc");
    }

    #[test]
    fn rejects_non_ascii_names_and_invalid_hashes() {
        let mut files = vec![fixture_file("BioGame/CookedPCConsole/é.pcc", b"x", true)];
        assert!(encode_target_database(&files).is_err());
        files[0].filename = "BioGame/CookedPCConsole/a.pcc".into();
        files[0].md5 = Some("not-a-hash".into());
        assert!(encode_target_database(&files).is_err());
    }

    #[test]
    fn skips_database_write_when_slash_manifest_has_no_final_files() {
        let root = std::env::temp_dir().join(format!("ferrum-vdb2-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(write_target_database(&root, &[]).unwrap(), None);
        assert!(!root.join(TARGET_DATABASE_FILENAME).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn treats_empty_md5_as_missing_and_falls_back_to_sha256() {
        let mut file = fixture_file("BioGame/CookedPCConsole/a.pcc", b"data", true);
        file.md5 = Some(String::new());
        let parsed = parse_target_database(&encode_target_database(&[file]).unwrap()).unwrap();
        assert_eq!(parsed.algorithm, TargetHashAlgorithm::Sha256);
    }

    #[test]
    fn writes_vdb2_to_the_staging_root() {
        let root = std::env::temp_dir().join(format!(
            "ferrum-vdb2-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let files = vec![fixture_file("BioGame/CookedPCConsole/a.pcc", b"first", true)];
        let written = write_target_database(&root, &files).unwrap();
        assert_eq!(written.as_deref(), Some(TARGET_DATABASE_FILENAME));
        let bytes = fs::read(root.join(TARGET_DATABASE_FILENAME)).unwrap();
        assert_eq!(parse_target_database(&bytes).unwrap().entries.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
