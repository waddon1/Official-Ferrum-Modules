//! Project Milan manifest preflight.
//!
//! This module intentionally performs no game-directory writes. It verifies
//! the upstream SHA-256 integrity digests for MilanDelta and slash manifests and rejects unsafe paths before
//! a later install-plan builder is allowed to inspect or stage game files.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

const MILAN_DELTA_VERSION_LEGACY: f64 = 0.1;
const MILAN_DELTA_VERSION: f64 = 0.2;
const MILAN_SLASH_VERSION: f64 = 0.3;

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MilanDeltaSignableBody {
    milan: bool,
    version: f64,
    deltas: Vec<MilanDeltaEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MilanDeltaManifest {
    #[serde(flatten)]
    body: MilanDeltaSignableBody,
    signature: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MilanDeltaEntry {
    comment: Option<String>,
    filename: String,
    delta: String,
    sourcesize: u64,
    sourcehash: String,
    destsize: u64,
    desthash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MilanSlashSignableBody {
    milanslash: bool,
    version: f64,
    builds: Vec<SlashBuild>,
    patches: Vec<SlashPatch>,
    deletions: Vec<SlashDeletion>,
    finalfiles: Vec<SlashFinalFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct MilanSlashManifest {
    #[serde(flatten)]
    body: MilanSlashSignableBody,
    signature: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct SlashBuild {
    filename: String,
    sources: Vec<SlashSource>,
    segments: Vec<[i64; 3]>,
    destsize: u64,
    desthash: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct SlashSource {
    filename: String,
    #[serde(default)]
    payload: bool,
    size: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct SlashPatch {
    comment: Option<String>,
    filename: String,
    delta: String,
    mode: String,
    #[serde(default)]
    compressed: bool,
    sourcefilesize: u64,
    sourcefilehash: String,
    sourcesize: u64,
    sourcehash: String,
    destsize: u64,
    desthash: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct SlashDeletion {
    comment: Option<String>,
    filename: String,
    size: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct SlashFinalFile {
    filename: String,
    size: u64,
    hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    md5: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ManifestPreflight {
    pub delta_version: f64,
    pub delta_count: usize,
    pub slash_version: f64,
    pub slash_build_count: usize,
    pub slash_patch_count: usize,
    pub slash_deletion_count: usize,
    pub final_file_count: usize,
    pub verified_delta_files: usize,
    pub verified_slash_payloads: usize,
    pub verified_slash_deltas: usize,
}


/// Expected hashes and sizes for one signed MilanDelta entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaVerification {
    pub source_size: u64,
    pub source_sha256: String,
    pub destination_size: u64,
    pub destination_sha256: String,
}

fn hash_seekable<R: Read + Seek>(stream: &mut R) -> Result<(u64, String), String> {
    let original = stream.stream_position().map_err(|e| format!("cannot inspect stream position: {e}"))?;
    let size = stream.seek(SeekFrom::End(0)).map_err(|e| format!("cannot inspect stream size: {e}"))?;
    stream.seek(SeekFrom::Start(0)).map_err(|e| format!("cannot rewind stream: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = stream.read(&mut buffer).map_err(|e| format!("cannot hash stream: {e}"))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    stream.seek(SeekFrom::Start(original)).map_err(|e| format!("cannot restore stream position: {e}"))?;
    Ok((size, format!("{:x}", hasher.finalize())))
}

/// Apply a raw-file MilanDelta after verifying its source and resulting bytes.
///
/// The output must be an empty seekable stream. Callers should provide a
/// temporary file in the destination filesystem and only publish it after
/// this function succeeds. Package entries require the separate Unreal
/// package decompress/recompress path; TLK XML entries require TLK conversion.
pub fn apply_verified_raw_delta<S, P, W>(
    source: &mut S,
    patch: &mut P,
    output: &mut W,
    expected: &DeltaVerification,
) -> Result<(), String>
where
    S: Read + Seek,
    P: Read + Seek,
    W: Read + Write + Seek,
{
    if !valid_hex(&expected.source_sha256, 64) || !valid_hex(&expected.destination_sha256, 64) {
        return Err("MilanDelta source or destination SHA-256 is malformed".into());
    }
    let (source_size, source_hash) = hash_seekable(source)?;
    if source_size != expected.source_size {
        return Err(format!("MilanDelta source size mismatch: expected {}, found {source_size}", expected.source_size));
    }
    if !source_hash.eq_ignore_ascii_case(&expected.source_sha256) {
        return Err(format!("MilanDelta source SHA-256 mismatch: expected {}, found {source_hash}", expected.source_sha256));
    }
    let output_size = output.seek(SeekFrom::End(0)).map_err(|e| format!("cannot inspect output stream: {e}"))?;
    if output_size != 0 {
        return Err("MilanDelta output stream must be empty".into());
    }
    source.seek(SeekFrom::Start(0)).map_err(|e| format!("cannot rewind MilanDelta source: {e}"))?;
    output.seek(SeekFrom::Start(0)).map_err(|e| format!("cannot rewind MilanDelta output: {e}"))?;
    crate::jpatch::apply_jpatch(source, patch, output)?;

    let (actual_size, actual_hash) = hash_seekable(output)?;
    if actual_size != expected.destination_size {
        return Err(format!("MilanDelta destination size mismatch: expected {}, found {actual_size}", expected.destination_size));
    }
    if !actual_hash.eq_ignore_ascii_case(&expected.destination_sha256) {
        return Err(format!("MilanDelta destination SHA-256 mismatch: expected {}, found {actual_hash}", expected.destination_sha256));
    }
    Ok(())
}

/// Backend for the package serialization operations performed by Legendary Explorer Core.
///
/// Production implementations must delegate these operations to LEC-compatible
/// package handling. Treating a compressed Unreal package as an ordinary byte
/// stream is not compatible with Project Milan's package-mode deltas.
pub trait MilanPackageCodec {
    /// Decompress an on-disk Unreal package into the exact byte stream exposed by
    /// MEPackage::GetDecompressedPackageStream.
    fn decompress_package(&self, package_path: &str, compressed: &[u8]) -> Result<Vec<u8>, String>;
    /// Re-open patched decompressed bytes with their real path and save through
    /// LEC's package serializer. MilanDelta callers must pass true.
    fn serialize_package(&self, package_path: &str, decompressed: &[u8], compress: bool) -> Result<Vec<u8>, String>;

    /// Decode a compressed TLK. Production codecs may override this to delegate
    /// to the pinned LEC bridge; the native codec is the deterministic fallback.
    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<crate::tlk::TlkXmlEntry>, String> {
        crate::tlk::MilanTlkDecoder::decode_tlk(&crate::tlk::LecTlkCodec, compressed)
    }

    /// Encode a TLK. Production codecs should use the pinned LEC bridge so
    /// Huffman tie-breaking and compressed bytes match upstream exactly.
    fn encode_tlk(&self, entries: &[crate::tlk::TlkXmlEntry]) -> Result<Vec<u8>, String> {
        crate::tlk::MilanTlkEncoder::encode_tlk(&crate::tlk::LecTlkCodec, entries)
    }
}

/// Adapter allowing the TLK delta path to use the same selected LEC backend as
/// Unreal package operations without coupling the TLK module to package APIs.
pub struct PackageTlkCodecAdapter<'a, C: MilanPackageCodec>(pub &'a C);

impl<C: MilanPackageCodec> crate::tlk::MilanTlkDecoder for PackageTlkCodecAdapter<'_, C> {
    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<crate::tlk::TlkXmlEntry>, String> {
        self.0.decode_tlk(compressed)
    }
}

impl<C: MilanPackageCodec> crate::tlk::MilanTlkEncoder for PackageTlkCodecAdapter<'_, C> {
    fn encode_tlk(&self, entries: &[crate::tlk::TlkXmlEntry]) -> Result<Vec<u8>, String> {
        self.0.encode_tlk(entries)
    }
}

/// Apply a package-mode JPatch using an LEC-compatible codec. Verification is
/// performed on decompressed source and destination bytes, before serialization.
pub fn apply_verified_package_patch<C, S, P>(
    codec: &C, package_path: &str, source: &mut S, patch: &mut P,
    expected: &DeltaVerification, compress: bool,
) -> Result<Vec<u8>, String>
where C: MilanPackageCodec, S: Read + Seek, P: Read + Seek {
    if !valid_hex(&expected.source_sha256, 64) || !valid_hex(&expected.destination_sha256, 64) {
        return Err("package patch source or destination SHA-256 is malformed".into());
    }
    source.seek(SeekFrom::Start(0)).map_err(|e| format!("cannot rewind package source: {e}"))?;
    let mut compressed = Vec::new();
    source.read_to_end(&mut compressed).map_err(|e| format!("cannot read package source: {e}"))?;
    let decompressed = codec.decompress_package(package_path, &compressed)?;
    let (source_size, source_hash) = hash_seekable(&mut std::io::Cursor::new(&decompressed))?;
    if source_size != expected.source_size {
        return Err(format!("package patch source size mismatch: expected {}, found {source_size}", expected.source_size));
    }
    if !source_hash.eq_ignore_ascii_case(&expected.source_sha256) {
        return Err(format!("package patch source SHA-256 mismatch: expected {}, found {source_hash}", expected.source_sha256));
    }
    patch.seek(SeekFrom::Start(0)).map_err(|e| format!("cannot rewind package patch: {e}"))?;
    let mut patch_bytes = Vec::new();
    patch.read_to_end(&mut patch_bytes).map_err(|e| format!("cannot read package patch: {e}"))?;
    let mut source_cursor = std::io::Cursor::new(decompressed);
    let mut patch_cursor = std::io::Cursor::new(patch_bytes);
    let mut patched = Vec::new();
    crate::jpatch::apply_jpatch(&mut source_cursor, &mut patch_cursor, &mut patched)?;
    let (destination_size, destination_hash) = hash_seekable(&mut std::io::Cursor::new(&patched))?;
    if destination_size != expected.destination_size {
        return Err(format!("package patch destination size mismatch: expected {}, found {destination_size}", expected.destination_size));
    }
    if !destination_hash.eq_ignore_ascii_case(&expected.destination_sha256) {
        return Err(format!("package patch destination SHA-256 mismatch: expected {}, found {destination_hash}", expected.destination_sha256));
    }
    let serialized = codec.serialize_package(package_path, &patched, compress)?;
    if serialized.is_empty() { return Err("package codec returned an empty serialized package".into()); }

    // Re-open the exact serialized bytes and verify that LEC's package
    // serializer preserved the patched decompressed stream. This catches
    // invalid compressed output and serializers that silently alter data.
    let reopened = codec.decompress_package(package_path, &serialized)?;
    let (reopened_size, reopened_hash) = hash_seekable(&mut std::io::Cursor::new(&reopened))?;
    if reopened_size != expected.destination_size {
        return Err(format!("serialized package round-trip size mismatch: expected {}, found {reopened_size}", expected.destination_size));
    }
    if !reopened_hash.eq_ignore_ascii_case(&expected.destination_sha256) {
        return Err(format!("serialized package round-trip SHA-256 mismatch: expected {}, found {reopened_hash}", expected.destination_sha256));
    }
    Ok(serialized)
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read_json(path: &Path, label: &str) -> Result<Vec<u8>, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {label} {}: {e}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{label} must be a regular file: {}", path.display()));
    }
    if metadata.len() > 64 * 1024 * 1024 {
        return Err(format!("{label} exceeds the 64 MiB safety limit"));
    }
    fs::read(path).map_err(|e| format!("cannot read {label} {}: {e}", path.display()))
}

// Upstream names this field `signature`, but its value is a SHA-256 digest of the serialized body, not an asymmetric signature.\n// This detects accidental corruption; it does not authenticate the publisher against an attacker who can rewrite the manifest.\n// Upstream names this field `signature`, but its value is a SHA-256 digest of the serialized body, not an asymmetric signature.
// This detects accidental corruption; it does not authenticate the publisher against an attacker who can rewrite the manifest.
fn verify_signature<T: Serialize>(body: &T, signature: &str, label: &str) -> Result<(), String> {
    let bytes = serde_json::to_vec(body)
        .map_err(|e| format!("cannot serialize {label} signed body: {e}"))?;
    let expected = sha256_hex(&bytes);
    if !expected.eq_ignore_ascii_case(signature) {
        return Err(format!("{label} SHA-256 digest mismatch: expected {expected}, found {signature}"));
    }
    Ok(())
}

/// Validates an upstream manifest path and returns its normalized relative path.
/// Both slash styles are accepted as separators, but absolute paths, drive
/// prefixes, traversal, empty segments and NULs are rejected.
pub fn validate_manifest_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("manifest path is empty or contains NUL".into());
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/')
        || normalized.starts_with("//")
        || normalized.split('/').any(|part| part.is_empty() || part == "." || part == ".." || part.contains(':'))
    {
        return Err(format!("unsafe manifest path: {raw}"));
    }
    let path = Path::new(&normalized);
    if path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err(format!("unsafe manifest path: {raw}"));
    }
    Ok(path.to_path_buf())
}

fn safe_file_path(root: &Path, relative: &str, label: &str) -> Result<PathBuf, String> {
    let root_metadata = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect {label} root {}: {e}", root.display()))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(format!("{label} root must be a real directory: {}", root.display()));
    }
    let relative = validate_manifest_path(relative)?;
    let mut current = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current)
            .map_err(|e| format!("{label} path component is missing or unreadable ({}): {e}", current.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("{label} path traverses a symbolic link: {}", current.display()));
        }
        if index + 1 < components.len() && !metadata.is_dir() {
            return Err(format!("{label} parent component is not a directory: {}", current.display()));
        }
    }
    Ok(current)
}

fn checked_file(root: &Path, relative: &str, label: &str, expected_size: Option<u64>) -> Result<(), String> {
    let path = safe_file_path(root, relative, label)?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|e| format!("{label} is missing or unreadable ({relative}): {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{label} is not a regular file: {relative}"));
    }
    if let Some(expected) = expected_size {
        if metadata.len() != expected {
            return Err(format!("{label} size mismatch for {relative}: expected {expected}, found {}", metadata.len()));
        }
    }
    Ok(())
}

fn validate_unique_output(path: &str, outputs: &mut HashSet<String>) -> Result<(), String> {
    validate_manifest_path(path)?;
    let key = path.replace('\\', "/").to_ascii_lowercase();
    if !outputs.insert(key) {
        return Err(format!("slash manifest writes the same path more than once: {path}"));
    }
    Ok(())
}

/// Verify the signed Project Milan manifests and every referenced patch/payload
/// file. This is a read-only preflight; it does not inspect or modify the game.
pub fn preflight_milan_delta(milan_delta_root: &Path) -> Result<ManifestPreflight, String> {
    let delta_path = safe_file_path(milan_delta_root, "manifest.json", "MilanDelta manifest")?;
    let slash_path = safe_file_path(milan_delta_root, "slash.json", "Milan slash manifest")?;

    let delta_bytes = read_json(&delta_path, "MilanDelta manifest")?;
    let delta: MilanDeltaManifest = serde_json::from_slice(&delta_bytes)
        .map_err(|e| format!("cannot parse MilanDelta manifest: {e}"))?;
    if !delta.body.milan {
        return Err("MilanDelta manifest does not declare milan=true".into());
    }
    if delta.body.version != MILAN_DELTA_VERSION && delta.body.version != MILAN_DELTA_VERSION_LEGACY {
        return Err(format!("unsupported MilanDelta manifest version {}; supported versions are 0.1 and 0.2", delta.body.version));
    }
    verify_signature(&delta.body, &delta.signature, "MilanDelta manifest")?;

    let mut delta_outputs = HashSet::new();
    for entry in &delta.body.deltas {
        validate_unique_output(&entry.filename, &mut delta_outputs)?;
        let delta_file = safe_file_path(milan_delta_root, &entry.delta, "MilanDelta patch")?;
        let metadata = fs::symlink_metadata(&delta_file)
            .map_err(|e| format!("MilanDelta patch {} is missing: {e}", entry.delta))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!("MilanDelta patch is not a regular file: {}", entry.delta));
        }
        if entry.sourcesize == 0 || entry.destsize == 0
            || !valid_hex(&entry.sourcehash, 64) || !valid_hex(&entry.desthash, 64)
        {
            return Err(format!("MilanDelta entry {} has invalid size/hash metadata", entry.filename));
        }
        if let Some(format) = &entry.format {
            if format != "tlk-xml-v1" || !entry.filename.to_ascii_lowercase().ends_with(".tlk") {
                return Err(format!("MilanDelta entry {} has unsupported preprocessing format {format}", entry.filename));
            }
        }
    }

    let slash_bytes = read_json(&slash_path, "Milan slash manifest")?;
    let slash: MilanSlashManifest = serde_json::from_slice(&slash_bytes)
        .map_err(|e| format!("cannot parse Milan slash manifest: {e}"))?;
    if !slash.body.milanslash {
        return Err("Milan slash manifest does not declare milanslash=true".into());
    }
    if slash.body.version != MILAN_SLASH_VERSION {
        return Err(format!("unsupported Milan slash manifest version {}; expected 0.3", slash.body.version));
    }
    verify_signature(&slash.body, &slash.signature, "Milan slash manifest")?;

    let mut outputs = HashSet::new();
    let mut verified_payloads = 0usize;
    let mut verified_slash_deltas = 0usize;
    for build in &slash.body.builds {
        validate_unique_output(&build.filename, &mut outputs)?;
        if build.sources.is_empty() {
            return Err(format!("slash build {} has no sources", build.filename));
        }
        for source in &build.sources {
            validate_manifest_path(&source.filename)?;
            if source.payload {
                checked_file(milan_delta_root, &source.filename, "slash payload", Some(source.size))?;
                verified_payloads += 1;
            }
        }
        let mut total = 0u64;
        for segment in &build.segments {
            let [source_index, offset, length] = *segment;
            if source_index < 0 || source_index as usize >= build.sources.len()
                || offset < 0 || length <= 0
            {
                return Err(format!("slash build {} contains an invalid [source, offset, length] segment", build.filename));
            }
            let source_size = build.sources[source_index as usize].size;
            let end = (offset as u64).checked_add(length as u64)
                .ok_or_else(|| format!("slash build {} segment overflows", build.filename))?;
            if end > source_size {
                return Err(format!("slash build {} segment exceeds source {}", build.filename, build.sources[source_index as usize].filename));
            }
            total = total.checked_add(length as u64)
                .ok_or_else(|| format!("slash build {} output size overflows", build.filename))?;
        }
        if total != build.destsize || !valid_hex(&build.desthash, 64) {
            return Err(format!("slash build {} has inconsistent output size/hash metadata", build.filename));
        }
    }
    for patch in &slash.body.patches {
        validate_unique_output(&patch.filename, &mut outputs)?;
        if patch.mode != "package" && patch.mode != "raw" {
            return Err(format!("slash patch {} has unsupported mode {}", patch.filename, patch.mode));
        }
        validate_manifest_path(&patch.filename)?;
        let delta_file = safe_file_path(milan_delta_root, &patch.delta, "slash patch")?;
        let metadata = fs::symlink_metadata(&delta_file)
            .map_err(|e| format!("slash patch {} is missing: {e}", patch.delta))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!("slash patch is not a regular file: {}", patch.delta));
        }
        if patch.sourcefilesize == 0 || patch.sourcesize == 0 || patch.destsize == 0
            || !valid_hex(&patch.sourcefilehash, 64) || !valid_hex(&patch.sourcehash, 64) || !valid_hex(&patch.desthash, 64)
        {
            return Err(format!("slash patch {} has invalid size/hash metadata", patch.filename));
        }
        verified_slash_deltas += 1;
    }
    for deletion in &slash.body.deletions {
        validate_manifest_path(&deletion.filename)?;
        let key = deletion.filename.replace('\\', "/").to_ascii_lowercase();
        if outputs.contains(&key) {
            return Err(format!("slash manifest both writes and deletes {}", deletion.filename));
        }
    }
    let mut final_paths = HashSet::new();
    for file in &slash.body.finalfiles {
        validate_manifest_path(&file.filename)?;
        let key = file.filename.replace('\\', "/").to_ascii_lowercase();
        if !final_paths.insert(key) {
            return Err(format!("slash finalfiles contains a case-insensitive duplicate: {}", file.filename));
        }
        if !valid_hex(&file.hash, 64) || file.size == 0 {
            return Err(format!("slash finalfiles entry {} has invalid size/hash metadata", file.filename));
        }
        if let Some(md5) = &file.md5 {
            if !valid_hex(md5, 32) {
                return Err(format!("slash finalfiles entry {} has invalid MD5 metadata", file.filename));
            }
        }
    }

    Ok(ManifestPreflight {
        delta_version: delta.body.version,
        delta_count: delta.body.deltas.len(),
        slash_version: slash.body.version,
        slash_build_count: slash.body.builds.len(),
        slash_patch_count: slash.body.patches.len(),
        slash_deletion_count: slash.body.deletions.len(),
        final_file_count: slash.body.finalfiles.len(),
        verified_delta_files: delta.body.deltas.len(),
        verified_slash_payloads: verified_payloads,
        verified_slash_deltas,
    })
}

#[cfg(test)]
mod package_codec_tests {
    use super::*;
    use std::io::Cursor;
    struct IdentityCodec;
    impl MilanPackageCodec for IdentityCodec {
        fn decompress_package(&self, _path: &str, bytes: &[u8]) -> Result<Vec<u8>, String> { Ok(bytes.to_vec()) }
        fn serialize_package(&self, _path: &str, bytes: &[u8], compress: bool) -> Result<Vec<u8>, String> {
            assert!(compress);
            Ok(bytes.to_vec())
        }
    }
    #[test]
    fn package_patch_verifies_decompressed_source_and_result() {
        let mut source = Cursor::new(b"abc".to_vec());
        let mut patch = Cursor::new(vec![0xA7, 0xA6, b'x', b'y', b'z']);
        let expected = DeltaVerification {
            source_size: 3,
            source_sha256: format!("{:x}", Sha256::digest(b"abc")),
            destination_size: 3,
            destination_sha256: format!("{:x}", Sha256::digest(b"xyz")),
        };
        let result = apply_verified_package_patch(&IdentityCodec, "BioGame/test.pcc", &mut source, &mut patch, &expected, true).unwrap();
        assert_eq!(result, b"xyz");
    }
    #[test]
    fn package_patch_rejects_bad_decompressed_source_hash() {
        let mut source = Cursor::new(b"abc".to_vec());
        let mut patch = Cursor::new(vec![0xA7, 0xA6, b'x', b'y', b'z']);
        let expected = DeltaVerification {
            source_size: 3, source_sha256: "0".repeat(64),
            destination_size: 3, destination_sha256: format!("{:x}", Sha256::digest(b"xyz")),
        };
        assert!(apply_verified_package_patch(&IdentityCodec, "BioGame/test.pcc", &mut source, &mut patch, &expected, true).is_err());
    }
}

#[cfg(test)]
mod package_roundtrip_tests {
    use super::*;

    struct CorruptingCodec;
    impl MilanPackageCodec for CorruptingCodec {
        fn decompress_package(&self, _path: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
            Ok(bytes.to_vec())
        }
        fn serialize_package(&self, _path: &str, _bytes: &[u8], _compress: bool) -> Result<Vec<u8>, String> {
            Ok(b"corrupted".to_vec())
        }
    }

    #[test]
    fn package_patch_rejects_serialized_output_that_does_not_round_trip() {
        let source = b"abc";
        let patch_bytes = [0xA7, 0xA6, b'x', b'y', b'z'];
        let expected = DeltaVerification {
            source_size: 3,
            source_sha256: format!("{:x}", Sha256::digest(source)),
            destination_size: 3,
            destination_sha256: format!("{:x}", Sha256::digest(b"xyz")),
        };
        let error = apply_verified_package_patch(
            &CorruptingCodec,
            "BioGame/test.pcc",
            &mut std::io::Cursor::new(source),
            &mut std::io::Cursor::new(patch_bytes),
            &expected,
            true,
        ).unwrap_err();
        assert!(error.contains("round-trip"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn applies_raw_delta_only_after_source_and_destination_verification() {
        use std::io::Cursor;
        let source_bytes = b"abc".to_vec();
        let patch_bytes = vec![0xA7, 0xA6, b'x', b'y', b'z'];
        let expected = DeltaVerification {
            source_size: 3,
            source_sha256: sha256_hex(&source_bytes),
            destination_size: 3,
            destination_sha256: sha256_hex(b"xyz"),
        };
        let mut source = Cursor::new(source_bytes);
        let mut patch = Cursor::new(patch_bytes);
        let mut output = Cursor::new(Vec::new());
        apply_verified_raw_delta(&mut source, &mut patch, &mut output, &expected).unwrap();
        assert_eq!(output.into_inner(), b"xyz");
    }

    #[test]
    fn refuses_raw_delta_when_source_hash_does_not_match() {
        use std::io::Cursor;
        let mut source = Cursor::new(b"abc".to_vec());
        let mut patch = Cursor::new(vec![0xA7, 0xA6, b'x']);
        let mut output = Cursor::new(Vec::new());
        let expected = DeltaVerification {
            source_size: 3,
            source_sha256: "0".repeat(64),
            destination_size: 1,
            destination_sha256: sha256_hex(b"x"),
        };
        assert!(apply_verified_raw_delta(&mut source, &mut patch, &mut output, &expected).is_err());
        assert!(output.get_ref().is_empty());
    }

    #[test]
    fn rejects_absolute_traversal_drive_and_empty_segments() {
        for path in ["/etc/passwd", "../outside", "a/../../outside", "C:/Windows/x", "a//b", "a/./b"] {
            assert!(validate_manifest_path(path).is_err(), "accepted {path}");
        }
    }


    #[test]
    fn verifies_signed_empty_upstream_manifests_without_writing() {
        let root = std::env::temp_dir().join(format!("ferrum-milan-preflight-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let delta_body = MilanDeltaSignableBody {
            milan: true,
            version: MILAN_DELTA_VERSION,
            deltas: Vec::new(),
        };
        let delta_signature = sha256_hex(&serde_json::to_vec(&delta_body).unwrap());
        let delta_manifest = MilanDeltaManifest { body: delta_body, signature: delta_signature };
        fs::write(root.join("manifest.json"), serde_json::to_vec(&delta_manifest).unwrap()).unwrap();

        let slash_body = MilanSlashSignableBody {
            milanslash: true,
            version: MILAN_SLASH_VERSION,
            builds: Vec::new(),
            patches: Vec::new(),
            deletions: Vec::new(),
            finalfiles: Vec::new(),
        };
        let slash_signature = sha256_hex(&serde_json::to_vec(&slash_body).unwrap());
        let slash_manifest = MilanSlashManifest { body: slash_body, signature: slash_signature };
        fs::write(root.join("slash.json"), serde_json::to_vec(&slash_manifest).unwrap()).unwrap();

        let result = preflight_milan_delta(&root).unwrap();
        assert_eq!(result.delta_count, 0);
        assert_eq!(result.slash_build_count, 0);
        assert_eq!(result.verified_delta_files, 0);
        assert_eq!(result.verified_slash_payloads, 0);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accepts_normal_windows_and_unix_relative_paths() {
        assert_eq!(validate_manifest_path("BioGame\\CookedPCConsole\\Core.pcc").unwrap(), PathBuf::from("BioGame/CookedPCConsole/Core.pcc"));
        assert_eq!(validate_manifest_path("BioGame/CookedPCConsole/Core.pcc").unwrap(), PathBuf::from("BioGame/CookedPCConsole/Core.pcc"));
    }
}
