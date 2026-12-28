//! Native implementation of the ME3Tweaks Project Milan LMP Delta updater.
//!
//! This follows the upstream LMPUpdateFormat v2 and LMPUpdater semantics:
//! - online manifest at /lmp/updates/updatecheck
//! - split 7z archive parts validated by SHA-256 and length
//! - outer archive contains .lmpmanifest and .lmpdelta
//! - LMPD header binds the binary bundle to the exact JSON manifest
//! - payload regions are verified before operations are applied
//! - source library files are hash-checked before any output is staged
//! - write/copy/rawdelta/pkgdelta/tfcbuild operations are supported
//! - every produced file is checked against the final inventory
//!
//! The updater can operate directly on a selected deployed LMP directory.
//! The user-selected starting version selects the official delta; source and
//! final inventories are still verified before the staged tree is published.

use crate::installer::MilanPackageCodec;
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

const ONLINE_MANIFEST_URL: &str = "https://me3tweaks.com/lmp/updates/updatecheck";
const LMP_UPDATE_FORMAT_VERSION: u8 = 2;
const BUNDLE_HEADER_SIZE: u64 = 37;
const MAX_ONLINE_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const MAX_BUNDLE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_FINAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 128 * 1024 * 1024;
const MAX_FILES: usize = 500_000;
const MAX_DIRECTORIES: usize = 200_000;
const MAX_OPERATIONS: usize = 500_000;
const MAX_SINGLE_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_RANGE_TABLE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PACKAGE_DELTA_INPUT_BYTES: u64 = 1024 * 1024 * 1024;
static DELTA_WORKSPACE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
const DOWNLOAD_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
struct OnlineManifest {
    #[serde(rename = "schemaversion")]
    schema_version: u32,
    #[serde(rename = "modname")]
    mod_name: String,
    #[serde(rename = "moddev", default)]
    mod_developer: String,
    #[serde(rename = "latestversion")]
    latest_version: String,
    #[serde(rename = "changelog", default)]
    changelog: String,
    #[serde(rename = "changelogurl", default)]
    changelog_url: String,
    #[serde(rename = "fullreleaseurl", default)]
    full_release_url: String,
    #[serde(rename = "updates", default)]
    updates: Vec<OnlineDelta>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct OnlineDelta {
    #[serde(rename = "fromversion")]
    from_version: String,
    #[serde(rename = "toversion")]
    to_version: String,
    #[serde(rename = "formatversion")]
    format_version: u8,
    #[serde(rename = "playtest", default)]
    playtest: bool,
    #[serde(rename = "size")]
    size: u64,
    #[serde(rename = "sha256")]
    sha256: String,
    #[serde(rename = "bundlesize")]
    bundle_size: u64,
    #[serde(rename = "finalsize")]
    final_size: u64,
    #[serde(rename = "parts", default)]
    parts: Vec<OnlineDeltaPart>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct OnlineDeltaPart {
    #[serde(rename = "size")]
    size: u64,
    #[serde(rename = "sha256")]
    sha256: String,
    #[serde(rename = "urls", default)]
    urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LmpDeltaUpdateCheck {
    pub status: String,
    pub installed_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub delta_available: bool,
    /// Stable v2 edges advertised by the upstream service, for diagnosing gaps in a requested chain.
    pub available_stable_delta_edges: Vec<String>,
    pub delta_from_version: Option<String>,
    pub delta_to_version: Option<String>,
    pub delta_archive_size: Option<u64>,
    pub delta_bundle_size: Option<u64>,
    pub final_mod_size: Option<u64>,
    pub delta_format_version: Option<u8>,
    pub changelog: String,
    pub changelog_url: String,
    pub full_release_url: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LmpDeltaBuildResult {
    pub status: String,
    pub source_root: String,
    pub staging_root: String,
    pub installed_version: String,
    pub updated_version: String,
    pub archive_sha256: String,
    pub bundle_sha256: String,
    pub source_file_count: usize,
    pub final_file_count: usize,
    pub operation_count: usize,
    pub output_size: u64,
    pub explanation: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UpdateManifest {
    #[serde(rename = "formatversion")]
    format_version: u8,
    #[serde(rename = "game", default = "default_game")]
    game: String,
    #[serde(rename = "modname")]
    mod_name: String,
    #[serde(rename = "moddev", default)]
    mod_developer: String,
    #[serde(rename = "fromversion")]
    from_version: String,
    #[serde(rename = "toversion")]
    to_version: String,
    #[serde(rename = "bundlelength")]
    bundle_length: u64,
    #[serde(rename = "sourcefiles")]
    source_files: Vec<UpdateFileEntry>,
    #[serde(rename = "finalfiles")]
    final_files: Vec<UpdateFileEntry>,
    #[serde(rename = "directories", default)]
    directories: Vec<String>,
    #[serde(rename = "operations")]
    operations: Vec<UpdateOperation>,
}

fn default_game() -> String { "LMP".to_owned() }

#[derive(Debug, Clone, Deserialize)]
struct UpdateFileEntry {
    #[serde(rename = "path")]
    path: String,
    #[serde(rename = "size")]
    size: u64,
    #[serde(rename = "sha256")]
    sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UpdatePayload {
    #[serde(rename = "offset")]
    offset: u64,
    #[serde(rename = "length")]
    length: u64,
    #[serde(rename = "sha256")]
    sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
struct UpdateOperation {
    #[serde(rename = "op")]
    op: String,
    #[serde(rename = "path")]
    path: String,
    #[serde(rename = "source")]
    source: Option<String>,
    #[serde(rename = "sources", default)]
    sources: Vec<String>,
    #[serde(rename = "payload")]
    payload: Option<UpdatePayload>,
    #[serde(rename = "ranges")]
    ranges: Option<UpdatePayload>,
    #[serde(rename = "decompsourcesha256")]
    decompressed_source_sha256: Option<String>,
    #[serde(rename = "decompdestsha256")]
    decompressed_dest_sha256: Option<String>,
}

#[derive(Debug, Clone)]
struct UpdateBundleFiles {
    manifest_path: PathBuf,
    bundle_path: PathBuf,
    manifest_bytes: Vec<u8>,
    manifest: UpdateManifest,
}

struct BundleReader {
    path: PathBuf,
    length: u64,
}

impl BundleReader {
    fn open_payload(&self, payload: &UpdatePayload) -> Result<PayloadWindow, String> {
        let end = payload.offset.checked_add(payload.length)
            .ok_or("LMP Delta payload offset overflows")?;
        if payload.offset < BUNDLE_HEADER_SIZE || payload.length == 0 || end > self.length {
            return Err("LMP Delta payload points outside the binary bundle".into());
        }
        let file = File::open(&self.path)
            .map_err(|error| format!("cannot open LMP Delta bundle payload: {error}"))?;
        Ok(PayloadWindow { file, start: payload.offset, length: payload.length, position: 0 })
    }

    fn verify_payloads(&self, manifest: &UpdateManifest) -> Result<(), String> {
        for operation in &manifest.operations {
            if let Some(payload) = &operation.payload {
                self.verify_payload(payload)?;
            }
            if let Some(ranges) = &operation.ranges {
                self.verify_payload(ranges)?;
            }
        }
        Ok(())
    }

    fn verify_payload(&self, payload: &UpdatePayload) -> Result<(), String> {
        validate_hash(&payload.sha256, "LMP Delta payload")?;
        let mut input = self.open_payload(payload)?;
        let digest = sha256_reader(&mut input)?;
        if !digest.eq_ignore_ascii_case(&payload.sha256) {
            return Err(format!(
                "LMP Delta payload at offset {} failed SHA-256 verification",
                payload.offset
            ));
        }
        Ok(())
    }

    fn read_payload_limited(&self, payload: &UpdatePayload, limit: u64) -> Result<Vec<u8>, String> {
        if payload.length > limit {
            return Err(format!("LMP Delta payload exceeds the {} byte safety limit", limit));
        }
        let capacity = usize::try_from(payload.length)
            .map_err(|_| "LMP Delta payload does not fit in memory on this platform")?;
        let mut bytes = Vec::with_capacity(capacity);
        self.open_payload(payload)?.read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read LMP Delta payload: {error}"))?;
        if bytes.len() as u64 != payload.length {
            return Err("LMP Delta payload was truncated while reading".into());
        }
        Ok(bytes)
    }
}

struct PayloadWindow {
    file: File,
    start: u64,
    length: u64,
    position: u64,
}

impl Read for PayloadWindow {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.length.saturating_sub(self.position);
        if remaining == 0 { return Ok(0); }
        let count = buffer.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
        self.file.seek(SeekFrom::Start(self.start + self.position))?;
        let read = self.file.read(&mut buffer[..count])?;
        self.position = self.position.saturating_add(read as u64);
        Ok(read)
    }
}

impl Seek for PayloadWindow {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let next = match position {
            SeekFrom::Start(value) => value as i128,
            SeekFrom::Current(value) => self.position as i128 + value as i128,
            SeekFrom::End(value) => self.length as i128 + value as i128,
        };
        if next < 0 || next > self.length as i128 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek outside LMP Delta payload window"));
        }
        self.position = next as u64;
        Ok(self.position)
    }
}

fn validate_hash(value: &str, label: &str) -> Result<(), String> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{label} SHA-256 is malformed"));
    }
    Ok(())
}

fn sha256_reader(reader: &mut impl Read) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; DOWNLOAD_BUFFER_BYTES];
    loop {
        let count = reader.read(&mut buffer).map_err(|error| format!("cannot hash data: {error}"))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect file {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{} must be a regular file, not a symlink", path.display()));
    }
    let mut file = File::open(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let opened = file.metadata().map_err(|error| format!("cannot inspect opened file: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
            return Err(format!("{} changed while being opened", path.display()));
        }
    }
    let digest = sha256_reader(&mut file)?;
    Ok((metadata.len(), digest))
}

fn numeric_version_parts(version: &str) -> Option<Vec<u64>> {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() { return None; }
    let parts = trimmed.split('.');
    let mut result = Vec::new();
    for part in parts {
        let numeric = part.split(|character: char| !character.is_ascii_digit()).next()?;
        if numeric.is_empty() { return None; }
        result.push(numeric.parse::<u64>().ok()?);
    }
    Some(result)
}

fn versions_equal(left: &str, right: &str) -> bool {
    match (numeric_version_parts(left), numeric_version_parts(right)) {
        (Some(left), Some(right)) => {
            let count = left.len().max(right.len());
            (0..count).all(|index| left.get(index).copied().unwrap_or(0) == right.get(index).copied().unwrap_or(0))
        }
        _ => left.trim().eq_ignore_ascii_case(right.trim()),
    }
}

fn version_is_newer(left: &str, right: &str) -> bool {
    match (numeric_version_parts(left), numeric_version_parts(right)) {
        (Some(left), Some(right)) => {
            let count = left.len().max(right.len());
            for index in 0..count {
                match left.get(index).copied().unwrap_or(0).cmp(&right.get(index).copied().unwrap_or(0)) {
                    std::cmp::Ordering::Equal => continue,
                    std::cmp::Ordering::Greater => return true,
                    std::cmp::Ordering::Less => return false,
                }
            }
            false
        }
        _ => false,
    }
}

fn fetch_online_manifest(client: &Client) -> Result<OnlineManifest, String> {
    let response = client.get(ONLINE_MANIFEST_URL).send()
        .map_err(|error| format!("cannot reach the official LMP update service: {error}"))?;
    if response.url().scheme() != "https" {
        return Err("official LMP update service redirected to a non-HTTPS URL".into());
    }
    let response = response.error_for_status()
        .map_err(|error| format!("official LMP update service returned an error: {error}"))?;
    let bytes = read_response_limited(response, MAX_ONLINE_MANIFEST_BYTES, "online LMP update manifest")?;
    let manifest: OnlineManifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("official LMP update manifest is invalid JSON: {error}"))?;
    if manifest.schema_version != 1 {
        return Err(format!("official LMP update manifest schema {} is unsupported; this Ferrum build supports schema 1", manifest.schema_version));
    }
    if manifest.mod_name.trim().is_empty() || manifest.latest_version.trim().is_empty() {
        return Err("official LMP update manifest is missing its mod name or latest version".into());
    }
    Ok(manifest)
}

fn read_response_limited(mut response: Response, maximum: u64, label: &str) -> Result<Vec<u8>, String> {
    if response.content_length().is_some_and(|length| length > maximum) {
        return Err(format!("{label} exceeds the safety limit"));
    }
    let mut bytes = Vec::new();
    response.take(maximum.saturating_add(1)).read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    if bytes.len() as u64 > maximum {
        return Err(format!("{label} exceeds the safety limit"));
    }
    Ok(bytes)
}

fn build_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(1800))
        .redirect(Policy::limited(5))
        .user_agent(concat!("Ferrum-MassEffect-Module/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("cannot create LMP updater HTTP client: {error}"))
}

fn find_direct_stable_delta<'a>(online: &'a OnlineManifest, installed: &str) -> Option<&'a OnlineDelta> {
    online.updates.iter().find(|delta| {
        !delta.playtest
            && delta.format_version == LMP_UPDATE_FORMAT_VERSION
            && versions_equal(&delta.from_version, installed)
            && versions_equal(&delta.to_version, &online.latest_version)
            && !delta.parts.is_empty()
    })
}

/// Find the shortest stable v2 Delta path from the selected installed version
/// to the latest release. Each edge is an independently published upstream
/// Delta; the caller applies them in order and verifies every intermediate tree.
fn find_stable_delta_chain(online: &OnlineManifest, installed: &str) -> Option<Vec<OnlineDelta>> {
    use std::collections::VecDeque;

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back((installed.to_owned(), Vec::<OnlineDelta>::new()));
    visited.insert(installed.to_ascii_lowercase());

    while let Some((version, path)) = queue.pop_front() {
        if versions_equal(&version, &online.latest_version) {
            if !path.is_empty() { return Some(path); }
            continue;
        }

        for delta in online.updates.iter().filter(|candidate| {
            !candidate.playtest
                && candidate.format_version == LMP_UPDATE_FORMAT_VERSION
                && !candidate.parts.is_empty()
                && versions_equal(&candidate.from_version, &version)
                && version_is_newer(&candidate.to_version, &version)
        }) {
            let key = delta.to_version.to_ascii_lowercase();
            if !visited.insert(key) { continue; }
            let mut next_path = path.clone();
            next_path.push(delta.clone());
            queue.push_back((delta.to_version.clone(), next_path));
        }
    }
    None
}

fn validate_online_delta(delta: &OnlineDelta) -> Result<(), String> {
    validate_hash(&delta.sha256, "LMP update archive")?;
    if delta.format_version != LMP_UPDATE_FORMAT_VERSION {
        return Err(format!(
            "LMP Delta format {} is not supported by this Ferrum build; supported format is {}",
            delta.format_version, LMP_UPDATE_FORMAT_VERSION
        ));
    }
    if delta.size == 0 || delta.size > MAX_ARCHIVE_BYTES
        || delta.bundle_size < BUNDLE_HEADER_SIZE || delta.bundle_size > MAX_BUNDLE_BYTES
        || delta.final_size == 0 || delta.final_size > MAX_FINAL_BYTES
    {
        return Err("official LMP update manifest contains unsafe archive, bundle or final sizes".into());
    }
    if delta.parts.is_empty() || delta.parts.len() > 256 {
        return Err("official LMP update manifest contains an invalid number of download parts".into());
    }
    let mut part_total = 0u64;
    for part in &delta.parts {
        validate_hash(&part.sha256, "LMP update part")?;
        if part.size == 0 || part.size > MAX_ARCHIVE_BYTES || part.urls.is_empty() || part.urls.len() > 32 {
            return Err("official LMP update part has invalid size or download mirrors".into());
        }
        part_total = part_total.checked_add(part.size)
            .ok_or("official LMP update part sizes overflow")?;
        for raw in &part.urls {
            let url = reqwest::Url::parse(raw)
                .map_err(|error| format!("official LMP update mirror URL is invalid: {error}"))?;
            if url.scheme() != "https" || url.host_str().is_none() {
                return Err("official LMP update mirrors must use HTTPS".into());
            }
        }
    }
    if part_total != delta.size {
        return Err(format!(
            "official LMP update part sizes total {part_total} bytes, expected {}",
            delta.size
        ));
    }
    Ok(())
}

fn select_update(online: &OnlineManifest, installed: &str) -> Result<(Option<OnlineDelta>, LmpDeltaUpdateCheck), String> {
    if !version_is_newer(&online.latest_version, installed) {
        return Ok((None, LmpDeltaUpdateCheck {
            status: "up_to_date".into(),
            installed_version: installed.into(),
            latest_version: online.latest_version.clone(),
            update_available: false,
            delta_available: false,
            available_stable_delta_edges: online.updates.iter().filter(|delta| !delta.playtest && delta.format_version == LMP_UPDATE_FORMAT_VERSION && !delta.parts.is_empty()).map(|delta| format!("{} -> {}", delta.from_version, delta.to_version)).collect(),
            delta_from_version: None,
            delta_to_version: None,
            delta_archive_size: None,
            delta_bundle_size: None,
            final_mod_size: None,
            delta_format_version: None,
            changelog: online.changelog.clone(),
            changelog_url: online.changelog_url.clone(),
            full_release_url: online.full_release_url.clone(),
            explanation: "The installed LMP library version is already at the latest stable release.".into(),
        }));
    }
    let chain = find_stable_delta_chain(online, installed);
    let selected = chain.as_ref().and_then(|items| items.first()).cloned();
    let explanation = match chain.as_ref() {
        Some(items) if items.len() == 1 =>
            format!("A verified upstream LMP Delta update is available: {} -> {}.", items[0].from_version, items[0].to_version),
        Some(items) =>
            format!("A verified {}-step official LMP Delta chain is available: {}. Ferrum will apply and verify every intermediate version before publishing the final update.", items.len(),
                items.iter().map(|delta| format!("{} -> {}", delta.from_version, delta.to_version)).collect::<Vec<_>>().join(", ")),
        None => {
            let edges = online.updates.iter()
                .filter(|delta| !delta.playtest && delta.format_version == LMP_UPDATE_FORMAT_VERSION && !delta.parts.is_empty())
                .map(|delta| format!("{} -> {}", delta.from_version, delta.to_version))
                .collect::<Vec<_>>();
            if edges.is_empty() {
                "The official service advertises no stable v2 Delta edges. Ferrum cannot manufacture missing upstream Delta packages; use the official full release.".into()
            } else {
                format!(
                    "No complete stable Delta chain reaches {} from {}. Stable v2 edges advertised by the official service: {}. Ferrum will not apply an unrelated Delta; use the full release unless the missing intermediate edge is published.",
                    online.latest_version, installed, edges.join("; ")
                )
            }
        },
    };
    if let Some(delta) = &selected { validate_online_delta(delta)?; }
    let check = LmpDeltaUpdateCheck {
        status: if selected.is_some() { "delta_available" } else { "full_release_required" }.into(),
        installed_version: installed.into(),
        latest_version: online.latest_version.clone(),
        update_available: true,
        delta_available: selected.is_some(),
        available_stable_delta_edges: online.updates.iter().filter(|delta| !delta.playtest && delta.format_version == LMP_UPDATE_FORMAT_VERSION && !delta.parts.is_empty()).map(|delta| format!("{} -> {}", delta.from_version, delta.to_version)).collect(),
        delta_from_version: selected.as_ref().map(|delta| delta.from_version.clone()),
        delta_to_version: selected.as_ref().map(|delta| delta.to_version.clone()),
        delta_archive_size: selected.as_ref().map(|delta| delta.size),
        delta_bundle_size: selected.as_ref().map(|delta| delta.bundle_size),
        final_mod_size: selected.as_ref().map(|delta| delta.final_size),
        delta_format_version: selected.as_ref().map(|delta| delta.format_version),
        changelog: online.changelog.clone(),
        changelog_url: online.changelog_url.clone(),
        full_release_url: online.full_release_url.clone(),
        explanation,
    };
    Ok((selected, check))
}

/// Checks the official stable LMP update endpoint for an update applicable to
/// the supplied ME3Tweaks library-copy root (the folder containing ModDesc.ini).
pub fn check_library_update(library_root: &Path) -> Result<LmpDeltaUpdateCheck, String> {
    let metadata = crate::update::read_classic_mod_metadata(library_root)?;
    let installed = metadata.mod_version.as_deref().ok_or("LMP installed version is unavailable; enter it manually")?;
    check_installation_update_for_version(library_root, installed)
}

/// Checks the official service using a manually selected starting version.
/// The selected installation identity is checked here; source hashes verify
/// the actual installed files before any Delta is staged.
pub fn check_installation_update_for_version(
    installation_root: &Path,
    installed_version: &str,
) -> Result<LmpDeltaUpdateCheck, String> {
    let version = installed_version.trim();
    if version.is_empty() || version.len() > 64
        || !version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
    {
        return Err("Enter a valid installed LMP version (for example, 1.0.36)".into());
    }
    let metadata = crate::update::read_classic_mod_metadata(installation_root)?;
    let name = metadata.mod_name.as_deref().ok_or("selected folder has no LMP deployment metadata")?;
    if !name.eq_ignore_ascii_case("Legendary Edition Multiplayer") {
        return Err(format!("selected folder identifies {name}, not Legendary Edition Multiplayer"));
    }
    let client = build_client()?;
    let online = fetch_online_manifest(&client)?;
    let (_, check) = select_update(&online, version)?;
    if !online.mod_name.eq_ignore_ascii_case(name) {
        return Err(format!("official update service identifies '{}', but selected installation is '{}'", online.mod_name, name));
    }
    Ok(check)
}

fn download_to_file(client: &Client, url: &str, path: &Path, expected_size: u64, expected_hash: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| format!("invalid LMP update URL: {error}"))?;
    if parsed.scheme() != "https" {
        return Err("LMP update download URL must use HTTPS".into());
    }
    let response = client.get(parsed).send()
        .map_err(|error| format!("cannot download LMP update part: {error}"))?;
    if response.url().scheme() != "https" {
        return Err("LMP update download redirected to a non-HTTPS URL".into());
    }
    let mut response = response.error_for_status()
        .map_err(|error| format!("LMP update mirror returned an error: {error}"))?;
    if response.content_length().is_some_and(|length| length != expected_size) {
        return Err("LMP update mirror returned an unexpected content length".into());
    }

    let temp = path.with_extension("part.tmp");
    let _ = fs::remove_file(&temp);
    let mut output = OpenOptions::new().write(true).create_new(true).open(&temp)
        .map_err(|error| format!("cannot create temporary LMP update download: {error}"))?;
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    let mut buffer = vec![0u8; DOWNLOAD_BUFFER_BYTES];
    let result = (|| -> Result<(), String> {
        loop {
            let count = response.read(&mut buffer)
                .map_err(|error| format!("LMP update download stopped unexpectedly: {error}"))?;
            if count == 0 { break; }
            written = written.checked_add(count as u64)
                .ok_or("LMP update download size overflow")?;
            if written > expected_size {
                return Err("LMP update mirror sent more bytes than declared".into());
            }
            output.write_all(&buffer[..count])
                .map_err(|error| format!("cannot write LMP update download: {error}"))?;
            hasher.update(&buffer[..count]);
        }
        if written != expected_size {
            return Err(format!("LMP update part size mismatch: expected {expected_size}, received {written}"));
        }
        let actual_hash = format!("{:x}", hasher.finalize());
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            return Err("LMP update part failed SHA-256 verification".into());
        }
        output.sync_all().map_err(|error| format!("cannot flush LMP update part: {error}"))?;
        Ok(())
    })();
    drop(output);
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot publish verified LMP update part: {error}")
    })?;
    Ok(())
}

fn download_delta_archive(delta: &OnlineDelta) -> Result<PathBuf, String> {
    validate_online_delta(delta)?;
    let imports = crate::archive::data_root()?;
    let module_data = imports.parent().ok_or("cannot determine Ferrum Mass Effect data directory")?;
    let cache = module_data.join("lmp-delta-cache");
    fs::create_dir_all(&cache).map_err(|error| format!("cannot create LMP Delta cache: {error}"))?;
    let cache = cache.canonicalize().map_err(|error| format!("cannot resolve LMP Delta cache: {error}"))?;
    let archive_path = cache.join(format!("{}.7z", delta.sha256.to_ascii_lowercase()));
    if let Ok((size, hash)) = sha256_file(&archive_path) {
        if size == delta.size && hash.eq_ignore_ascii_case(&delta.sha256) {
            return Ok(archive_path);
        }
        let _ = fs::remove_file(&archive_path);
    }

    let client = build_client()?;
    let mut part_paths = Vec::with_capacity(delta.parts.len());
    for (index, part) in delta.parts.iter().enumerate() {
        let path = cache.join(format!("{}.part", part.sha256.to_ascii_lowercase()));
        let valid = sha256_file(&path).is_ok_and(|(size, hash)| {
            size == part.size && hash.eq_ignore_ascii_case(&part.sha256)
        });
        if !valid {
            let _ = fs::remove_file(&path);
            let mut last_error = "no valid HTTPS mirrors were listed".to_owned();
            let mut downloaded = false;
            for url in &part.urls {
                match download_to_file(&client, url, &path, part.size, &part.sha256) {
                    Ok(()) => { downloaded = true; break; }
                    Err(error) => last_error = error,
                }
            }
            if !downloaded {
                return Err(format!("could not download LMP update part {}: {last_error}", index + 1));
            }
        }
        part_paths.push(path);
    }

    if part_paths.len() == 1
        && delta.parts[0].size == delta.size
        && delta.parts[0].sha256.eq_ignore_ascii_case(&delta.sha256)
    {
        fs::copy(&part_paths[0], &archive_path)
            .map_err(|error| format!("cannot publish verified LMP update archive: {error}"))?;
    } else {
        let temp = archive_path.with_extension("7z.tmp");
        let _ = fs::remove_file(&temp);
        let mut output = OpenOptions::new().write(true).create_new(true).open(&temp)
            .map_err(|error| format!("cannot create combined LMP update archive: {error}"))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let result = (|| -> Result<(), String> {
            let mut buffer = vec![0u8; DOWNLOAD_BUFFER_BYTES];
            for part in &part_paths {
                let mut input = File::open(part)
                    .map_err(|error| format!("cannot open verified LMP update part: {error}"))?;
                loop {
                    let count = input.read(&mut buffer)
                        .map_err(|error| format!("cannot join LMP update parts: {error}"))?;
                    if count == 0 { break; }
                    total = total.checked_add(count as u64).ok_or("LMP update archive size overflow")?;
                    if total > delta.size { return Err("LMP update parts exceed the declared total size".into()); }
                    output.write_all(&buffer[..count]).map_err(|error| format!("cannot join LMP update parts: {error}"))?;
                    hasher.update(&buffer[..count]);
                }
            }
            let hash = format!("{:x}", hasher.finalize());
            if total != delta.size || !hash.eq_ignore_ascii_case(&delta.sha256) {
                return Err("joined LMP update archive does not match the official size and SHA-256".into());
            }
            output.sync_all().map_err(|error| format!("cannot flush joined LMP update archive: {error}"))?;
            Ok(())
        })();
        drop(output);
        if let Err(error) = result {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        fs::rename(&temp, &archive_path)
            .map_err(|error| format!("cannot publish joined LMP update archive: {error}"))?;
    }
    let (size, hash) = sha256_file(&archive_path)?;
    if size != delta.size || !hash.eq_ignore_ascii_case(&delta.sha256) {
        let _ = fs::remove_file(&archive_path);
        return Err("published LMP update archive failed final SHA-256 verification".into());
    }
    Ok(archive_path)
}

fn create_real_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err(format!("update staging path is not a real directory: {}", path.display())),
        Ok(_) => return Err(format!("update staging path already exists: {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect update staging path {}: {error}", path.display())),
    }
    fs::create_dir(path).map_err(|error| format!("cannot create update staging directory: {error}"))
}

fn validate_archive_entry_name(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("LMP update archive has an empty or NUL-containing entry".into());
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.starts_with('/')
        || trimmed.split('/').any(|part| part.is_empty() || part == "." || part == ".." || part.contains(':'))
    {
        return Err(format!("LMP update archive contains an unsafe path: {raw}"));
    }
    Ok(trimmed.to_owned())
}

fn write_extracted_file(root: &Path, name: &str, reader: &mut (impl Read + ?Sized), expected_size: u64) -> Result<PathBuf, String> {
    let relative = validate_archive_entry_name(name)?;
    // The official 7z contains named files such as Update.lmpmanifest and
    // Update.lmpdelta (sometimes inside a version-named directory). Match the
    // component suffix, not the complete basename.
    let extension = Path::new(&relative).extension()
        .and_then(|value| value.to_str())
        .ok_or("LMP update archive entry has no recognised component extension")?;
    let lower = extension.to_ascii_lowercase();
    if lower != "lmpmanifest" && lower != "lmpdelta" {
        return Err(format!("unexpected LMP update archive component: {relative}"));
    }
    if expected_size == 0 || expected_size > MAX_MANIFEST_BYTES.max(MAX_BUNDLE_BYTES) {
        return Err(format!("LMP update archive entry exceeds the extraction limit: {relative}"));
    }
    let destination = root.join(if lower == "lmpmanifest" { "update.lmpmanifest" } else { "update.lmpdelta" });
    let mut file = OpenOptions::new().write(true).create_new(true).open(&destination)
        .map_err(|error| format!("cannot create extracted LMP update component: {error}"))?;
    let mut limited = reader.take(expected_size.saturating_add(1));
    let written = io::copy(&mut limited, &mut file)
        .map_err(|error| format!("cannot extract LMP update component: {error}"))?;
    if written != expected_size {
        let _ = fs::remove_file(&destination);
        return Err(format!("extracted LMP update component size mismatch: expected {expected_size}, found {written}"));
    }
    file.sync_all().map_err(|error| format!("cannot flush extracted LMP update component: {error}"))?;
    Ok(destination)
}

fn extract_update_archive(archive_path: &Path, workspace: &Path) -> Result<UpdateBundleFiles, String> {
    use sevenz_rust2::{ArchiveReader, Password};
    create_real_dir(workspace)?;
    let mut archive = ArchiveReader::open(archive_path, Password::empty())
        .map_err(|error| format!("cannot open official LMP update 7z archive: {error}"))?;
    let mut manifest_path: Option<PathBuf> = None;
    let mut bundle_path: Option<PathBuf> = None;
    let mut names = HashSet::new();
    archive.for_each_entries(|entry, reader| {
        let raw = entry.name().to_owned();
        let safe = validate_archive_entry_name(&raw)
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
        let extension = Path::new(&safe).extension().and_then(|value| value.to_str())
            .unwrap_or_default().to_ascii_lowercase();
        if extension != "lmpmanifest" && extension != "lmpdelta" {
            return Ok(true);
        }
        if entry.is_directory() {
            return Err(sevenz_rust2::Error::Other(std::borrow::Cow::Owned(
                format!("LMP update component is a directory: {safe}")
            )));
        }
        let lower = extension.clone();
        if !names.insert(lower.clone()) {
            return Err(sevenz_rust2::Error::Other(std::borrow::Cow::Owned(
                format!("LMP update archive contains duplicate .{lower} entries")
            )));
        }
        let path = write_extracted_file(workspace, &safe, reader, entry.size())
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
        if lower == "lmpmanifest" { manifest_path = Some(path); }
        else { bundle_path = Some(path); }
        Ok(true)
    }).map_err(|error| format!("cannot extract LMP update archive: {error}"))?;
    let manifest_path = manifest_path.ok_or("LMP update archive does not contain a .lmpmanifest file")?;
    let bundle_path = bundle_path.ok_or("LMP update archive does not contain a .lmpdelta file")?;

    let (manifest_size, _) = sha256_file(&manifest_path)?;
    if manifest_size > MAX_MANIFEST_BYTES { return Err("LMP update manifest exceeds the size limit".into()); }
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|error| format!("cannot read extracted LMP update manifest: {error}"))?;
    let manifest: UpdateManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("LMP update manifest is invalid JSON: {error}"))?;
    validate_update_manifest(&manifest)?;
    let bundle_reader = BundleReader {
        path: bundle_path.clone(),
        length: fs::metadata(&bundle_path).map_err(|error| format!("cannot inspect LMP Delta bundle: {error}"))?.len(),
    };
    verify_bundle_header(&bundle_reader, &manifest_bytes, &manifest)?;
    bundle_reader.verify_payloads(&manifest)?;

    Ok(UpdateBundleFiles { manifest_path, bundle_path, manifest_bytes, manifest })
}

fn validate_update_manifest(manifest: &UpdateManifest) -> Result<(), String> {
    if manifest.format_version != LMP_UPDATE_FORMAT_VERSION {
        return Err(format!(
            "LMP update manifest format {} is unsupported; this Ferrum build supports format {}",
            manifest.format_version, LMP_UPDATE_FORMAT_VERSION
        ));
    }
    if !manifest.game.eq_ignore_ascii_case("LMP") {
        return Err(format!("LMP update manifest targets '{}', not LMP", manifest.game));
    }
    if manifest.mod_name.trim().is_empty() || manifest.from_version.trim().is_empty() || manifest.to_version.trim().is_empty() {
        return Err("LMP update manifest is missing its mod name or version range".into());
    }
    if manifest.bundle_length < BUNDLE_HEADER_SIZE || manifest.bundle_length > MAX_BUNDLE_BYTES {
        return Err("LMP update manifest declares an unsafe bundle length".into());
    }
    if manifest.source_files.is_empty() || manifest.source_files.len() > MAX_FILES
        || manifest.final_files.is_empty() || manifest.final_files.len() > MAX_FILES
        || manifest.operations.len() > MAX_OPERATIONS || manifest.directories.len() > MAX_DIRECTORIES
    {
        return Err("LMP update manifest contains an invalid file, directory or operation count".into());
    }
    let final_total = manifest.final_files.iter().try_fold(0u64, |total, file| {
        total.checked_add(file.size).ok_or("LMP update final size overflow")
    })?;
    if final_total > MAX_FINAL_BYTES || manifest.final_files.iter().any(|file| file.size > MAX_SINGLE_FILE_BYTES) {
        return Err("LMP update manifest declares unsafe output file sizes".into());
    }
    let mut sources = HashSet::new();
    for file in &manifest.source_files {
        validate_manifest_path(&file.path)?;
        validate_hash(&file.sha256, "LMP source file")?;
        if file.size > MAX_SINGLE_FILE_BYTES || !sources.insert(path_key(&file.path)) {
            return Err(format!("LMP update source inventory contains an invalid or duplicate path: {}", file.path));
        }
    }
    let mut finals = HashSet::new();
    for file in &manifest.final_files {
        validate_manifest_path(&file.path)?;
        validate_hash(&file.sha256, "LMP final file")?;
        if file.size > MAX_SINGLE_FILE_BYTES || !finals.insert(path_key(&file.path)) {
            return Err(format!("LMP update final inventory contains an invalid or duplicate path: {}", file.path));
        }
    }
    let mut output_paths = HashSet::new();
    for operation in &manifest.operations {
        validate_manifest_path(&operation.path)?;
        if !finals.contains(&path_key(&operation.path)) {
            return Err(format!("LMP update operation writes a file outside finalfiles: {}", operation.path));
        }
        if !output_paths.insert(path_key(&operation.path)) {
            return Err(format!("LMP update contains multiple operations for {}", operation.path));
        }
        match operation.op.as_str() {
            "write" => {
                if operation.payload.is_none() || operation.source.is_some() || !operation.sources.is_empty() || operation.ranges.is_some() {
                    return Err(format!("invalid write operation for {}", operation.path));
                }
            }
            "copy" | "rawdelta" | "pkgdelta" => {
                let source = operation.source.as_deref().ok_or_else(|| format!("{} operation has no source file", operation.op))?;
                validate_manifest_path(source)?;
                if operation.sources.len() > 0 || operation.ranges.is_some() {
                    return Err(format!("invalid {} source fields for {}", operation.op, operation.path));
                }
                if operation.op == "copy" && operation.payload.is_some() {
                    return Err(format!("copy operation unexpectedly contains a payload: {}", operation.path));
                }
                if operation.op != "copy" && operation.payload.is_none() {
                    return Err(format!("{} operation has no payload: {}", operation.op, operation.path));
                }
                if operation.op == "pkgdelta" {
                    validate_hash(operation.decompressed_source_sha256.as_deref().unwrap_or_default(), "package decompressed source")?;
                    validate_hash(operation.decompressed_dest_sha256.as_deref().unwrap_or_default(), "package decompressed destination")?;
                }
            }
            "tfcbuild" => {
                if operation.payload.is_none() || operation.ranges.is_none() || operation.sources.is_empty() || operation.source.is_some() {
                    return Err(format!("invalid tfcbuild operation for {}", operation.path));
                }
                for source in &operation.sources { validate_manifest_path(source)?; }
            }
            unknown => return Err(format!("LMP update operation '{unknown}' is not supported by this Ferrum build")),
        }
        if let Some(payload) = &operation.payload {
            validate_payload_range(payload, manifest.bundle_length)?;
        }
        if let Some(ranges) = &operation.ranges {
            validate_payload_range(ranges, manifest.bundle_length)?;
            if ranges.length > MAX_RANGE_TABLE_BYTES {
                return Err(format!("TFC range table is too large for {}", operation.path));
            }
        }
    }
    for final_file in &manifest.final_files {
        if !manifest.operations.iter().any(|operation| path_key(&operation.path) == path_key(&final_file.path)) {
            let source = manifest.source_files.iter()
                .find(|file| path_key(&file.path) == path_key(&final_file.path))
                .ok_or_else(|| format!("unchanged final file {} is absent from sourcefiles", final_file.path))?;
            if source.size != final_file.size || !source.sha256.eq_ignore_ascii_case(&final_file.sha256) {
                return Err(format!("unchanged file {} has different source and final metadata but no operation", final_file.path));
            }
        }
    }
    for directory in &manifest.directories {
        validate_manifest_path(directory)?;
    }
    Ok(())
}

fn validate_payload_range(payload: &UpdatePayload, bundle_length: u64) -> Result<(), String> {
    validate_hash(&payload.sha256, "LMP Delta payload")?;
    let end = payload.offset.checked_add(payload.length)
        .ok_or("LMP Delta payload range overflows")?;
    if payload.offset < BUNDLE_HEADER_SIZE || payload.length == 0 || end > bundle_length {
        return Err("LMP Delta payload range is outside the bundle".into());
    }
    Ok(())
}

fn verify_bundle_header(reader: &BundleReader, manifest_bytes: &[u8], manifest: &UpdateManifest) -> Result<(), String> {
    if reader.length != manifest.bundle_length {
        return Err(format!(
            "LMP Delta bundle length mismatch: manifest says {}, file has {}",
            manifest.bundle_length, reader.length
        ));
    }
    let mut file = File::open(&reader.path).map_err(|error| format!("cannot open LMP Delta bundle header: {error}"))?;
    let mut header = [0u8; BUNDLE_HEADER_SIZE as usize];
    file.read_exact(&mut header).map_err(|error| format!("LMP Delta bundle header is truncated: {error}"))?;
    if &header[..4] != b"LMPD" {
        return Err("selected .lmpdelta file does not contain the LMPD bundle magic".into());
    }
    if header[4] != manifest.format_version {
        return Err("LMP Delta header version does not match the manifest formatversion".into());
    }
    let manifest_hash = Sha256::digest(manifest_bytes);
    if header[5..] != manifest_hash[..] {
        return Err("LMP Delta bundle is not bound to the selected .lmpmanifest".into());
    }
    Ok(())
}

fn validate_manifest_path(raw: &str) -> Result<PathBuf, String> {
    let normalized = raw.replace('\\', "/");
    if normalized.is_empty() || normalized.contains('\0')
        || normalized.starts_with('/') || normalized.starts_with("//")
        || normalized.split('/').any(|part| part.is_empty() || part == "." || part == ".." || part.contains(':'))
    {
        return Err(format!("unsafe LMP Delta manifest path: {raw}"));
    }
    let path = Path::new(&normalized);
    if path.components().any(|component| !matches!(component, Component::Normal(_))) {
        return Err(format!("unsafe LMP Delta manifest path: {raw}"));
    }
    Ok(path.to_path_buf())
}

fn path_key(path: &str) -> String { path.replace('\\', "/").to_ascii_lowercase() }

fn safe_existing_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = validate_manifest_path(relative)?;
    let root_meta = fs::symlink_metadata(root).map_err(|error| format!("cannot inspect LMP source root: {error}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("LMP source library root must be a real directory".into());
    }
    let mut path = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        path.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("LMP source file is missing or unreadable ({}): {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("LMP source path traverses a symbolic link: {}", path.display()));
        }
        if index + 1 < components.len() && !metadata.is_dir() {
            return Err(format!("LMP source parent is not a directory: {}", path.display()));
        }
        if index + 1 == components.len() && !metadata.is_file() {
            return Err(format!("LMP source path is not a regular file: {}", path.display()));
        }
    }
    Ok(path)
}

fn safe_output_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = validate_manifest_path(relative)?;
    let mut path = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        path.push(component.as_os_str());
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
                return Err(format!("LMP update output parent is not a real directory: {}", path.display())),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound =>
                fs::create_dir(&path).map_err(|create| format!("cannot create LMP update output directory {}: {create}", path.display()))?,
            Err(error) => return Err(format!("cannot inspect LMP update output directory {}: {error}", path.display())),
        }
    }
    path.push(components.last().ok_or("LMP update output path is empty")?.as_os_str());
    match fs::symlink_metadata(&path) {
        Ok(_) => return Err(format!("LMP update output path already exists: {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect LMP update output path: {error}")),
    }
    Ok(path)
}

fn hash_and_size(path: &Path) -> Result<(u64, String), String> { sha256_file(path) }

fn verify_inventory_file(root: &Path, entry: &UpdateFileEntry, label: &str) -> Result<(), String> {
    let path = safe_existing_path(root, &entry.path)?;
    let (size, digest) = hash_and_size(&path)?;
    if size != entry.size {
        return Err(format!("{label} size mismatch for {}: expected {}, found {size}", entry.path, entry.size));
    }
    if !digest.eq_ignore_ascii_case(&entry.sha256) {
        return Err(format!("{label} SHA-256 mismatch for {}", entry.path));
    }
    Ok(())
}

fn write_payload_to_file(
    reader: &BundleReader,
    payload: &UpdatePayload,
    destination: &Path,
    expected_size: u64,
) -> Result<(), String> {
    if payload.length != expected_size {
        return Err(format!("write payload size {} does not match final file size {expected_size}", payload.length));
    }
    let mut input = reader.open_payload(payload)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(destination)
        .map_err(|error| format!("cannot create LMP update output {}: {error}", destination.display()))?;
    let written = io::copy(&mut input, &mut output)
        .map_err(|error| format!("cannot write LMP update output {}: {error}", destination.display()))?;
    if written != expected_size {
        return Err(format!("write operation produced {written} bytes; expected {expected_size}"));
    }
    output.sync_all().map_err(|error| format!("cannot flush LMP update output: {error}"))?;
    Ok(())
}

struct SizeLimitedWriter<W> {
    inner: W,
    limit: u64,
    written: u64,
}

impl<W> SizeLimitedWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self { inner, limit, written: 0 }
    }

    fn finish(self) -> (W, u64) {
        (self.inner, self.written)
    }
}

impl<W: Write> Write for SizeLimitedWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.written);
        if buffer.len() as u64 > remaining {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "LMP Delta output exceeded its declared final size"));
        }
        let written = self.inner.write(buffer)?;
        self.written = self.written.checked_add(written as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "LMP Delta output size overflow"))?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn verify_expected_final_size(expected: u64, actual: u64) -> Result<(), String> {
    if expected != actual {
        return Err(format!("LMP Delta final size mismatch: official feed declares {expected} bytes, reconstructed library contains {actual} bytes"));
    }
    Ok(())
}

fn apply_tfc_build(
    reader: &BundleReader,
    operation: &UpdateOperation,
    destination: &Path,
    source_root: &Path,
    expected_size: u64,
) -> Result<(), String> {
    let ranges = operation.ranges.as_ref().ok_or("tfcbuild operation has no ranges")?;
    let range_table = reader.read_payload_limited(ranges, MAX_RANGE_TABLE_BYTES)?;
    if range_table.len() < 4 { return Err("TFC range table is truncated".into()); }
    let count = u32::from_le_bytes(range_table[..4].try_into().unwrap()) as usize;
    const ENTRY_SIZE: usize = 21;
    let table_size = 4usize.checked_add(count.checked_mul(ENTRY_SIZE).ok_or("TFC range count overflow")?)
        .ok_or("TFC range table size overflow")?;
    if count > 10_000_000 || table_size != range_table.len() {
        return Err("TFC range table has an invalid length or entry count".into());
    }
    let mut data = reader.open_payload(operation.payload.as_ref().ok_or("tfcbuild operation has no data payload")?)?;
    let mut sources = Vec::with_capacity(operation.sources.len());
    for source in &operation.sources {
        sources.push(File::open(safe_existing_path(source_root, source)?)
            .map_err(|error| format!("cannot open TFC build source {source}: {error}"))?);
    }
    let mut output = OpenOptions::new().write(true).create_new(true).open(destination)
        .map_err(|error| format!("cannot create TFC build output: {error}"))?;
    let mut offset = 4usize;
    let mut output_size = 0u64;
    let mut buffer = vec![0u8; DOWNLOAD_BUFFER_BYTES];
    for _ in 0..count {
        let kind = range_table[offset];
        let source_index = i32::from_le_bytes(range_table[offset + 1..offset + 5].try_into().unwrap());
        let start = i64::from_le_bytes(range_table[offset + 5..offset + 13].try_into().unwrap());
        let length = i64::from_le_bytes(range_table[offset + 13..offset + 21].try_into().unwrap());
        offset += ENTRY_SIZE;
        if start < 0 || length < 0 {
            return Err("TFC range table contains a negative offset or length".into());
        }
        let mut remaining = length as u64;
        let source: &mut dyn ReadSeek = if kind == 0 {
            if source_index < 0 || source_index as usize >= sources.len() {
                return Err("TFC range table references an invalid source index".into());
            }
            let selected = &mut sources[source_index as usize];
            let size = selected.metadata().map_err(|error| format!("cannot inspect TFC range source: {error}"))?.len();
            let end = (start as u64).checked_add(remaining).ok_or("TFC source range overflow")?;
            if end > size { return Err("TFC source range runs beyond its file".into()); }
            selected.seek(SeekFrom::Start(start as u64)).map_err(|error| format!("cannot seek TFC source: {error}"))?;
            selected
        } else if kind == 1 {
            let end = (start as u64).checked_add(remaining).ok_or("TFC payload range overflow")?;
            if end > data.length { return Err("TFC payload range runs beyond its data segment".into()); }
            data.seek(SeekFrom::Start(start as u64)).map_err(|error| format!("cannot seek TFC data payload: {error}"))?;
            &mut data
        } else {
            return Err(format!("TFC range table contains unknown range kind {kind}"));
        };
        while remaining > 0 {
            let amount = remaining.min(buffer.len() as u64) as usize;
            let count = source.read(&mut buffer[..amount])
                .map_err(|error| format!("cannot read TFC range: {error}"))?;
            if count == 0 { return Err("TFC range ended before its declared length".into()); }
            output_size = output_size.checked_add(count as u64).ok_or("TFC output size overflow")?;
            if output_size > expected_size {
                return Err(format!("TFC build output exceeded its declared final size of {expected_size} bytes"));
            }
            output.write_all(&buffer[..count]).map_err(|error| format!("cannot write TFC build output: {error}"))?;
            remaining -= count as u64;
        }
    }
    if output_size != expected_size {
        return Err(format!("TFC build output size mismatch: expected {expected_size}, found {output_size}"));
    }
    output.sync_all().map_err(|error| format!("cannot flush TFC build output: {error}"))?;
    Ok(())
}

// Trait object for the two seekable TFC range sources.
trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

fn strip_lecl(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if bytes.len() >= 8 && &bytes[bytes.len() - 4..] == b"LECL" {
        let trailer_size = i32::from_le_bytes(bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap());
        if trailer_size < 0 {
            return Err("LECL trailer declares a negative size".into());
        }
        let removed = (trailer_size as usize).checked_add(8).ok_or("LECL trailer size overflow")?;
        if removed > bytes.len() {
            return Err("LECL trailer length exceeds the serialized package size".into());
        }
        Ok(bytes[..bytes.len() - removed].to_vec())
    } else {
        Ok(bytes)
    }
}

fn apply_operation<C: MilanPackageCodec>(
    reader: &BundleReader,
    operation: &UpdateOperation,
    expected_size: u64,
    source_root: &Path,
    staging_root: &Path,
    codec: &C,
) -> Result<(), String> {
    let destination = safe_output_path(staging_root, &operation.path)?;
    match operation.op.as_str() {
        "write" => write_payload_to_file(reader, operation.payload.as_ref().ok_or("write operation has no payload")?, &destination, expected_size)?,
        "copy" => {
            let source = safe_existing_path(source_root, operation.source.as_deref().ok_or("copy operation has no source")?)?;
            let source_size = fs::metadata(&source)
                .map_err(|error| format!("cannot inspect LMP copy source: {error}"))?.len();
            if source_size != expected_size {
                return Err(format!("copy source is {source_size} bytes; final inventory expects {expected_size}"));
            }
            fs::copy(&source, &destination).map_err(|error| format!("cannot copy LMP update source: {error}"))?;
        }
        "rawdelta" => {
            let source_path = safe_existing_path(source_root, operation.source.as_deref().ok_or("rawdelta has no source")?)?;
            let mut source = File::open(&source_path).map_err(|error| format!("cannot open raw delta source: {error}"))?;
            let mut patch = reader.open_payload(operation.payload.as_ref().ok_or("rawdelta has no payload")?)?;
            let output_file = OpenOptions::new().write(true).create_new(true).open(&destination)
                .map_err(|error| format!("cannot create raw delta output: {error}"))?;
            let mut output = SizeLimitedWriter::new(output_file, expected_size);
            crate::jpatch::apply_jpatch(&mut source, &mut patch, &mut output)
                .map_err(|error| format!("JPatch failed for {}: {error}", operation.path))?;
            let (output_file, written) = output.finish();
            if written != expected_size {
                return Err(format!("raw delta produced {written} bytes; expected {expected_size}"));
            }
            output_file.sync_all().map_err(|error| format!("cannot flush raw delta output: {error}"))?;
        }
        "pkgdelta" => {
            let source_relative = operation.source.as_deref().ok_or("pkgdelta has no source")?;
            let source_path = safe_existing_path(source_root, source_relative)?;
            let (source_size, _source_hash) = sha256_file(&source_path)?;
            let payload = operation.payload.as_ref().ok_or("pkgdelta has no payload")?;
            if source_size > MAX_PACKAGE_DELTA_INPUT_BYTES || payload.length > MAX_PACKAGE_DELTA_INPUT_BYTES {
                return Err(format!("package delta source or patch for {} exceeds the 1 GiB memory safety limit", operation.path));
            }
            let mut source = File::open(&source_path).map_err(|error| format!("cannot open package delta source: {error}"))?;
            let mut patch = reader.open_payload(payload)?;
            if source_size == 0 { return Err("package delta source is empty".into()); }
            let source_expected = operation.decompressed_source_sha256.as_deref().ok_or("pkgdelta has no decompressed source hash")?;
            let dest_expected = operation.decompressed_dest_sha256.as_deref().ok_or("pkgdelta has no decompressed destination hash")?;
            validate_hash(source_expected, "package decompressed source")?;
            validate_hash(dest_expected, "package decompressed destination")?;

            // The upstream package operation hashes decompressed package bytes,
            // applies JPatch, asks LEC to recompress, and strips its LECL trailer.
            let mut compressed_source = Vec::new();
            source.read_to_end(&mut compressed_source)
                .map_err(|error| format!("cannot read compressed package source: {error}"))?;
            let decompressed_source = codec.decompress_package(&operation.path, &compressed_source)?;
            if decompressed_source.len() as u64 > MAX_PACKAGE_DELTA_INPUT_BYTES {
                return Err(format!("decompressed package source for {} exceeds the 1 GiB memory safety limit", operation.path));
            }
            let actual_source_hash = format!("{:x}", Sha256::digest(&decompressed_source));
            if !actual_source_hash.eq_ignore_ascii_case(source_expected) {
                return Err(format!("decompressed package source hash mismatch for {}", operation.path));
            }
            let mut patch_bytes = Vec::new();
            patch.read_to_end(&mut patch_bytes)
                .map_err(|error| format!("cannot read package JPatch payload: {error}"))?;
            let mut source_cursor = Cursor::new(decompressed_source);
            let mut patch_cursor = Cursor::new(patch_bytes);
            let mut patched = Vec::new();
            crate::jpatch::apply_jpatch(&mut source_cursor, &mut patch_cursor, &mut patched)
                .map_err(|error| format!("package JPatch failed for {}: {error}", operation.path))?;
            if patched.len() as u64 > MAX_PACKAGE_DELTA_INPUT_BYTES {
                return Err(format!("decompressed package result for {} exceeds the 1 GiB memory safety limit", operation.path));
            }
            let actual_dest_hash = format!("{:x}", Sha256::digest(&patched));
            if !actual_dest_hash.eq_ignore_ascii_case(dest_expected) {
                return Err(format!("decompressed package destination hash mismatch for {}", operation.path));
            }
            let serialized = codec.serialize_package(&operation.path, &patched, true)?;
            if serialized.is_empty() {
                return Err(format!("LEC package serializer returned an empty file for {}", operation.path));
            }
            let serialized = strip_lecl(serialized)?;
            if serialized.len() as u64 != expected_size {
                return Err(format!("package delta produced {} bytes; expected {expected_size}", serialized.len()));
            }
            let mut output = OpenOptions::new().write(true).create_new(true).open(&destination)
                .map_err(|error| format!("cannot create serialized package delta output: {error}"))?;
            output.write_all(&serialized).map_err(|error| format!("cannot write serialized package delta output: {error}"))?;
            output.sync_all().map_err(|error| format!("cannot flush serialized package delta output: {error}"))?;
        }
        "tfcbuild" => apply_tfc_build(reader, operation, &destination, source_root, expected_size)?,
        unknown => return Err(format!("unsupported LMP Delta operation: {unknown}")),
    }
    Ok(())
}

/// Build a new LMP library tree beside the source. This is deliberately a
/// staging-only operation; callers publish it only after any required game
/// rebuild has succeeded. The source library remains untouched on failure.
pub fn build_staged_library_update<C: MilanPackageCodec>(
    library_root: &Path,
    update_archive: &Path,
    staging_root: &Path,
    codec: &C,
) -> Result<LmpDeltaBuildResult, String> {
    let source_root = library_root.canonicalize()
        .map_err(|error| format!("cannot resolve LMP library root: {error}"))?;
    let root_meta = fs::symlink_metadata(&source_root)
        .map_err(|error| format!("cannot inspect LMP library root: {error}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("LMP library root must be a real directory".into());
    }
    let current = crate::update::read_classic_mod_metadata(&source_root)?;
    let installed_version = current.mod_version.clone()
        .ok_or("LMP library ModDesc.ini does not include a version")?;

    let (archive_size, archive_sha256) = sha256_file(update_archive)?;
    if archive_size > MAX_ARCHIVE_BYTES {
        return Err("downloaded LMP update archive exceeds the size safety limit".into());
    }
    let workspace = std::env::temp_dir().join(format!(
        "ferrum-lmp-delta-extract-{}-{}",
        std::process::id(), DELTA_WORKSPACE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let components = extract_update_archive(update_archive, &workspace)?;
    let manifest = &components.manifest;
    if !versions_equal(&manifest.from_version, &installed_version) {
        let _ = fs::remove_dir_all(&workspace);
        return Err(format!(
            "this LMP Delta applies to {} -> {}, but selected library copy is {}",
            manifest.from_version, manifest.to_version, installed_version
        ));
    }
    if !current.mod_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(&manifest.mod_name)) {
        let _ = fs::remove_dir_all(&workspace);
        return Err("LMP Delta manifest mod name does not match the selected library ModDesc".into());
    }

    let built = build_update_from_components(
        &source_root, staging_root, &components, codec, archive_sha256.clone(), None, None,
    );
    let _ = fs::remove_dir_all(&workspace);
    built
}

fn build_update_from_components<C: MilanPackageCodec>(
    source_root: &Path,
    staging_root: &Path,
    components: &UpdateBundleFiles,
    codec: &C,
    archive_sha256: String,
    expected_final_size: Option<u64>,
    installed_version_override: Option<&str>,
) -> Result<LmpDeltaBuildResult, String> {
    let manifest = &components.manifest;
    let current = crate::update::read_classic_mod_metadata(source_root)?;
    let installed_version = installed_version_override
        .map(str::to_owned)
        .or_else(|| current.mod_version.clone())
        .ok_or("LMP installed version is unavailable; enter it manually")?;
    if !versions_equal(&manifest.from_version, &installed_version) {
        return Err(format!("LMP Delta starts at {}, but the selected installation version is {}", manifest.from_version, installed_version));
    }
    if !current.mod_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(&manifest.mod_name)) {
        return Err("LMP update manifest does not match the library ModDesc name".into());
    }

    let bundle_length = fs::metadata(&components.bundle_path)
        .map_err(|error| format!("cannot inspect LMP Delta bundle: {error}"))?.len();
    let bundle = BundleReader { path: components.bundle_path.clone(), length: bundle_length };
    verify_bundle_header(&bundle, &components.manifest_bytes, manifest)?;
    bundle.verify_payloads(manifest)?;

    let final_files: HashMap<String, &UpdateFileEntry> = manifest.final_files.iter()
        .map(|file| (path_key(&file.path), file)).collect();

    let mut produced = HashSet::new();
    for operation in &manifest.operations { produced.insert(path_key(&operation.path)); }
    let unchanged = manifest.final_files.iter()
        .filter(|file| !produced.contains(&path_key(&file.path)))
        .collect::<Vec<_>>();
    let mut needed = HashSet::new();
    for file in &unchanged { needed.insert(path_key(&file.path)); }
    for operation in &manifest.operations {
        if let Some(source) = &operation.source { needed.insert(path_key(source)); }
        for source in &operation.sources { needed.insert(path_key(source)); }
    }

    let mut source_by_key: HashMap<String, &UpdateFileEntry> = HashMap::new();
    for file in &manifest.source_files { source_by_key.insert(path_key(&file.path), file); }
    for key in &needed {
        let expected = source_by_key.get(key)
            .ok_or_else(|| format!("LMP Delta source inventory is missing required file {key}"))?;
        verify_inventory_file(source_root, expected, "LMP Delta source")?;
    }

    create_real_dir(staging_root)?;
    for directory in &manifest.directories {
        let path = staging_root.join(validate_manifest_path(directory)?);
        ensure_output_directory_tree(staging_root, &path)?;
    }

    // Unchanged files are copied first. Their hashes were checked against the
    // original mod library immediately above.
    for file in unchanged {
        let source = safe_existing_path(source_root, &file.path)?;
        let destination = safe_output_path(staging_root, &file.path)?;
        fs::copy(&source, &destination)
            .map_err(|error| format!("cannot copy unchanged LMP file {}: {error}", file.path))?;
    }

    for operation in &manifest.operations {
        if !final_files.contains_key(&path_key(&operation.path)) {
            return Err(format!("LMP Delta operation output is not in finalfiles: {}", operation.path));
        }
        let expected = final_files.get(&path_key(&operation.path))
            .ok_or_else(|| format!("LMP Delta operation output is not in finalfiles: {}", operation.path))?;
        apply_operation(&bundle, operation, expected.size, source_root, staging_root, codec)
            .map_err(|error| format!("LMP Delta operation for {} failed: {error}", operation.path))?;
    }

    let mut total_output = 0u64;
    for file in &manifest.final_files {
        let path = safe_existing_path(staging_root, &file.path)?;
        let (size, digest) = sha256_file(&path)?;
        if size != file.size {
            return Err(format!("LMP Delta output size mismatch for {}: expected {}, found {size}", file.path, file.size));
        }
        if !digest.eq_ignore_ascii_case(&file.sha256) {
            return Err(format!("LMP Delta output SHA-256 mismatch for {}", file.path));
        }
        total_output = total_output.checked_add(size).ok_or("LMP Delta final output size overflow")?;
    }

    if let Some(expected_size) = expected_final_size {
        verify_expected_final_size(expected_size, total_output)?;
    }
    let updated = crate::update::read_classic_mod_metadata(staging_root)?;
    if !updated.mod_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(&manifest.mod_name)) {
        return Err("updated LMP ModDesc no longer identifies the expected mod".into());
    }
    if !updated.mod_version.as_deref().is_some_and(|version| versions_equal(version, &manifest.to_version)) {
        return Err(format!(
            "updated ModDesc version does not match the Delta target version {}",
            manifest.to_version
        ));
    }

    Ok(LmpDeltaBuildResult {
        status: "staged".into(),
        source_root: source_root.display().to_string(),
        staging_root: staging_root.display().to_string(),
        installed_version: installed_version,
        updated_version: manifest.to_version.clone(),
        archive_sha256,
        bundle_sha256: {
            let (_, hash) = sha256_file(&components.bundle_path)?;
            hash
        },
        source_file_count: manifest.source_files.len(),
        final_file_count: manifest.final_files.len(),
        operation_count: manifest.operations.len(),
        output_size: total_output,
        explanation: "The LMP Delta was applied to a separate library staging directory. The original library copy is untouched; validate and rebuild the game installation from this staged library before publishing it.".into(),
    })
}

fn ensure_output_directory_tree(root: &Path, destination: &Path) -> Result<(), String> {
    let relative = destination.strip_prefix(root)
        .map_err(|_| "LMP update directory escapes its staging root")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) { return Err("unsafe LMP update output directory".into()); }
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
                return Err(format!("LMP update directory is not a real directory: {}", current.display())),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound =>
                fs::create_dir(&current).map_err(|error| format!("cannot create LMP update directory: {error}"))?,
            Err(error) => return Err(format!("cannot inspect LMP update directory: {error}")),
        }
    }
    Ok(())
}

/// Validate the official update manifest and payload archive and build a new
/// source tree. This is the core updater entry point used by the module RPC.
pub fn update_library_to_staging<C: MilanPackageCodec>(
    library_root: &Path,
    staging_root: &Path,
    codec: &C,
) -> Result<LmpDeltaBuildResult, String> {
    let metadata = crate::update::read_classic_mod_metadata(library_root)?;
    let installed = metadata.mod_version.as_deref()
        .ok_or("LMP library metadata has no installed version")?;
    // Keep the library-copy entry point on the same multi-hop implementation
    // as deployed installations. A direct-only path here caused old callers
    // to reject valid intermediate-version update chains.
    update_installation_to_staging(library_root, installed, staging_root, codec)
}

/// Applies the official stable .lmpdelta directly to a selected deployed LMP
/// folder. No Ferrum source archive or imported-package record is required.
/// The selected version chooses the Delta; source hashes verify the files.
pub fn update_installation_to_staging<C: MilanPackageCodec>(
    installation_root: &Path,
    installed_version: &str,
    staging_root: &Path,
    codec: &C,
) -> Result<LmpDeltaBuildResult, String> {
    let check = check_installation_update_for_version(installation_root, installed_version)?;
    if !check.delta_available {
        return Err(format!("No complete official .lmpdelta chain is available for {} -> {}. Full release: {}", check.installed_version, check.latest_version, check.full_release_url));
    }

    let client = build_client()?;
    let online = fetch_online_manifest(&client)?;
    let chain = find_stable_delta_chain(&online, installed_version.trim())
        .ok_or_else(|| format!("no complete stable .lmpdelta chain is published for {} -> {}; full release: {}", installed_version, online.latest_version, online.full_release_url))?;
    if !online.mod_name.eq_ignore_ascii_case("Legendary Edition Multiplayer") {
        return Err("official LMP update service returned an unexpected mod identity".into());
    }

    let workspace = std::env::temp_dir().join(format!(
        "ferrum-lmp-delta-chain-{}-{}",
        std::process::id(), DELTA_WORKSPACE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    create_real_dir(&workspace)?;
    let mut current_root = installation_root.to_path_buf();
    let mut final_result: Option<LmpDeltaBuildResult> = None;

    let result = (|| -> Result<LmpDeltaBuildResult, String> {
        for (index, delta) in chain.iter().enumerate() {
            validate_online_delta(delta)?;
            let archive_path = download_delta_archive(delta)?;
            let extraction_root = workspace.join(format!("delta-{index}-extract"));
            let components = extract_update_archive(&archive_path, &extraction_root)?;

            if !versions_equal(&components.manifest.from_version, &delta.from_version)
                || !versions_equal(&components.manifest.to_version, &delta.to_version)
                || !versions_equal(&components.manifest.from_version, &current_version_for_chain(&current_root, installed_version, &chain, index))
            {
                return Err(format!("downloaded LMP Delta {} version range does not match the expected chain step {} -> {}", index + 1, delta.from_version, delta.to_version));
            }
            if components.manifest.bundle_length != delta.bundle_size {
                return Err(format!("LMP Delta {} bundle size does not match the official update service", index + 1));
            }
            if !online.mod_developer.trim().is_empty()
                && !components.manifest.mod_developer.trim().is_empty()
                && !online.mod_developer.eq_ignore_ascii_case(&components.manifest.mod_developer) {
                return Err(format!("LMP Delta {} developer does not match the official online update manifest", index + 1));
            }
            let manifest_final_size = components.manifest.final_files.iter().try_fold(0u64, |total, file| {
                total.checked_add(file.size).ok_or("LMP Delta final inventory size overflow")
            })?;
            verify_expected_final_size(delta.final_size, manifest_final_size)?;

            let is_last = index + 1 == chain.len();
            let step_staging = if is_last {
                staging_root.to_path_buf()
            } else {
                workspace.join(format!("delta-{index}-staged"))
            };
            let step_result = build_update_from_components(
                &current_root, &step_staging, &components, codec, delta.sha256.clone(),
                Some(delta.final_size), Some(delta.from_version.as_str()),
            ).map_err(|error| format!("LMP Delta chain step {} ({} -> {}) failed: {error}", index + 1, delta.from_version, delta.to_version))?;

            current_root = step_staging;
            final_result = Some(step_result);
        }

        let mut result = final_result.ok_or("official update service returned an empty LMP Delta chain")?;
        result.explanation = format!(
            "Ferrum applied and verified all {} official LMP Delta steps in order ({} -> {}). The original installation was not modified during staging; the caller can publish the final staged tree with rollback.",
            chain.len(), installed_version.trim(), online.latest_version
        );
        Ok(result)
    })();

    let _ = fs::remove_dir_all(&workspace);
    result
}

/// The chain planner's selected version is authoritative for the first step;
/// each later step must start at the preceding Delta's target version.
fn current_version_for_chain(
    _current_root: &Path,
    installed_version: &str,
    chain: &[OnlineDelta],
    index: usize,
) -> String {
    if index == 0 { installed_version.trim().to_owned() }
    else { chain[index - 1].to_version.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_standard_named_lmp_update_components() {
        let root = std::env::temp_dir().join(format!(
            "ferrum-lmp-archive-entry-{}-{}",
            std::process::id(),
            DELTA_WORKSPACE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();

        for (archive_name, expected_name, contents) in [
            ("1.1_to_1.1.1/Update.lmpmanifest", "update.lmpmanifest", b"{\"formatversion\":2}".as_slice()),
            ("1.1_to_1.1.1/Update.lmpdelta", "update.lmpdelta", b"LMPD\x02payload".as_slice()),
        ] {
            let mut input = Cursor::new(contents);
            let extracted = write_extracted_file(
                &root,
                archive_name,
                &mut input,
                contents.len() as u64,
            ).unwrap();
            assert_eq!(extracted.file_name().and_then(|name| name.to_str()), Some(expected_name));
            assert_eq!(fs::read(extracted).unwrap(), contents);
        }

        assert!(write_extracted_file(
            &root,
            "1.1_to_1.1.1/Unexpected.bin",
            &mut Cursor::new(b"bad"),
            3,
        ).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn versions_compare_numeric_segments() {
        assert!(versions_equal("1.2", "1.2.0"));
        assert!(version_is_newer("1.10.0", "1.9.9"));
        assert!(!version_is_newer("1.1.0", "1.1.0"));
        assert!(!version_is_newer("1.0.9", "1.1.0"));
    }

    #[test]
    fn stable_delta_chain_finds_intermediate_release_path() {
        let delta = |from: &str, to: &str| OnlineDelta {
            from_version: from.into(), to_version: to.into(), format_version: 2,
            playtest: false, size: 10, sha256: "a".repeat(64), bundle_size: 37,
            final_size: 100, parts: vec![OnlineDeltaPart {
                size: 10, sha256: "b".repeat(64),
                urls: vec!["https://example.invalid/delta".into()],
            }],
        };
        let online = OnlineManifest {
            schema_version: 1,
            mod_name: "Legendary Edition Multiplayer".into(),
            mod_developer: String::new(),
            latest_version: "1.1.1".into(),
            changelog: String::new(),
            changelog_url: String::new(),
            full_release_url: "https://example.invalid/full".into(),
            updates: vec![
                delta("1.0.36", "1.1"),
                delta("1.1", "1.1.1"),
            ],
        };
        let chain = find_stable_delta_chain(&online, "1.0.36").unwrap();
        assert_eq!(chain.len(), 2);
        assert!(versions_equal(&chain[0].from_version, "1.0.36"));
        assert!(versions_equal(&chain[0].to_version, "1.1"));
        assert!(versions_equal(&chain[1].from_version, "1.1"));
        assert!(versions_equal(&chain[1].to_version, "1.1.1"));
        let (selected, check) = select_update(&online, "1.0.36").unwrap();
        assert!(selected.is_some());
        assert!(check.delta_available);
        assert!(check.explanation.contains("2-step"));
    }

    #[test]
    fn stable_delta_chain_rejects_missing_intermediate_edge() {
        let delta = OnlineDelta {
            from_version: "1.1".into(), to_version: "1.1.1".into(), format_version: 2,
            playtest: false, size: 10, sha256: "a".repeat(64), bundle_size: 37,
            final_size: 100, parts: vec![OnlineDeltaPart {
                size: 10, sha256: "b".repeat(64),
                urls: vec!["https://example.invalid/delta".into()],
            }],
        };
        let online = OnlineManifest {
            schema_version: 1,
            mod_name: "Legendary Edition Multiplayer".into(),
            mod_developer: String::new(),
            latest_version: "1.1.1".into(),
            changelog: String::new(),
            changelog_url: String::new(),
            full_release_url: "https://example.invalid/full".into(),
            updates: vec![delta],
        };
        assert!(find_stable_delta_chain(&online, "1.0.36").is_none());
        let (_, check) = select_update(&online, "1.0.36").unwrap();
        assert!(!check.delta_available);
        assert_eq!(check.status, "full_release_required");
    }

    #[test]
    fn manifest_paths_reject_traversal_absolute_and_drive_paths() {
        assert!(validate_manifest_path("../outside").is_err());
        assert!(validate_manifest_path("/etc/passwd").is_err());
        assert!(validate_manifest_path("C:/Windows/file.dll").is_err());
        assert!(validate_manifest_path("safe/path.bin").is_ok());
    }

    #[test]
    fn update_format_requires_v2_and_accepts_valid_manifest() {
        let entry = UpdateFileEntry {
            path: "ModDesc.ini".into(), size: 4, sha256: format!("{:x}", Sha256::digest(b"test")),
        };
        let mut manifest = UpdateManifest {
            format_version: 2, game: "LMP".into(), mod_name: "Legendary Edition Multiplayer".into(),
            mod_developer: String::new(), from_version: "1.0".into(), to_version: "1.1".into(),
            bundle_length: 37, source_files: vec![entry.clone()], final_files: vec![entry],
            directories: vec![], operations: vec![],
        };
        assert!(validate_update_manifest(&manifest).is_ok());
        manifest.format_version = 1;
        assert!(validate_update_manifest(&manifest).is_err());
    }

    #[test]
    fn official_final_size_is_enforced() {
        assert!(verify_expected_final_size(100, 100).is_ok());
        assert!(verify_expected_final_size(100, 99).is_err());
        assert!(verify_expected_final_size(99, 100).is_err());
    }

    #[test]
    fn lmpd_header_binds_manifest_and_payload_hashes() {
        let manifest_bytes = br#"{"formatversion":2,"game":"LMP"}"#;
        let payload = b"delta payload";
        let mut bundle_bytes = Vec::from(&b"LMPD"[..]);
        bundle_bytes.push(2);
        bundle_bytes.extend_from_slice(&Sha256::digest(manifest_bytes));
        bundle_bytes.extend_from_slice(payload);

        let root = std::env::temp_dir().join(format!("ferrum-lmpd-header-{}-{}", std::process::id(),
            DELTA_WORKSPACE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        fs::write(&root, &bundle_bytes).unwrap();
        let manifest = UpdateManifest {
            format_version: 2,
            game: "LMP".into(),
            mod_name: "Legendary Edition Multiplayer".into(),
            mod_developer: String::new(),
            from_version: "1.0".into(),
            to_version: "1.1".into(),
            bundle_length: bundle_bytes.len() as u64,
            source_files: vec![UpdateFileEntry { path:"ModDesc.ini".into(),size:1,sha256:"a".repeat(64) }],
            final_files: vec![UpdateFileEntry { path:"ModDesc.ini".into(),size:1,sha256:"a".repeat(64) }],
            directories: vec![],
            operations: vec![UpdateOperation {
                op:"write".into(),path:"ModDesc.ini".into(),source:None,sources:vec![],
                payload:Some(UpdatePayload { offset:BUNDLE_HEADER_SIZE,length:payload.len() as u64,sha256:format!("{:x}",Sha256::digest(payload)) }),
                ranges:None,decompressed_source_sha256:None,decompressed_dest_sha256:None
            }]
        };
        let reader = BundleReader { path:root.clone(),length:bundle_bytes.len() as u64 };
        assert!(verify_bundle_header(&reader,manifest_bytes,&manifest).is_ok());
        assert!(reader.verify_payloads(&manifest).is_ok());
        assert!(verify_bundle_header(&reader,b"different manifest",&manifest).is_err());

        fs::remove_file(&root).unwrap();
    }

    #[test]
    fn tfcbuild_reconstructs_ranges_and_enforces_declared_output_size() {
        let temp = std::env::temp_dir().join(format!("ferrum-lmpd-tfc-{}-{}", std::process::id(),
            DELTA_WORKSPACE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        fs::create_dir(&temp).unwrap();
        let source_root = temp.join("source");
        fs::create_dir(&source_root).unwrap();
        fs::write(source_root.join("old.tfc"), b"ABCDEF").unwrap();

        let range_payload_offset = BUNDLE_HEADER_SIZE;
        let data_payload_offset = range_payload_offset + 46;
        let mut ranges = Vec::new();
        ranges.extend_from_slice(&2i32.to_le_bytes());
        // kind 0: bytes 1..3 from source 0 ("BC")
        ranges.push(0);
        ranges.extend_from_slice(&0i32.to_le_bytes());
        ranges.extend_from_slice(&1i64.to_le_bytes());
        ranges.extend_from_slice(&2i64.to_le_bytes());
        // kind 1: bytes 1..3 from data payload ("XY")
        ranges.push(1);
        ranges.extend_from_slice(&(-1i32).to_le_bytes());
        ranges.extend_from_slice(&1i64.to_le_bytes());
        ranges.extend_from_slice(&2i64.to_le_bytes());
        let data = b"WXYZ";
        let mut bundle_bytes = vec![0u8; BUNDLE_HEADER_SIZE as usize];
        bundle_bytes.extend_from_slice(&ranges);
        bundle_bytes.extend_from_slice(data);
        let bundle_path = temp.join("bundle.bin");
        fs::write(&bundle_path,&bundle_bytes).unwrap();

        let operation = UpdateOperation {
            op:"tfcbuild".into(),path:"new.tfc".into(),source:None,sources:vec!["old.tfc".into()],
            payload:Some(UpdatePayload {offset:data_payload_offset,length:data.len() as u64,sha256:format!("{:x}",Sha256::digest(data))}),
            ranges:Some(UpdatePayload {offset:range_payload_offset,length:ranges.len() as u64,sha256:format!("{:x}",Sha256::digest(&ranges))}),
            decompressed_source_sha256:None,decompressed_dest_sha256:None,
        };
        let reader = BundleReader {path:bundle_path,length:bundle_bytes.len() as u64};
        let output = temp.join("out.tfc");
        apply_tfc_build(&reader,&operation,&output,&source_root,4).unwrap();
        assert_eq!(fs::read(&output).unwrap(),b"BCXY");
        let oversized = temp.join("oversized.tfc");
        assert!(apply_tfc_build(&reader,&operation,&oversized,&source_root,3).is_err());
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn payload_ranges_must_be_inside_bundle_after_header() {
        let valid = UpdatePayload { offset: 37, length: 10, sha256: "a".repeat(64) };
        assert!(validate_payload_range(&valid, 47).is_ok());
        assert!(validate_payload_range(&valid, 46).is_err());
        let header = UpdatePayload { offset: 0, length: 1, sha256: "a".repeat(64) };
        assert!(validate_payload_range(&header, 47).is_err());
    }

    #[test]
    fn unsupported_delta_format_falls_back_to_full_release() {
        let online = OnlineManifest {
            schema_version: 1,
            mod_name: "Legendary Edition Multiplayer".into(),
            mod_developer: String::new(),
            latest_version: "1.1".into(),
            changelog: String::new(),
            changelog_url: String::new(),
            full_release_url: "https://example.invalid/full".into(),
            updates: vec![OnlineDelta {
                from_version:"1.0".into(), to_version:"1.1".into(), format_version:1,
                playtest:false, size:10, sha256:"a".repeat(64), bundle_size:37,
                final_size:100, parts:vec![OnlineDeltaPart {
                    size:10,sha256:"b".repeat(64),urls:vec!["https://example.invalid/delta".into()]
                }]
            }]
        };
        let (selected, check) = select_update(&online,"1.0").unwrap();
        assert!(selected.is_none());
        assert_eq!(check.status,"full_release_required");
        assert!(!check.delta_available);
    }

    #[test]
    fn online_delta_rejects_non_https_mirrors() {
        let delta = OnlineDelta {
            from_version: "1.0".into(), to_version: "1.1".into(), format_version: 2,
            playtest: false, size: 10, sha256: "a".repeat(64), bundle_size: 37, final_size: 1,
            parts: vec![OnlineDeltaPart { size: 10, sha256: "b".repeat(64), urls: vec!["http://example.test/file".into()] }],
        };
        assert!(validate_online_delta(&delta).is_err());
    }
}
