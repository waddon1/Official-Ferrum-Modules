//! Rust compatibility implementation of the ME3Tweaks classic incremental updater.
//!
//! Wire format, MD5 semantics, LZMA payloads, local content reuse and cleanup
//! intentionally follow the upstream M3Core implementation.
use md5::{Digest, Md5};
use rayon::prelude::*;
use reqwest::blocking::Client;
use roxmltree::{Document, Node};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const UPDATE_CHECK_URL: &str = "https://me3tweaks.com/mods/updatecheck";
const UPDATE_STORAGE_ROOT: &str = "https://me3tweaks.com/mods/updates/";
const MAX_PARALLEL_DOWNLOADS: usize = 4;
const FERRUM_LMP_METADATA_DIRECTORY: &str = ".ferrum-lmp";
const FERRUM_LMP_METADATA_FILE: &str = "installation.json";
const MAX_FERRUM_LMP_METADATA_BYTES: u64 = 64 * 1024;
const PENDING_CLASSIC_UPDATE_FILE: &str = "pending-classic-update.json";
const MAX_PENDING_CLASSIC_UPDATE_BYTES: u64 = 12 * 1024 * 1024;
const PENDING_CLASSIC_UPDATE_TTL_SECS: u64 = 30 * 60;
static TRANSACTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
struct ServerFile {
    path: String,
    md5: String,
    compressed_md5: String,
    size: u64,
    compressed_size: u64,
    timestamp_ticks: i64,
}

#[derive(Debug, Clone)]
struct ServerManifest {
    update_code: u32,
    version: String,
    changelog: String,
    folder: String,
    files: Vec<ServerFile>,
    blacklisted_files: Vec<String>,
    xml: String,
}

#[derive(Debug, Clone, Serialize)]
struct LocalFile {
    path: String,
    md5: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClassicModMetadata {
    pub mod_name: Option<String>,
    pub mod_version: Option<String>,
    pub update_code: Option<u32>,
    pub moddesc_path: String,
    /// None means the ModDesc uses features Ferrum does not yet parse; in that
    /// case the upstream-compatible fallback is to inventory every file.
    pub referenced_files: Option<Vec<String>>,
    pub referenced_directories: Option<Vec<String>>,
}

/// Per-install metadata owned by Ferrum. The classic ME3Tweaks update code
/// is not stored in the standard _metacmm.txt file (its NEXUSUPDATECODE is a
/// Nexus mod ID), so Ferrum persists the source ModDesc value separately.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FerrumLmpInstallMetadata {
    pub schema_version: u32,
    #[serde(default)]
    pub update_code: Option<u32>,
    #[serde(default)]
    pub mod_name: Option<String>,
    #[serde(default)]
    pub mod_version: Option<String>,
    #[serde(default)]
    pub archive_sha256: Option<String>,
}

/// Reads Ferrum's sidecar without following symlinks or accepting a path that
/// escapes the selected LMP root.
pub fn read_ferrum_lmp_install_metadata(root: &Path) -> Result<Option<FerrumLmpInstallMetadata>, String> {
    let selected = fs::symlink_metadata(root)
        .map_err(|error| format!("cannot inspect selected LMP root: {error}"))?;
    if selected.file_type().is_symlink() || !selected.is_dir() {
        return Err("selected LMP root must be a real directory, not a symbolic link".into());
    }
    let canonical = root.canonicalize()
        .map_err(|error| format!("cannot resolve selected LMP root: {error}"))?;
    let directory = canonical.join(FERRUM_LMP_METADATA_DIRECTORY);
    let directory_metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect Ferrum LMP metadata directory: {error}")),
    };
    if directory_metadata.file_type().is_symlink() || !directory_metadata.is_dir() {
        return Err("Ferrum LMP metadata directory must be a real directory".into());
    }

    let path = directory.join(FERRUM_LMP_METADATA_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect Ferrum LMP installation metadata: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Ferrum LMP installation metadata must be a regular file".into());
    }
    if metadata.len() > MAX_FERRUM_LMP_METADATA_BYTES {
        return Err("Ferrum LMP installation metadata exceeds the 64 KiB limit".into());
    }

    let bytes = fs::read(&path)
        .map_err(|error| format!("cannot read Ferrum LMP installation metadata: {error}"))?;
    let value: FerrumLmpInstallMetadata = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Ferrum LMP installation metadata is invalid: {error}"))?;
    if value.schema_version != 1 {
        return Err(format!("unsupported Ferrum LMP metadata schema version: {}", value.schema_version));
    }
    if value.update_code == Some(0) {
        return Err("Ferrum LMP metadata contains an invalid zero classic update code".into());
    }
    if value.archive_sha256.as_ref().is_some_and(|hash| {
        hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err("Ferrum LMP metadata contains an invalid archive SHA-256 digest".into());
    }
    Ok(Some(value))
}

/// Atomically writes Ferrum-owned metadata after an LMP install transaction has
/// been published. The hidden directory is excluded from the upstream mod
/// inventory, so classic incremental updates cannot delete this sidecar.
pub fn write_ferrum_lmp_install_metadata(
    root: &Path,
    value: &FerrumLmpInstallMetadata,
) -> Result<(), String> {
    if value.schema_version != 1 || value.update_code == Some(0) {
        return Err("refusing to write invalid Ferrum LMP installation metadata".into());
    }
    if value.archive_sha256.as_ref().is_some_and(|hash| {
        hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err("refusing to write an invalid archive SHA-256 digest".into());
    }
    let selected = fs::symlink_metadata(root)
        .map_err(|error| format!("cannot inspect published LMP root: {error}"))?;
    if selected.file_type().is_symlink() || !selected.is_dir() {
        return Err("published LMP root must be a real directory".into());
    }
    let canonical = root.canonicalize()
        .map_err(|error| format!("cannot resolve published LMP root: {error}"))?;
    let directory = canonical.join(FERRUM_LMP_METADATA_DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err("Ferrum LMP metadata path exists but is not a real directory".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&directory)
                .map_err(|error| format!("cannot create Ferrum LMP metadata directory: {error}"))?;
        }
        Err(error) => return Err(format!("cannot inspect Ferrum LMP metadata directory: {error}")),
    }

    let destination = directory.join(FERRUM_LMP_METADATA_FILE);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err("Ferrum LMP installation metadata destination is not a regular file".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect Ferrum LMP metadata destination: {error}")),
    }

    let id = TRANSACTION_ID.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!("installation-{}-{id}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("cannot serialize Ferrum LMP installation metadata: {error}"))?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("cannot create temporary Ferrum LMP metadata file: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot write Ferrum LMP installation metadata: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, &destination) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot publish Ferrum LMP installation metadata: {error}"));
    }
    Ok(())
}

fn split_moddesc_list(value: Option<&String>) -> Vec<String> {
    value.into_iter().flat_map(|value| value.split(';'))
        .map(str::trim).filter(|value| !value.is_empty())
        .map(|value| value.replace('\\', "/"))
        .map(|value| value.strip_prefix("./").unwrap_or(&value).to_owned()).collect()
}

fn moddesc_relative(directory: &str, file: &str) -> Result<String, String> {
    let directory = directory.trim().replace('\\', "/");
    if directory.starts_with('/') || directory.split('/').next().is_some_and(|part| part.contains(':')) {
        return Err("ModDesc job directory must be relative".into());
    }
    let directory = directory.trim_start_matches("./").trim_matches('/');
    let file = file.trim().replace('\\', "/").trim_start_matches("./").to_owned();
    let relative = if directory.is_empty() || directory == "." { file } else { format!("{directory}/{file}") };
    safe_relative(&relative)?;
    Ok(relative)
}

/// Reads ME3Tweaks deployment metadata for installations (such as LMP) where
/// the source ModDesc.ini is stored outside the deployed game directory.
fn read_me3tweaks_install_metadata(root: &Path) -> Result<ClassicModMetadata, String> {
    let dlc_root = root.join("BioGame").join("DLC");
    let entries = fs::read_dir(&dlc_root)
        .map_err(|e| format!("no ModDesc.ini was found and ME3Tweaks metadata cannot be enumerated: {e}"))?;
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        if !file_type.is_dir() || file_type.is_symlink() { continue; }
        let metadata_path = entry.path().join("_metacmm.txt");
        let metadata = match fs::symlink_metadata(&metadata_path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot inspect {}: {error}", metadata_path.display())),
        };
        let _ = metadata;
        let contents = fs::read_to_string(&metadata_path)
            .map_err(|e| format!("cannot read {}: {e}", metadata_path.display()))?;
        let mut lines = contents.lines();
        let mod_name = lines.next().unwrap_or_default().trim().to_owned();
        let mod_version = lines.next().unwrap_or_default().trim().to_owned();
        if mod_name.is_empty() || mod_version.is_empty() { continue; }
        let mut values = BTreeMap::new();
        for line in lines {
            let line = line.trim();
            if line.is_empty() { continue; }
            // ME3Tweaks _metacmm.txt uses [KEY]value records, not
            // conventional INI [section] headers. Accept key=value as well
            // for compatibility with alternate metadata writers.
            if let Some(record) = line.strip_prefix('[') {
                if let Some((key, value)) = record.split_once(']') {
                    if !key.trim().is_empty() {
                        values.insert(key.trim().to_ascii_uppercase(), value.trim().to_owned());
                    }
                }
            } else if let Some((key, value)) = line.split_once('=') {
                values.insert(key.trim().to_ascii_uppercase(), value.trim().to_owned());
            }
        }
        // The standard MetaCMM NexusUpdateCode is a Nexus mod ID, not the
        // ME3Tweaks classic updater-service code. Only accept UPDATECODE from
        // alternate metadata writers; the standard install code is persisted
        // by Ferrum from the source ModDesc when we perform the fresh install.
        let update_code = values.get("UPDATECODE")
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|value| *value > 0);
        if !mod_name.eq_ignore_ascii_case("Legendary Edition Multiplayer") { continue; }
        candidates.push(ClassicModMetadata {
            mod_name: Some(mod_name),
            mod_version: Some(mod_version),
            update_code,
            moddesc_path: values.get("SOURCEMODDESC").cloned().unwrap_or_default(),
            // ME3Tweaks metadata does not describe the complete source-file
            // reference graph. Use the updater's full installed-tree inventory.
            referenced_files: None,
            referenced_directories: None,
        });
    }
    match candidates.len() {
        1 => Ok(candidates.remove(0)),
        0 => Err("no ModDesc.ini or valid Legendary Edition Multiplayer _metacmm.txt metadata was found in the selected LMP root".into()),
        count => Err(format!("found {count} matching LMP deployment metadata files; refusing ambiguous version detection")),
    }
}

/// Reads the classic ME3Tweaks updater code from an explicitly selected source
/// ModDesc.ini. The deployed _metacmm.txt stores a source-relative path and a
/// Nexus ID, not the classic update-service code, so the user may need to select
/// the original ModDesc from their ME3Tweaks mod library.
pub fn read_classic_update_code_from_moddesc(path: &Path) -> Result<u32, String> {
    let parent = path.parent()
        .ok_or_else(|| "source ModDesc.ini must have a parent directory".to_owned())?;
    reject_symlink_path_components(parent)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect source ModDesc.ini: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("source ModDesc.ini must be a regular file, not a symbolic link".into());
    }
    if !path.file_name().is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("moddesc.ini")) {
        return Err("select the original moddesc.ini file from the LMP source package or ME3Tweaks mod library".into());
    }
    if metadata.len() > 2 * 1024 * 1024 {
        return Err("source ModDesc.ini exceeds the 2 MiB safety limit".into());
    }
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("cannot read source ModDesc.ini: {error}"))?;
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current_section = String::new();
    for raw_line in contents.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].trim().to_ascii_uppercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue; };
        sections.entry(current_section.clone()).or_default()
            .insert(key.trim().to_ascii_lowercase(), value.trim().trim_matches('"').to_owned());
    }
    let mod_name = sections.get("MODINFO").and_then(|values| values.get("modname"))
        .or_else(|| sections.values().find_map(|values| values.get("modname")));
    if let Some(name) = mod_name {
        let lower = name.to_ascii_lowercase();
        if !(lower.contains("legendary edition multiplayer") || lower.contains("project milan")
            || lower == "lmp" || lower.starts_with("lmp ")) {
            return Err(format!("selected ModDesc.ini belongs to '{name}', not Legendary Edition Multiplayer"));
        }
    }
    let code = sections.get("UPDATES").and_then(|values| values.get("updatecode"))
        .or_else(|| sections.get("MODINFO").and_then(|values| values.get("updatecode")))
        .ok_or_else(|| "source ModDesc.ini does not contain [Updates] UpdateCode or legacy [ModInfo] UpdateCode".to_owned())?;
    let parsed = code.parse::<u32>()
        .map_err(|_| "source ModDesc.ini contains an invalid classic UpdateCode".to_owned())?;
    if parsed == 0 {
        return Err("source ModDesc.ini contains a zero classic UpdateCode".into());
    }
    Ok(parsed)
}

/// Reads classic ModDesc.ini metadata and extracts the simple file-reference
/// forms used by ME3Tweaks. Unsupported alternate/texture/headmorph layouts
/// deliberately return no reference list, triggering ME3Tweaks' full-directory
/// inventory fallback rather than guessing at file ownership.
pub fn read_classic_mod_metadata(root: &Path) -> Result<ClassicModMetadata, String> {
    reject_symlink_path_components(root)?;
    let root_metadata = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect selected mod root: {e}"))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("selected mod root must be a real directory, not a symbolic link".into());
    }
    let mut descriptor = None;
    for entry in fs::read_dir(root).map_err(|e| format!("cannot enumerate mod root: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().map_err(|e| e.to_string())?.is_file()
            && entry.file_name().to_string_lossy().eq_ignore_ascii_case("moddesc.ini") {
            descriptor = Some(entry.path());
            break;
        }
    }
    let Some(path) = descriptor else {
        return read_me3tweaks_install_metadata(root);
    };
    let contents = fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current_section = String::new();
    for raw_line in contents.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len()-1].trim().to_ascii_uppercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue; };
        sections.entry(current_section.clone()).or_default()
            .insert(key.trim().to_ascii_lowercase(), value.trim().trim_matches('"').to_owned());
    }
    let find_value = |key: &str| -> Option<String> {
        sections.get("MODINFO").and_then(|section| section.get(key)).cloned()
            .or_else(|| sections.values().find_map(|section| section.get(key).cloned()))
    };
    let mod_name = find_value("modname").filter(|value| !value.is_empty());
    let mod_version = find_value("modver").or_else(|| find_value("modversion")).filter(|value| !value.is_empty());
    let update_code = find_value("updatecode").map(|value| {
        value.parse::<u32>().map_err(|_| "ModDesc.ini contains an invalid updatecode".to_owned())
    }).transpose()?.filter(|value| *value > 0);

    const JOB_HEADERS: &[&str] = &[
        "BASEGAME", "CUSTOMDLC", "BRING_DOWN_THE_SKY", "PINNACLE_STATION", "ME1_CONFIG",
        "AEGIS_PACK", "APPEARANCE_PACK_1", "APPEARANCE_PACK_2", "ARC_PROJECTOR", "ARRIVAL",
        "BLOOD_DRAGON_ARMOR", "CERBERUS_WEAPON_ARMOR", "COLLECTORS_WEAPON_ARMOR",
        "EQUALIZER_PACK", "FIREPOWER_PACK", "FIREWALKER", "GENESIS", "INCISOR", "INFERNO_ARMOR",
        "KASUMI", "LAIR_OF_THE_SHADOW_BROKER", "NORMANDY_CRASH_SITE", "OVERLORD", "RECON_HOOD",
        "SENTRY_INTERFACE", "TERMINUS_WEAPON_ARMOR", "UMBRA_VISOR", "ZAEED", "ME2_RCWMOD",
        "BALANCE_CHANGES", "RESURGENCE", "REBELLION", "EARTH", "RETALIATION", "RECKONING",
        "PATCH1", "PATCH2", "FROM_ASHES", "EXTENDED_CUT", "LEVIATHAN", "OMEGA", "CITADEL",
        "CITADEL_BASE", "APPEARANCE", "FIREFIGHT", "GROUNDSIDE", "GENESIS2", "COLLECTORS_EDITION",
        "TESTPATCH", "LOCALIZATION", "LELAUNCHER", "GAME1_EMBEDDED_TLK",
    ];
    let mut referenced_files = Vec::new();
    let mut referenced_directories = Vec::new();
    let mut supported = true;
    let mut saw_job = false;
    let mut saw_payload_reference = false;

    for header in JOB_HEADERS {
        let Some(values) = sections.get(*header) else { continue; };
        saw_job = true;
        for key in ["altfiles", "altdlc", "mergemods", "texturemodreferences", "headmorphfiles", "game1tlkxmls"] {
            if values.get(key).is_some_and(|value| !value.trim().is_empty()) { supported = false; }
        }
        if values.get("gamedirectorystructure").is_some_and(|value| value.eq_ignore_ascii_case("true")) {
            supported = false;
        }
        let directory = values.get("moddir").map(String::as_str);
        let new_files = split_moddesc_list(values.get("newfiles"));
        let replace_targets = split_moddesc_list(values.get("replacefiles"));
        let add_files = split_moddesc_list(values.get("addfiles"));
        let add_targets = split_moddesc_list(values.get("addfilestargets"));
        if new_files.len() != replace_targets.len() || add_files.len() != add_targets.len() {
            supported = false;
        }
        if directory.is_none() && (!new_files.is_empty() || !add_files.is_empty()) {
            supported = false;
        }
        if let Some(directory) = directory {
            for file in new_files.into_iter().chain(add_files) {
                match moddesc_relative(directory, &file) {
                    Ok(path) => { referenced_files.push(path); saw_payload_reference = true; },
                    Err(_) => supported = false,
                }
            }
        }
    }

    if let Some(custom) = sections.get("CUSTOMDLC") {
        for key in ["altfiles", "altdlc"] {
            if custom.get(key).is_some_and(|value| !value.trim().is_empty()) { supported = false; }
        }
        if custom.keys().any(|key| key.starts_with("multilist")) { supported = false; }
        let sources = split_moddesc_list(custom.get("sourcedirs"));
        let destinations = split_moddesc_list(custom.get("destdirs"));
        if sources.len() != destinations.len() { supported = false; }
        for directory in sources {
            if safe_relative(&directory).is_ok() { referenced_directories.push(directory); saw_payload_reference = true; }
            else { supported = false; }
        }
    }

    if let Some(updates) = sections.get("UPDATES") {
        for file in split_moddesc_list(updates.get("additionaldeploymentfiles")) {
            if safe_relative(&file).is_ok() { referenced_files.push(file); saw_payload_reference = true; }
            else { supported = false; }
        }
        for directory in split_moddesc_list(updates.get("additionaldeploymentfolders")) {
            if safe_relative(&directory).is_ok() { referenced_directories.push(directory); saw_payload_reference = true; }
            else { supported = false; }
        }
    }

    if let Some(info) = sections.get("MODINFO") {
        if let Some(banner) = info.get("bannerimagename").filter(|value| !value.is_empty()) {
            match moddesc_relative("M3Images", banner) {
                Ok(path) => { referenced_files.push(path); saw_payload_reference = true; },
                Err(_) => supported = false,
            }
        }
    }

    referenced_files.push("moddesc.ini".into());
    referenced_files.sort_by_key(|value| value.to_lowercase());
    referenced_files.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    referenced_directories.sort_by_key(|value| value.to_lowercase());
    referenced_directories.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    let reference_lists = if supported && saw_job && saw_payload_reference && !referenced_files.is_empty() {
        (Some(referenced_files), Some(referenced_directories))
    } else {
        (None, None)
    };

    Ok(ClassicModMetadata {
        mod_name, mod_version, update_code,
        moddesc_path: path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned(),
        referenced_files: reference_lists.0,
        referenced_directories: reference_lists.1,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateFileStatus {
    pub path: String,
    pub state: String,
    pub installed_md5: Option<String>,
    pub local_source: Option<String>,
    pub compressed_download_size: u64,
    pub expected_size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheck {
    pub status: String,
    pub installed_version: String,
    pub target_version: String,
    pub update_code: u32,
    pub plan_id: String,
    pub server_folder: String,
    pub changelog: String,
    pub changed_files: usize,
    pub reused_files: usize,
    pub files_to_delete: Vec<String>,
    #[serde(skip)]
    delete_file_md5: BTreeMap<String, String>,
    pub download_size: u64,
    pub files: Vec<UpdateFileStatus>,
    /// Complete upstream file set for Core's installation receipt. This remains
    /// populated on the version-current fast path, where per-file work is skipped.
    pub tracked_paths: Vec<String>,
    /// The exact upstream XML response, returned so the host can retain the
    /// reviewed update plan and pass that same manifest to the apply request.
    pub manifest_xml: String,
    pub explanation: String,
}

fn reject_symlink_path_components(path: &Path) -> Result<(), String> {
    // Reject a selected root that is itself a symlink, but allow symlinked
    // ancestors such as /home -> /var/home (the standard Bazzite layout).
    // Inspect the canonical path for symlinks below the selected root.
    let selected = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect selected mod root {}: {e}", path.display()))?;
    if selected.file_type().is_symlink() {
        return Err(format!("selected mod root must not itself be a symbolic link: {}", path.display()));
    }
    if !selected.is_dir() {
        return Err(format!("selected mod root is not a directory: {}", path.display()));
    }
    let absolute = path.canonicalize()
        .map_err(|e| format!("cannot resolve selected mod root {}: {e}", path.display()))?;
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component);
        let metadata = fs::symlink_metadata(&current)
            .map_err(|e| format!("cannot inspect {}: {e}", current.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("symbolic links are not accepted inside the selected mod path: {}", current.display()));
        }
    }
    Ok(())
}

fn md5_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Md5::digest(bytes))
}

/// Internal approval fingerprints are not part of the ME3Tweaks wire format.
/// Use SHA-256 here while retaining MD5 for upstream file-hash compatibility.
fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

fn md5_file(path: &Path) -> Result<(String, u64), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(format!("not a regular non-symlink file: {}", path.display()));
    }
    let mut file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hasher = Md5::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok((format!("{:x}", hasher.finalize()), metadata.len()))
}

fn safe_relative(value: &str) -> Result<PathBuf, String> {
    if value.contains(':') {
        return Err("path contains a Windows drive prefix".into());
    }
    crate::validate_relative_path(value)
}

fn checked_target(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative_path = safe_relative(relative)?;
    let mut current = root.to_path_buf();
    for component in relative_path.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("symbolic link in managed update path: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", current.display())),
        }
    }
    if !current.starts_with(root) {
        return Err("update path escapes the selected installation".into());
    }
    Ok(current)
}

fn collect_local_files(root: &Path) -> Result<Vec<LocalFile>, String> {
    fn walk(root: &Path, current: &Path, output: &mut Vec<LocalFile>) -> Result<(), String> {
        let entries = fs::read_dir(current).map_err(|e| format!("cannot enumerate {}: {e}", current.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if metadata.file_type().is_symlink() {
                return Err(format!("symbolic link found inside managed mod directory: {}", path.display()));
            }
            if metadata.is_dir() {
                if path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".ferrum-")) { continue; }
                walk(root, &path, output)?;
            } else if metadata.is_file() {
                let relative = path.strip_prefix(root).map_err(|e| e.to_string())?
                    .to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
                // Ferrum-private transaction and marker files are never part of the upstream mod inventory.
                if relative.starts_with(".ferrum-") { continue; }
                let (md5, _) = md5_file(&path)?;
                output.push(LocalFile { path: relative, md5 });
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    files.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));
    Ok(files)
}

fn attr<'a>(node: Node<'a, 'a>, name: &str) -> Result<&'a str, String> {
    node.attribute(name).ok_or_else(|| format!("updater XML is missing the {name} attribute"))
}

fn parse_manifest(xml: &str, expected_code: u32) -> Result<ServerManifest, String> {
    let document = Document::parse(xml).map_err(|e| format!("invalid ME3Tweaks updater XML: {e}"))?;
    let root = document.root_element();
    let mods: Vec<_> = root.children().filter(|n| n.is_element() && n.tag_name().name() == "mod").collect();
    let matching: Vec<_> = mods.into_iter().filter(|node| {
        node.attribute("updatecode").and_then(|v| v.parse::<u32>().ok()) == Some(expected_code)
    }).collect();
    if matching.len() != 1 {
        return Err(format!("ME3Tweaks returned {} classic mod records for update code {expected_code}; expected exactly one", matching.len()));
    }
    let node = matching[0];
    let version = attr(node, "version")?.to_owned();
    let folder = attr(node, "folder")?.to_owned();
    if parse_dotnet_version(&version).is_none() || folder.trim().is_empty() || folder.ends_with('/') {
        return Err("ME3Tweaks updater response contains an invalid .NET version or storage folder".into());
    }
    safe_relative(&folder)?;
    let changelog = node.attribute("changelog").unwrap_or_default().to_owned();
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for child in node.children().filter(|n| n.is_element() && n.tag_name().name() == "sourcefile") {
        let path = child.text().unwrap_or_default().trim().replace('\\', "/");
        if path.is_empty() || path.ends_with('/') { return Err("ME3Tweaks updater manifest contains an invalid file path".into()); }
        safe_relative(&path)?;
        if !seen.insert(path.to_lowercase()) {
            return Err(format!("duplicate case-insensitive path in updater manifest: {path}"));
        }
        let md5 = attr(child, "hash")?.to_ascii_lowercase();
        let compressed_md5 = attr(child, "lzmahash")?.to_ascii_lowercase();
        if md5.len() != 32 || !md5.bytes().all(|b| b.is_ascii_hexdigit())
            || compressed_md5.len() != 32 || !compressed_md5.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid MD5 value for {path}"));
        }
        let size = attr(child, "size")?.parse::<u64>().map_err(|_| format!("invalid file size for {path}"))?;
        let compressed_size = attr(child, "lzmasize")?.parse::<u64>().map_err(|_| format!("invalid compressed size for {path}"))?;
        let timestamp_ticks = child.attribute("timestamp").unwrap_or("0").parse::<i64>()
            .map_err(|_| format!("invalid timestamp for {path}"))?;
        files.push(ServerFile { path, md5, compressed_md5, size, compressed_size, timestamp_ticks });
    }
    if files.is_empty() {
        return Err("ME3Tweaks updater manifest contains no source files".into());
    }
    let mut blacklisted_files = Vec::new();
    for child in node.children().filter(|n| n.is_element() && n.tag_name().name() == "blacklistedfile") {
        let path = child.text().unwrap_or_default().trim().replace('\\', "/");
        safe_relative(&path)?;
        blacklisted_files.push(path);
    }
    Ok(ServerManifest {
        update_code: expected_code, version, changelog, folder, files,
        blacklisted_files, xml: xml.to_owned(),
    })
}

fn fetch_manifest(update_code: u32) -> Result<Option<ServerManifest>, String> {
    if update_code == 0 { return Err("ME3Tweaks classic update code must be greater than zero".into()); }
    let client = Client::builder().timeout(Duration::from_secs(45)).user_agent("Ferrum-Mass-Effect-Module/0.3").build()
        .map_err(|e| format!("cannot create updater HTTP client: {e}"))?;
    let request = json!({ "classic": [update_code], "modmaker": [], "nexus": {} });
    let response = client.post(UPDATE_CHECK_URL).json(&request).send()
        .map_err(|e| format!("ME3Tweaks update check failed: {e}"))?
        .error_for_status().map_err(|e| format!("ME3Tweaks update check returned an HTTP error: {e}"))?;
    let xml = response.text().map_err(|e| format!("cannot read ME3Tweaks update manifest: {e}"))?;
    let document = Document::parse(&xml).map_err(|e| format!("invalid ME3Tweaks updater XML: {e}"))?;
    let matching_count = document.root_element().children()
        .filter(|node| node.is_element() && node.tag_name().name() == "mod")
        .filter(|node| node.attribute("updatecode").and_then(|value| value.parse::<u32>().ok()) == Some(update_code))
        .count();
    if matching_count == 0 {
        return Ok(None);
    }
    parse_manifest(&xml, update_code).map(Some)
}

/// Mirrors System.Version.TryParse for the classic updater's version fields:
/// two to four numeric components, with no suffixes or partial component parsing.
fn parse_dotnet_version(value: &str) -> Option<Vec<u64>> {
    let components: Vec<&str> = value.split('.').collect();
    if !(2..=4).contains(&components.len()) {
        return None;
    }
    components.into_iter().map(|component| {
        if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        component.parse::<i32>().ok().map(|value| value as u64)
    }).collect()
}

fn compare_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    fn parts(value: &str) -> Option<[i64; 4]> {
        let components: Vec<&str> = value.split('.').collect();
        if !(2..=4).contains(&components.len()) { return None; }
        let mut parsed = [-1i64; 4];
        for (index, component) in components.iter().enumerate() {
            if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            parsed[index] = component.parse::<i32>().ok()? as i64;
        }
        Some(parsed)
    }
    Some(parts(left)?.cmp(&parts(right)?))
}

/// Whether this directory is a self-contained ModManager mod root rather than
/// a deployed game directory located via ME3Tweaks _metacmm.txt metadata.
fn has_root_moddesc(root: &Path, expected_update_code: u32) -> bool {
    read_classic_mod_metadata(root).is_ok_and(|metadata| {
        metadata.moddesc_path.eq_ignore_ascii_case("ModDesc.ini")
            && metadata.update_code == Some(expected_update_code)
    })
}

/// Ferrum-managed native support assets must never be removed by the
/// upstream classic-mod blacklist during an incremental LMP update.
fn is_ferrum_native_support_path(path: &str) -> bool {
    let normalized = path.to_ascii_lowercase();
    if normalized == "binaries/win64/bink2w64.dll"
        || normalized == "binaries/win64/bink2w64_original.dll" {
        return true;
    }
    if let Some(name) = normalized.strip_prefix("binaries/win64/asi/") {
        return !name.contains('/') && name.ends_with(".asi");
    }
    if let Some(name) = normalized.strip_prefix("binaries/win64/") {
        if !name.contains('/') && name.ends_with(".dll") {
            return ["msvcp", "vcruntime", "concrt", "vcomp", "vcamp", "ucrtbase", "api-ms-win-crt-"]
                .iter().any(|prefix| name.starts_with(prefix));
        }
    }
    false
}

fn reference_inventory(root: &Path, all_files: &[LocalFile]) -> Vec<LocalFile> {
    let Ok(metadata) = read_classic_mod_metadata(root) else { return all_files.to_vec(); };
    let (Some(files), Some(directories)) = (metadata.referenced_files, metadata.referenced_directories) else {
        return all_files.to_vec();
    };
    let mut selected: BTreeMap<String, LocalFile> = BTreeMap::new();
    for reference in files {
        let Some(local) = all_files.iter().find(|file| file.path.eq_ignore_ascii_case(&reference)) else {
            return all_files.to_vec();
        };
        selected.insert(local.path.to_lowercase(), local.clone());
    }
    for directory in directories {
        let prefix = format!("{}/", directory.trim_end_matches('/')).to_lowercase();
        let mut found = false;
        for local in all_files.iter().filter(|file| file.path.to_lowercase().starts_with(&prefix)) {
            selected.insert(local.path.to_lowercase(), local.clone());
            found = true;
        }
        if !found { return all_files.to_vec(); }
    }
    if selected.is_empty() { all_files.to_vec() } else { selected.into_values().collect() }
}

fn build_plan(root: &Path, installed_version: &str, manifest: &ServerManifest, force: bool) -> Result<UpdateCheck, String> {
    reject_symlink_path_components(root)?;
    let root_metadata = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect selected mod root: {e}"))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("selected mod root must be a real directory, not a symbolic link".into());
    }
    let root = root.canonicalize().map_err(|e| format!("cannot resolve LMP mod root: {e}"))?;
    if !root.is_dir() { return Err("LMP mod root must be a directory".into()); }
    let version_cmp = compare_versions(&manifest.version, installed_version);
    let version_current = !force && matches!(version_cmp, Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal));
    if version_current {
        return Ok(UpdateCheck {
            status: "up_to_date".into(), installed_version: installed_version.into(), target_version: manifest.version.clone(),
            update_code: manifest.update_code, plan_id: sha256_bytes(format!("{}|{}|{}", root.display(), installed_version, manifest.xml).as_bytes()), server_folder: manifest.folder.clone(), changelog: manifest.changelog.clone(),
            changed_files: 0, reused_files: 0, files_to_delete: Vec::new(), delete_file_md5: BTreeMap::new(), download_size: 0, files: Vec::new(),
            tracked_paths: manifest.files.iter().map(|file| file.path.clone()).collect(),
            manifest_xml: manifest.xml.clone(), explanation: "The installed mod version is already current according to the ME3Tweaks updater service.".into(),
        });
    }

    let local_files = collect_local_files(&root)?;
    let reference_files = reference_inventory(&root, &local_files);
    let mut all_by_path = BTreeMap::new();
    for file in &local_files { all_by_path.insert(file.path.to_lowercase(), file); }
    let mut reference_by_path = BTreeMap::new();
    for file in &reference_files { reference_by_path.insert(file.path.to_lowercase(), file); }
    let server_paths: BTreeSet<String> = manifest.files.iter().map(|f| f.path.to_ascii_lowercase()).collect();

    let mut statuses = Vec::new();
    let mut download_size = 0u64;
    let mut reused_files = 0usize;
    for server_file in &manifest.files {
        let existing_at_path = reference_by_path.get(&server_file.path.to_lowercase()).copied();
        let mut state = "download";
        let installed_md5 = all_by_path.get(&server_file.path.to_lowercase()).map(|local| local.md5.clone());
        let mut local_source = None;
        if let Some(local) = existing_at_path {
            if local.md5.eq_ignore_ascii_case(&server_file.md5) {
                if local.path == server_file.path {
                    state = "unchanged";
                } else {
                    // Windows treats these paths as equivalent; on Linux the
                    // case-sensitive game filesystem needs the server's exact spelling.
                    state = "reuse_local";
                    local_source = Some(local.path.clone());
                    reused_files += 1;
                }
            }
        }
        if state == "download" {
            if let Some(local) = reference_files.iter().find(|local| local.md5.eq_ignore_ascii_case(&server_file.md5)) {
                state = "reuse_local";
                local_source = Some(local.path.clone());
                reused_files += 1;
            }
        }
        if state == "download" {
            download_size = download_size.saturating_add(server_file.compressed_size);
        }
        statuses.push(UpdateFileStatus {
            path: server_file.path.clone(), state: state.into(), installed_md5, local_source,
            compressed_download_size: if state == "download" { server_file.compressed_size } else { 0 },
            expected_size: server_file.size,
        });
    }

    statuses.sort_by(|left, right| left.path.to_lowercase().cmp(&right.path.to_lowercase()));

    let mut deletions = Vec::new();
    // A deployed LMP game root is not an isolated ModManager mod folder. Its
    // _metacmm.txt points back to a source ModDesc outside this directory, so
    // recursively deleting every path absent from the update manifest would
    // remove vanilla LE3 files, Bink, VC runtime DLLs and unrelated ASI plugins.
    // Broad upstream cleanup is enabled only when this root contains its own
    // ModDesc.ini, which identifies a self-contained mod directory.
    for blacklisted in &manifest.blacklisted_files {
        let key = blacklisted.to_ascii_lowercase();
        if !server_paths.contains(&key) && !is_ferrum_native_support_path(blacklisted) {
            if let Some(local) = all_by_path.get(&key) {
                deletions.push(local.path.clone());
            }
        }
    }
    for status in &statuses {
        // On Linux, replace a case-only path mismatch so the final spelling
        // matches the upstream Windows manifest without retaining two names.
        if let Some(source) = status.local_source.as_deref() {
            if source != status.path && source.eq_ignore_ascii_case(&status.path) {
                if let Some(local) = all_by_path.get(&source.to_ascii_lowercase()) {
                    deletions.push(local.path.clone());
                }
            }
        }
    }
    if has_root_moddesc(&root, manifest.update_code) {
        for local in &local_files {
            if !server_paths.contains(&local.path.to_ascii_lowercase())
                && !deletions.iter().any(|p| p.eq_ignore_ascii_case(&local.path)) {
                deletions.push(local.path.clone());
            }
        }
    }
    deletions.sort_by_key(|p| p.to_lowercase());
    deletions.dedup();
    let delete_file_md5: BTreeMap<String, String> = deletions.iter().filter_map(|path| {
        all_by_path.get(&path.to_lowercase()).map(|file| (path.clone(), file.md5.clone()))
    }).collect();

    let changed_files = statuses.iter().filter(|f| f.state != "unchanged").count();
    let plan_id = sha256_bytes(&serde_json::to_vec(&json!({
        "root": root.display().to_string(), "installed_version": installed_version,
        "target_version": manifest.version, "update_code": manifest.update_code,
        // Bind approval to the complete server manifest, not just the visible
        // file operations. Storage folder, compressed hashes, timestamps and
        // blacklist metadata can change without changing the file-status list.
        "manifest_xml": manifest.xml,
        "files": statuses, "files_to_delete": deletions, "local_inventory": local_files
    })).map_err(|e| format!("cannot fingerprint update plan: {e}"))?);
    Ok(UpdateCheck {
        status: if changed_files == 0 && deletions.is_empty() { "up_to_date".into() } else { "update_available".into() },
        installed_version: installed_version.into(), target_version: manifest.version.clone(),
        update_code: manifest.update_code, plan_id, server_folder: manifest.folder.clone(), changelog: manifest.changelog.clone(),
        changed_files, reused_files, files_to_delete: deletions, delete_file_md5, download_size, files: statuses,
        tracked_paths: manifest.files.iter().map(|file| file.path.clone()).collect(),
        manifest_xml: manifest.xml.clone(),
        explanation: "The ME3Tweaks-compatible incremental update plan is ready. Only missing or changed content is downloaded; matching local content is reused. Review replacements and removals before approving application.".into(),
    })
}

/// Checks the upstream ME3Tweaks classic updater endpoint and builds a read-only
/// incremental plan using the installed mod's complete file inventory.
pub fn check_update(root: &Path, installed_version: &str, update_code: u32, force: bool) -> Result<UpdateCheck, String> {
    let Some(manifest) = fetch_manifest(update_code)? else {
        reject_symlink_path_components(root)?;
        let metadata = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect selected mod root: {e}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("selected mod root must be a real directory, not a symbolic link".into());
        }
        let canonical = root.canonicalize().map_err(|e| format!("cannot resolve LMP mod root: {e}"))?;
        return Ok(UpdateCheck {
            status: "up_to_date".into(), installed_version: installed_version.into(),
            target_version: installed_version.into(), update_code,
            plan_id: sha256_bytes(format!("{}|{}|{}|no-update", canonical.display(), installed_version, update_code).as_bytes()),
            server_folder: String::new(), changelog: String::new(), changed_files: 0, reused_files: 0,
            files_to_delete: Vec::new(), delete_file_md5: BTreeMap::new(), download_size: 0,
            files: Vec::new(), tracked_paths: Vec::new(), manifest_xml: String::new(),
            explanation: "ME3Tweaks returned no update entry for this classic update code.".into(),
        });
    };
    build_plan(root, installed_version, &manifest, force)
}

struct LimitedWriter {
    bytes: Vec<u8>,
    limit: u64,
}
impl Write for LimitedWriter {
    fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
        if (self.bytes.len() as u64).saturating_add(input.len() as u64) > self.limit {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "decompressed payload exceeds manifest size"));
        }
        self.bytes.extend_from_slice(input);
        Ok(input.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

fn lzma_decompress_payload(payload: &[u8], expected_size: u64) -> Result<Vec<u8>, String> {
    let mut input = Cursor::new(payload);
    let mut output = LimitedWriter { bytes: Vec::new(), limit: expected_size };
    lzma_rs::lzma_decompress(&mut input, &mut output)
        .map_err(|e| format!("ME3Tweaks LZMA payload could not be decompressed: {e}"))?;
    Ok(output.bytes)
}

fn payload_url(manifest: &ServerManifest, file: &ServerFile) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(UPDATE_STORAGE_ROOT)
        .map_err(|e| format!("invalid ME3Tweaks payload base URL: {e}"))?;
    {
        let mut segments = url.path_segments_mut().map_err(|_| "ME3Tweaks payload URL cannot accept path segments")?;
        segments.pop_if_empty();
        for segment in manifest.folder.split('/') { segments.push(segment); }
        let parts: Vec<&str> = file.path.split('/').collect();
        for segment in parts.iter().take(parts.len().saturating_sub(1)) {
            segments.push(segment);
        }
        let last = parts.last().ok_or("updater manifest contains an empty payload path")?;
        segments.push(&format!("{last}.lzma"));
    }
    Ok(url)
}

fn download_one(client: &Client, manifest: &ServerManifest, file: &ServerFile) -> Result<Vec<u8>, String> {
    let url = payload_url(manifest, file)?;
    let response = client.get(url).send().map_err(|e| format!("download failed for {}: {e}", file.path))?
        .error_for_status().map_err(|e| format!("download returned an HTTP error for {}: {e}", file.path))?;
    let mut bytes = Vec::new();
    response.take(file.compressed_size.saturating_add(1)).read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read compressed payload for {}: {e}", file.path))?;
    if bytes.len() as u64 != file.compressed_size {
        return Err(format!("compressed payload size mismatch for {}: expected {}, received {}", file.path, file.compressed_size, bytes.len()));
    }
    let actual_compressed_hash = md5_bytes(&bytes);
    if !actual_compressed_hash.eq_ignore_ascii_case(&file.compressed_md5) {
        return Err(format!("compressed payload MD5 mismatch for {}", file.path));
    }
    let decompressed = lzma_decompress_payload(&bytes, file.size)?;
    if decompressed.len() as u64 != file.size {
        return Err(format!("decompressed file size mismatch for {}: expected {}, received {}", file.path, file.size, decompressed.len()));
    }
    if !md5_bytes(&decompressed).eq_ignore_ascii_case(&file.md5) {
        return Err(format!("decompressed file MD5 mismatch for {}", file.path));
    }
    Ok(decompressed)
}

fn timestamp_from_ticks(ticks: i64) -> Option<SystemTime> {
    if ticks <= 0 { return None; }
    const DOTNET_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
    let unix_ticks = ticks.checked_sub(DOTNET_EPOCH_TICKS)?;
    if unix_ticks < 0 { return None; }
    let seconds = unix_ticks / 10_000_000;
    let nanos = ((unix_ticks % 10_000_000) * 100) as u32;
    UNIX_EPOCH.checked_add(Duration::new(seconds as u64, nanos))
}

/// Verify every path described by the reviewed update manifest without
/// treating unrelated files in a deployed LE3 game root as mod-owned.
fn verify_installed_manifest(
    root: &Path,
    manifest: &ServerManifest,
    deleted_paths: &[String],
) -> Result<(), String> {
    for server in &manifest.files {
        let target = checked_target(root, &server.path)?;
        match fs::symlink_metadata(&target) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("post-update verification failed: expected file is missing: {}", server.path));
            }
            Err(error) => return Err(format!("post-update verification failed for {}: {error}", server.path)),
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(format!("post-update verification failed: expected a regular file: {}", server.path));
            }
            Ok(_) => {}
        }
        let (actual_md5, actual_size) = md5_file(&target)
            .map_err(|error| format!("post-update verification failed for {}: {error}", server.path))?;
        if actual_size != server.size {
            return Err(format!(
                "post-update verification failed: size mismatch for {} (expected {}, received {})",
                server.path, server.size, actual_size
            ));
        }
        if !actual_md5.eq_ignore_ascii_case(&server.md5) {
            return Err(format!("post-update verification failed: MD5 mismatch for {}", server.path));
        }
    }
    for relative in deleted_paths {
        let target = checked_target(root, relative)?;
        if target.exists() {
            return Err(format!("post-update verification failed: obsolete managed file remains: {relative}"));
        }
    }
    Ok(())
}

fn remove_empty_directories(root: &Path) {
    fn visit(path: &Path) {
        let Ok(entries) = fs::read_dir(path) else { return; };
        let children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        for child in &children {
            if child.is_dir() && !child.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".ferrum-")) {
                visit(child);
                if fs::read_dir(child).is_ok_and(|mut entries| entries.next().is_none()) {
                    let _ = fs::remove_dir(child);
                }
            }
        }
    }
    visit(root);
}

fn rollback(stage: &Path, changed: &[(PathBuf, Option<PathBuf>)]) -> Result<(), String> {
    let mut failures = Vec::new();
    for (target, backup) in changed.iter().rev() {
        let result = if let Some(backup) = backup {
            fs::copy(backup, target).map(|_| ())
        } else {
            match fs::remove_file(target) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        };
        if let Err(error) = result {
            failures.push(format!("{}: {error}", target.display()));
        }
    }

    // Keep the staging directory and its backups if any restoration failed.
    if failures.is_empty() {
        if let Err(error) = fs::remove_dir_all(stage) {
            failures.push(format!("cannot remove recovery staging directory {}: {error}", stage.display()));
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("rollback could not fully restore the installation: {}", failures.join("; ")))
    }
}

/// Applies an exact upstream XML manifest after explicit approval. The plan is
/// recalculated against disk before any network payload is accepted or changed.
pub fn apply_update(root: &Path, installed_version: &str, manifest_xml: &str, approved_plan_id: &str, approved: bool) -> Result<UpdateCheck, String> {
    if !approved { return Err("update application requires explicit user approval".into()); }
    let document = Document::parse(manifest_xml).map_err(|e| format!("invalid reviewed updater XML: {e}"))?;
    let code = document.root_element().children()
        .filter(|n| n.is_element() && n.tag_name().name() == "mod")
        .find_map(|n| n.attribute("updatecode").and_then(|v| v.parse::<u32>().ok()))
        .ok_or("updater manifest does not contain a classic update code")?;
    let _reviewed_manifest = parse_manifest(manifest_xml, code)?;
    // Re-fetch before applying so a stale or caller-forged manifest cannot silently
    // replace the server's currently published update plan after approval.
    let current_manifest = fetch_manifest(code)?
        .ok_or("ME3Tweaks no longer advertises an update for this classic update code")?;
    if current_manifest.xml.trim() != manifest_xml.trim() {
        return Err("the ME3Tweaks update manifest changed after it was reviewed; check for updates again before approving".into());
    }
    let manifest = current_manifest;
    reject_symlink_path_components(root)?;
    let original_root_metadata = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect selected mod root: {e}"))?;
    if original_root_metadata.file_type().is_symlink() || !original_root_metadata.is_dir() {
        return Err("selected mod root must be a real directory, not a symbolic link".into());
    }
    let plan = build_plan(root, installed_version, &manifest, true)?;
    if plan.status != "update_available" { return Err(format!("no applicable update: {}", plan.status)); }
    if plan.plan_id != approved_plan_id { return Err("the installed files or update plan changed after review; check for updates again before approving".into()); }
    let root = root.canonicalize().map_err(|e| format!("cannot resolve LMP mod root: {e}"))?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let stage = root.join(format!(".ferrum-update-stage-{nonce}-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir(&stage).map_err(|e| format!("cannot create update staging directory: {e}"))?;

    let mut changes: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let result = (|| -> Result<(), String> {
        let client = Client::builder().timeout(Duration::from_secs(180)).user_agent("Ferrum-Mass-Effect-Module/0.3")
            .build().map_err(|e| e.to_string())?;
        let mut download_files: Vec<&ServerFile> = manifest.files.iter().filter(|server| {
            let state = plan.files.iter().find(|f| f.path.eq_ignore_ascii_case(&server.path)).map(|f| f.state.as_str()).unwrap_or("download");
            state == "download"
        }).collect();
        download_files.sort_by(|left, right| left.path.to_lowercase().cmp(&right.path.to_lowercase()));
        let pool = rayon::ThreadPoolBuilder::new().num_threads(MAX_PARALLEL_DOWNLOADS).build()
            .map_err(|e| format!("cannot create download pool: {e}"))?;
        let downloaded: Vec<(String, Vec<u8>)> = pool.install(|| {
            download_files.par_iter().map(|file| {
                download_one(&client, &manifest, file).map(|bytes| (file.path.clone(), bytes))
            }).collect::<Result<Vec<_>, _>>()
        })?;

        for (relative, bytes) in downloaded {
            let _ = checked_target(&root, &relative)?;
            let staged = stage.join("new").join(safe_relative(&relative)?);
            let parent = staged.parent().ok_or("staged path has no parent")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let mut output = OpenOptions::new().write(true).create_new(true).open(&staged).map_err(|e| e.to_string())?;
            output.write_all(&bytes).map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            if let Some(server) = manifest.files.iter().find(|f| f.path.eq_ignore_ascii_case(&relative)) {
                if let Some(timestamp) = timestamp_from_ticks(server.timestamp_ticks) {
                    File::options().write(true).open(&staged).and_then(|file| file.set_times(std::fs::FileTimes::new().set_modified(timestamp)))
                        .map_err(|e| format!("cannot apply upstream file timestamp for {}: {e}", relative))?;
                }
            }
        }

        // Prepare all local clones before changing the installation.
        for status in &plan.files {
            if status.state == "reuse_local" {
                let source = status.local_source.as_deref().ok_or("local reuse operation has no source")?;
                let source_path = checked_target(&root, source)?;
                let expected = manifest.files.iter().find(|file| file.path.eq_ignore_ascii_case(&status.path))
                    .ok_or_else(|| format!("missing manifest entry for local clone {}", status.path))?;
                let (source_hash, _) = md5_file(&source_path)?;
                if !source_hash.eq_ignore_ascii_case(&expected.md5) {
                    return Err(format!("local reuse source changed after review: {source}"));
                }
                let staged = stage.join("new").join(safe_relative(&status.path)?);
                let parent = staged.parent().ok_or("staged clone path has no parent")?;
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                fs::copy(&source_path, &staged).map_err(|e| format!("cannot stage local clone {}: {e}", status.path))?;
                let (staged_hash, _) = md5_file(&staged)?;
                if !staged_hash.eq_ignore_ascii_case(&expected.md5) {
                    return Err(format!("staged local clone failed MD5 verification: {}", status.path));
                }
            }
        }

        let backup_root = stage.join("backups");
        fs::create_dir_all(&backup_root).map_err(|e| e.to_string())?;
        let mut targets: Vec<String> = plan.files.iter().filter(|f| f.state != "unchanged").map(|f| f.path.clone()).collect();
        targets.sort_by_key(|p| p.to_lowercase());

        for (index, relative) in targets.iter().enumerate() {
            let target = checked_target(&root, relative)?;
            let staged = stage.join("new").join(safe_relative(relative)?);
            if !staged.is_file() { return Err(format!("staged update file is missing: {relative}")); }
            if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            if target.exists() {
                let metadata = fs::metadata(&target).map_err(|e| e.to_string())?;
                fs::set_permissions(&staged, metadata.permissions()).map_err(|e| format!("cannot preserve file permissions for {relative}: {e}"))?;
            }
            let backup = backup_root.join(format!("file-{index}.bak"));
            let existed = target.exists();
            if existed {
                let (current_hash, _) = md5_file(&target)?;
                if let Some(local) = plan.files.iter().find(|f| f.path.eq_ignore_ascii_case(relative)) {
                    if local.installed_md5.as_deref() != Some(current_hash.as_str()) {
                        return Err(format!("installed file changed while update was being prepared: {relative}"));
                    }
                }
                fs::copy(&target, &backup).map_err(|e| format!("cannot back up {}: {e}", target.display()))?;
            }
            if let Err(error) = fs::rename(&staged, &target) {
                return Err(format!("cannot install {relative}: {error}"));
            }
            changes.push((target, if existed { Some(backup) } else { None }));
        }

        // Match the upstream resulting file set, while keeping Ferrum-private files out of deletion.
        for (index, relative) in plan.files_to_delete.iter().enumerate() {
            let target = checked_target(&root, relative)?;
            if !target.exists() { continue; }
            let (current_hash, _) = md5_file(&target)?;
            if plan.delete_file_md5.get(relative).is_none_or(|expected| !expected.eq_ignore_ascii_case(&current_hash)) {
                return Err(format!("obsolete file changed after update review: {relative}"));
            }
            let backup = backup_root.join(format!("deleted-{index}.bak"));
            fs::copy(&target, &backup).map_err(|e| format!("cannot back up obsolete file {relative}: {e}"))?;
            if let Err(error) = fs::remove_file(&target) {
                return Err(format!("cannot remove obsolete file {relative}: {error}"));
            }
            changes.push((target, Some(backup)));
        }
        // Verify every final file and reject leftovers before discarding the
        // rollback copies. A successful version comparison alone is not enough:
        // build_plan() intentionally has a version-current fast path.
        verify_installed_manifest(&root, &manifest, &plan.files_to_delete)?;
        Ok(())
    })();

    if let Err(error) = result {
        return match rollback(&stage, &changes) {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(format!(
                "{error}; {rollback_error}. Recovery files are retained at {}",
                stage.display()
            )),
        };
    }
    let _ = fs::remove_dir_all(&stage);
    remove_empty_directories(&root);
    let completed = build_plan(&root, &manifest.version, &manifest, false)?;
    Ok(completed)
}


#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingClassicUpdate {
    schema_version: u32,
    installation_root: String,
    installed_version: String,
    update_code: u32,
    plan_id: String,
    manifest_xml: String,
    expires_at_unix: u64,
}

fn pending_classic_update_path(root: &Path) -> Result<(PathBuf, PathBuf), String> {
    let metadata = fs::symlink_metadata(root)
        .map_err(|error| format!("cannot inspect selected LMP root: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("selected LMP root must be a real directory, not a symbolic link".into());
    }
    let canonical = root.canonicalize()
        .map_err(|error| format!("cannot resolve selected LMP root: {error}"))?;
    let directory = canonical.join(FERRUM_LMP_METADATA_DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err("Ferrum LMP metadata directory must be a real directory".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&directory)
                .map_err(|error| format!("cannot create Ferrum LMP metadata directory: {error}"))?;
        }
        Err(error) => return Err(format!("cannot inspect Ferrum LMP metadata directory: {error}")),
    }
    Ok((canonical.clone(), directory.join(PENDING_CLASSIC_UPDATE_FILE)))
}

fn remove_pending_classic_update(root: &Path) -> Result<(), String> {
    let (_, path) = pending_classic_update_path(root)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() =>
            Err("pending LMP update record must be a regular file".into()),
        Ok(_) => fs::remove_file(&path)
            .map_err(|error| format!("cannot remove pending LMP update record: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect pending LMP update record: {error}")),
    }
}

fn store_pending_classic_update(root: &Path, check: &UpdateCheck) -> Result<(), String> {
    if check.status != "update_available" || check.update_code == 0
        || check.plan_id.len() != 64
        || check.manifest_xml.is_empty()
        || check.manifest_xml.len() as u64 > MAX_PENDING_CLASSIC_UPDATE_BYTES {
        return Err("refusing to store an incomplete or invalid LMP update plan".into());
    }
    let (canonical, destination) = pending_classic_update_path(root)?;
    let pending = PendingClassicUpdate {
        schema_version: 1,
        installation_root: canonical.display().to_string(),
        installed_version: check.installed_version.clone(),
        update_code: check.update_code,
        plan_id: check.plan_id.clone(),
        manifest_xml: check.manifest_xml.clone(),
        expires_at_unix: now_unix().saturating_add(PENDING_CLASSIC_UPDATE_TTL_SECS),
    };
    let bytes = serde_json::to_vec(&pending)
        .map_err(|error| format!("cannot serialize pending LMP update plan: {error}"))?;
    if bytes.len() as u64 > MAX_PENDING_CLASSIC_UPDATE_BYTES {
        return Err("pending LMP update plan exceeds the 12 MiB limit".into());
    }
    let transaction = TRANSACTION_ID.fetch_add(1, Ordering::Relaxed);
    let temporary = destination.with_file_name(format!(
        "{PENDING_CLASSIC_UPDATE_FILE}.{}.{}.tmp",
        std::process::id(), transaction
    ));
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)
            .map_err(|error| format!("cannot create pending LMP update record: {error}"))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("cannot create pending LMP update record: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot write pending LMP update record: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, &destination) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot publish pending LMP update record: {error}"));
    }
    Ok(())
}

fn read_pending_classic_update(root: &Path) -> Result<PendingClassicUpdate, String> {
    let (canonical, path) = pending_classic_update_path(root)?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| if error.kind() == std::io::ErrorKind::NotFound {
            "No reviewed LMP update is waiting to be applied. Check for updates first.".to_owned()
        } else {
            format!("cannot inspect pending LMP update record: {error}")
        })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("pending LMP update record must be a regular file".into());
    }
    if metadata.len() > MAX_PENDING_CLASSIC_UPDATE_BYTES {
        return Err("pending LMP update record exceeds the 12 MiB limit".into());
    }
    let bytes = fs::read(&path)
        .map_err(|error| format!("cannot read pending LMP update record: {error}"))?;
    let pending: PendingClassicUpdate = serde_json::from_slice(&bytes)
        .map_err(|error| format!("pending LMP update record is invalid: {error}"))?;
    if pending.schema_version != 1
        || pending.installation_root != canonical.display().to_string()
        || pending.update_code == 0
        || pending.plan_id.len() != 64
        || !pending.plan_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || pending.manifest_xml.is_empty()
        || pending.manifest_xml.len() as u64 > MAX_PENDING_CLASSIC_UPDATE_BYTES {
        return Err("pending LMP update record failed validation".into());
    }
    if now_unix() >= pending.expires_at_unix {
        let _ = fs::remove_file(&path);
        return Err("The reviewed LMP update plan expired. Check for updates again before applying.".into());
    }
    Ok(pending)
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs())
}

fn compact_update_check(check: &UpdateCheck) -> serde_json::Value {
    json!({
        "status": check.status,
        "installed_version": check.installed_version,
        "target_version": check.target_version,
        "update_code": check.update_code,
        "plan_id": check.plan_id,
        "changelog": check.changelog,
        "changed_files": check.changed_files,
        "reused_files": check.reused_files,
        "files_to_delete": check.files_to_delete,
        "download_size": check.download_size,
        "files": check.files,
        "tracked_paths": check.tracked_paths,
        "explanation": check.explanation
    })
}

/// Checks the upstream ME3Tweaks updater and stores a short-lived review token
/// for an explicit second-step apply action. No files are modified here.
pub fn check_classic_lmp_update(
    root: &Path,
    manual_update_code: Option<u32>,
) -> Result<serde_json::Value, String> {
    let metadata = read_classic_mod_metadata(root)?;
    let ferrum_metadata = read_ferrum_lmp_install_metadata(root)?;
    let installed_version = ferrum_metadata.as_ref().and_then(|value| value.mod_version.clone())
        .or_else(|| metadata.mod_version.clone())
        .ok_or("installed LMP version could not be identified from Ferrum metadata or deployed _metacmm.txt")?;
    if manual_update_code == Some(0) {
        return Err("classic ME3Tweaks UpdateCode must be a positive integer".into());
    }
    let update_code = ferrum_metadata.as_ref().and_then(|value| value.update_code)
        .or(metadata.update_code)
        .or(manual_update_code)
        .ok_or("this deployed LMP installation has no stored classic update code. The deployed _metacmm.txt does not contain it; enter the numeric [Updates] UpdateCode once. Do not enter Nexus mod ID 2009.")?;
    let check = check_update(root, &installed_version, update_code, false)?;
    // Persist a manually supplied code only after the upstream check succeeds.
    if manual_update_code.is_some() && ferrum_metadata.as_ref().and_then(|value| value.update_code).is_none() {
        write_ferrum_lmp_install_metadata(root, &FerrumLmpInstallMetadata {
            schema_version: 1,
            update_code: Some(update_code),
            mod_name: ferrum_metadata.as_ref().and_then(|value| value.mod_name.clone()).or(metadata.mod_name.clone()),
            mod_version: Some(installed_version.clone()),
            archive_sha256: ferrum_metadata.as_ref().and_then(|value| value.archive_sha256.clone()),
        })?;
    }
    if check.status == "update_available" {
        store_pending_classic_update(root, &check)?;
    } else {
        remove_pending_classic_update(root)?;
    }
    Ok(compact_update_check(&check))
}

/// Applies only the most recently reviewed, unexpired plan for this exact
/// installation. apply_update re-fetches the server manifest and rechecks the
/// on-disk fingerprint before it writes anything.
pub fn apply_reviewed_classic_lmp_update(root: &Path) -> Result<serde_json::Value, String> {
    let pending = read_pending_classic_update(root)?;
    let result = apply_update(
        root,
        &pending.installed_version,
        &pending.manifest_xml,
        &pending.plan_id,
        true,
    )?;
    let mut response = compact_update_check(&result);
    if let Err(error) = remove_pending_classic_update(root) {
        response["cleanup_warning"] = serde_json::Value::String(format!(
            "The LMP update was applied and verified, but its temporary review record could not be removed: {error}"
        ));
    }
    Ok(response)
}

    #[test]
    fn reviewed_classic_update_plan_is_private_bound_to_install_and_expires() {
        let root = std::env::temp_dir().join(format!("ferrum-pending-update-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&root).unwrap();
        let check = UpdateCheck {
            status: "update_available".into(),
            installed_version: "1.0.0".into(),
            target_version: "1.1.0".into(),
            update_code: 42,
            plan_id: "a".repeat(64),
            server_folder: "lmp".into(),
            changelog: String::new(),
            changed_files: 1,
            reused_files: 0,
            files_to_delete: Vec::new(),
            delete_file_md5: BTreeMap::new(),
            download_size: 10,
            files: Vec::new(),
            tracked_paths: Vec::new(),
            manifest_xml: "<mods/>".into(),
            explanation: "test".into(),
        };
        store_pending_classic_update(&root, &check).unwrap();
        let pending = read_pending_classic_update(&root).unwrap();
        assert_eq!(pending.installation_root, root.canonicalize().unwrap().display().to_string());
        assert_eq!(pending.plan_id, "a".repeat(64));
        assert_eq!(pending.manifest_xml, "<mods/>");

        let other_root = root.with_extension("other");
        fs::create_dir_all(&other_root).unwrap();
        assert!(read_pending_classic_update(&other_root).is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(other_root).unwrap();
    }

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<mods><mod version="1.2.0" changelog="Update" updatecode="42" folder="lmp">
      <sourcefile hash="900150983cd24fb0d6963f7d28e17f72" lzmahash="d41d8cd98f00b204e9800998ecf8427e" size="3" lzmasize="0" timestamp="0">BioGame/test.bin</sourcefile>
      <blacklistedfile>BioGame/old.bin</blacklistedfile>
      <blacklistedfile>Binaries/Win64/bink2w64.dll</blacklistedfile>
      <blacklistedfile>Binaries/Win64/bink2w64_original.dll</blacklistedfile>
      <blacklistedfile>Binaries/Win64/ASI/LMPMilanHost-v25.0.asi</blacklistedfile>
      <blacklistedfile>Binaries/Win64/ASI/OtherPlugin.asi</blacklistedfile>
      <blacklistedfile>Binaries/Win64/vcruntime140.dll</blacklistedfile>
      <blacklistedfile>Binaries/Win64/msvcp140.dll</blacklistedfile>
    </mod></mods>"#;
    #[test]
    fn verifies_manifest_paths_without_rejecting_unowned_game_files() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-verify-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/test.bin"), b"abc").unwrap();
        fs::write(root.join("BioGame/unowned-vanilla-file.pcc"), b"vanilla").unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();
        verify_installed_manifest(&root, &manifest, &[]).unwrap();

        assert!(verify_installed_manifest(&root, &manifest, &["BioGame/unowned-vanilla-file.pcc".into()])
            .unwrap_err().contains("obsolete managed file remains"));
        fs::remove_file(root.join("BioGame/unowned-vanilla-file.pcc")).unwrap();
        fs::write(root.join("BioGame/test.bin"), b"xyz").unwrap();
        assert!(verify_installed_manifest(&root, &manifest, &[]).unwrap_err().contains("MD5 mismatch"));
        fs::remove_file(root.join("BioGame/test.bin")).unwrap();
        assert!(verify_installed_manifest(&root, &manifest, &[]).unwrap_err().contains("missing"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deployed_lmp_metadata_does_not_schedule_game_files_for_obsolete_cleanup() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-owned-files-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
        let meta = root.join("BioGame/DLC/DLC_MOD_ProjectMilan");
        fs::create_dir_all(&meta).unwrap();
        fs::create_dir_all(root.join("Binaries/Win64/ASI")).unwrap();
        fs::create_dir_all(root.join("BioGame/CookedPCConsole")).unwrap();
        fs::write(meta.join("_metacmm.txt"),
            "Legendary Edition Multiplayer\\n1.0.36\\n143\\n\\n[MDFEATURELEVEL]10\\n[SOURCEMODDESC]LMP\\\\Legendary Edition Multiplayer\\\\moddesc.ini\\n[NEXUSUPDATECODE]42\\n")
            .unwrap();
        fs::write(root.join("BioGame/old.bin"), b"obsolete").unwrap();
        fs::write(root.join("BioGame/CookedPCConsole/vanilla.pcc"), b"vanilla").unwrap();
        fs::write(root.join("Binaries/Win64/ASI/OtherPlugin.asi"), b"plugin").unwrap();
        fs::write(root.join("Binaries/Win64/ASI/LMPMilanHost-v25.0.asi"), b"milan").unwrap();
        fs::write(root.join("Binaries/Win64/vcruntime140.dll"), b"runtime").unwrap();
        fs::write(root.join("Binaries/Win64/msvcp140.dll"), b"runtime").unwrap();
        fs::write(root.join("Binaries/Win64/bink2w64.dll"), b"bink").unwrap();
        fs::write(root.join("Binaries/Win64/bink2w64_original.dll"), b"bink").unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();

        let plan = build_plan(&root, "1.0.0", &manifest, false).unwrap();

        assert_eq!(plan.files_to_delete, vec!["BioGame/old.bin"]);
        assert!(!plan.files_to_delete.iter().any(|p| p.contains("vanilla")));
        assert!(!plan.files_to_delete.iter().any(|p| p.contains("OtherPlugin")));
        assert!(!plan.files_to_delete.iter().any(|p| p.contains("vcruntime")));
        assert!(!plan.files_to_delete.iter().any(|p| p.contains("msvcp")));
        assert!(!plan.files_to_delete.iter().any(|p| p.contains("bink2w64")));
        assert!(!plan.files_to_delete.iter().any(|p| p.contains("MilanHost")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rollback_restores_replaced_files_and_removes_new_files() {
        let root = std::env::temp_dir().join(format!("ferrum-rollback-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
        let stage = root.join("stage");
        let backup = stage.join("backups/original.bak");
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        let replaced = root.join("replaced.bin");
        let created = root.join("created.bin");
        fs::write(&replaced, b"new contents").unwrap();
        fs::write(&created, b"new file").unwrap();
        fs::write(&backup, b"original contents").unwrap();

        rollback(&stage, &[
            (replaced.clone(), Some(backup)),
            (created.clone(), None),
        ]).unwrap();

        assert_eq!(fs::read(&replaced).unwrap(), b"original contents");
        assert!(!created.exists());
        assert!(!stage.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rollback_retains_recovery_files_when_restore_fails() {
        let root = std::env::temp_dir().join(format!("ferrum-rollback-failure-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
        let stage = root.join("stage");
        fs::create_dir_all(&stage).unwrap();
        let target = root.join("target.bin");
        fs::write(&target, b"new contents").unwrap();
        let missing_backup = stage.join("missing.bak");

        let error = rollback(&stage, &[(target, Some(missing_backup))]).unwrap_err();

        assert!(error.contains("rollback could not fully restore"));
        assert!(stage.exists(), "recovery staging directory must be retained");
        fs::remove_dir_all(root).unwrap();
    }


    #[test]
    fn extracts_simple_moddesc_file_references() {
        let root = std::env::temp_dir().join(format!("ferrum-moddesc-refs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Referenced")).unwrap();
        fs::write(root.join("Referenced/foo.bin"), b"other").unwrap();
        fs::write(root.join("ModDesc.ini"), "[ModInfo]\nmodname=Test\nmodver=1.0\nupdatecode=42\n[BASEGAME]\nmoddir=Referenced\nnewfiles=foo.bin\nreplacefiles=BioGame/test.bin\n").unwrap();
        fs::write(root.join("Unused-duplicate.bin"), b"abc").unwrap();
        let metadata = read_classic_mod_metadata(&root).unwrap();
        let references = metadata.referenced_files.unwrap();
        assert!(references.iter().any(|path| path == "Referenced/foo.bin"));
        assert!(references.iter().any(|path| path.eq_ignore_ascii_case("moddesc.ini")));
        assert_eq!(metadata.update_code, Some(42));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn updater_does_not_reuse_unreferenced_local_files_for_valid_moddesc() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-reference-inventory-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Referenced")).unwrap();
        fs::write(root.join("Referenced/foo.bin"), b"other").unwrap();
        fs::write(root.join("Unused-duplicate.bin"), b"abc").unwrap();
        fs::write(root.join("ModDesc.ini"), "[ModInfo]\nmodname=Test\nmodver=1.0\nupdatecode=42\n[BASEGAME]\nmoddir=Referenced\nnewfiles=foo.bin\nreplacefiles=BioGame/test.bin\n").unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();
        let plan = build_plan(&root, "1.0.0", &manifest, false).unwrap();
        assert_eq!(plan.files[0].state, "download");
        assert_eq!(plan.files[0].local_source, None);
        assert!(plan.files_to_delete.iter().any(|path| path == "Unused-duplicate.bin"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_classic_update_code_from_selected_source_moddesc() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-source-moddesc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("ModDesc.ini");
        fs::write(&path, "[ModInfo]\nModName=Legendary Edition Multiplayer\nModVer=1.1\n[Updates]\nUpdateCode=42001\n").unwrap();
        assert_eq!(read_classic_update_code_from_moddesc(&path).unwrap(), 42001);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn source_moddesc_reader_does_not_treat_nexus_update_id_as_classic_code() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-nexus-code-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("ModDesc.ini");
        fs::write(&path, "[ModInfo]\nModName=Legendary Edition Multiplayer\n[MetaCMM]\nNEXUSUPDATECODE=2009\n").unwrap();
        let error = read_classic_update_code_from_moddesc(&path).unwrap_err();
        assert!(error.contains("does not contain"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reads_classic_mod_version_and_update_code_from_moddesc() {
        let root = std::env::temp_dir().join(format!("ferrum-moddesc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("ModDesc.ini"), "[ModManager]\nmodname=Legendary Edition Multiplayer\nmodver=1.2.3\nupdatecode=42001\n").unwrap();
        let metadata = read_classic_mod_metadata(&root).unwrap();
        assert_eq!(metadata.mod_name.as_deref(), Some("Legendary Edition Multiplayer"));
        assert_eq!(metadata.mod_version.as_deref(), Some("1.2.3"));
        assert_eq!(metadata.update_code, Some(42001));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_lmp_version_but_does_not_mistake_nexus_id_for_classic_update_code() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-metacmm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let metadata_dir = root.join("BioGame/DLC/DLC_MOD_ProjectMilan");
        fs::create_dir_all(&metadata_dir).unwrap();
        fs::write(metadata_dir.join("_metacmm.txt"),
            "Legendary Edition Multiplayer\n1.0.36\n143\n\n[MDFEATURELEVEL]10\n[SOURCEMODDESC]LMP\\Legendary Edition Multiplayer\\moddesc.ini\n[NEXUSUPDATECODE]2009\n")
            .unwrap();
        let metadata = read_classic_mod_metadata(&root).unwrap();
        assert_eq!(metadata.mod_name.as_deref(), Some("Legendary Edition Multiplayer"));
        assert_eq!(metadata.mod_version.as_deref(), Some("1.0.36"));
        assert_eq!(metadata.update_code, None);
        assert!(metadata.referenced_files.is_none());
        assert!(metadata.moddesc_path.ends_with("moddesc.ini"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ferrum_install_metadata_round_trips_and_stays_out_of_mod_inventory() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-sidecar-{}", TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&root).unwrap();
        let metadata = FerrumLmpInstallMetadata {
            schema_version: 1,
            update_code: Some(42001),
            mod_name: Some("Legendary Edition Multiplayer".into()),
            mod_version: Some("1.1".into()),
            archive_sha256: Some("a".repeat(64)),
        };

        write_ferrum_lmp_install_metadata(&root, &metadata).unwrap();

        assert_eq!(read_ferrum_lmp_install_metadata(&root).unwrap(), Some(metadata));
        assert!(collect_local_files(&root).unwrap().is_empty(),
            "Ferrum's hidden metadata must not be inventoried or deleted by the classic mod updater");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parses_classic_xml_manifest_and_upstream_fields() {
        let manifest = parse_manifest(XML, 42).unwrap();
        assert_eq!(manifest.version, "1.2.0");
        assert_eq!(manifest.folder, "lmp");
        assert_eq!(manifest.files[0].path, "BioGame/test.bin");
        assert_eq!(manifest.files[0].md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(manifest.blacklisted_files, vec![
            "BioGame/old.bin",
            "Binaries/Win64/bink2w64.dll",
            "Binaries/Win64/bink2w64_original.dll",
            "Binaries/Win64/ASI/LMPMilanHost-v25.0.asi",
            "Binaries/Win64/ASI/OtherPlugin.asi",
            "Binaries/Win64/vcruntime140.dll",
            "Binaries/Win64/msvcp140.dll",
        ]);
    }

    #[test]
    fn rejects_wrong_update_code_and_unsafe_paths() {
        assert!(parse_manifest(XML, 41).is_err());
        let unsafe_xml = XML.replace("BioGame/test.bin", "../outside");
        assert!(parse_manifest(&unsafe_xml, 42).is_err());
    }

    #[test]
    fn payload_url_encodes_file_segments_without_losing_path_structure() {
        let manifest = parse_manifest(XML, 42).unwrap();
        let file = ServerFile {
            path: "Folder with spaces/file #1.bin".into(),
            md5: "900150983cd24fb0d6963f7d28e17f72".into(),
            compressed_md5: "d41d8cd98f00b204e9800998ecf8427e".into(),
            size: 3,
            compressed_size: 0,
            timestamp_ticks: 0,
        };
        let url = payload_url(&manifest, &file).unwrap();
        assert!(url.as_str().ends_with("/lmp/Folder%20with%20spaces/file%20%231.bin.lzma"));
    }

    #[test]
    fn decodes_upstream_lzma_alone_payload_header() {
        // LZMA-alone stream: five properties bytes, eight-byte size header,
        // then the compressed stream, matching the updater's .lzma payload.
        let payload = [
            0x5d, 0x00, 0x00, 0x80, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x30, 0x98, 0x88, 0xa4, 0x4a, 0x8e, 0x9f, 0xff, 0xf6, 0x63, 0x80, 0x00,
        ];
        assert_eq!(lzma_decompress_payload(&payload, 3).unwrap(), b"abc");
        assert!(lzma_decompress_payload(&payload, 2).is_err());
    }

    #[test]
    fn reuses_case_mismatched_file_and_normalizes_server_path_on_linux() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-case-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/Test.bin"), b"abc").unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();
        let plan = build_plan(&root, "1.0.0", &manifest, false).unwrap();
        assert_eq!(plan.files[0].state, "reuse_local");
        assert_eq!(plan.files[0].local_source.as_deref(), Some("BioGame/Test.bin"));
        assert!(plan.files_to_delete.iter().any(|path| path == "BioGame/Test.bin"));
        assert_eq!(plan.download_size, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn version_current_plan_still_reports_manifest_paths_for_core_tracking() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-current-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();

        let plan = build_plan(&root, "1.2.0", &manifest, false).unwrap();

        assert_eq!(plan.status, "up_to_date");
        assert!(plan.files.is_empty(), "the current-version fast path should skip file hashing");
        assert_eq!(plan.tracked_paths, vec!["BioGame/test.bin"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plan_fingerprint_binds_the_complete_server_manifest() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-manifest-fingerprint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let first_manifest = parse_manifest(XML, 42).unwrap();
        let changed_manifest_xml = XML.replace(r#"changelog="Update""#, r#"changelog="Updated""#);
        let changed_manifest = parse_manifest(&changed_manifest_xml, 42).unwrap();
        let first = build_plan(&root, "1.0.0", &first_manifest, false).unwrap().plan_id;
        let second = build_plan(&root, "1.0.0", &changed_manifest, false).unwrap().plan_id;
        assert_eq!(first.len(), 64, "approval fingerprints must be SHA-256");
        assert_ne!(first, second, "approval must not carry over to a changed server manifest");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plan_fingerprint_changes_when_unmanaged_file_content_changes() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-fingerprint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/old.bin"), b"first").unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();
        let first = build_plan(&root, "1.0.0", &manifest, false).unwrap().plan_id;
        fs::write(root.join("BioGame/old.bin"), b"second").unwrap();
        let second = build_plan(&root, "1.0.0", &manifest, false).unwrap().plan_id;
        assert_ne!(first, second);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn md5_matches_upstream_known_digest() {
        assert_eq!(md5_bytes(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn reuses_matching_local_content_without_deleting_unowned_paths() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-plan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("BioGame/old")).unwrap();
        fs::write(root.join("BioGame/old/renamed.bin"), b"abc").unwrap();
        let manifest = parse_manifest(XML, 42).unwrap();
        let plan = build_plan(&root, "1.0.0", &manifest, false).unwrap();
        assert_eq!(plan.status, "update_available");
        assert_eq!(plan.files[0].state, "reuse_local");
        assert_eq!(plan.download_size, 0);
        assert!(!plan.files_to_delete.iter().any(|p| p == "BioGame/old/renamed.bin"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn version_comparison_matches_dotnet_version_parsing() {
        assert_eq!(compare_versions("1.2", "1.1"), Some(std::cmp::Ordering::Greater));
        assert_eq!(compare_versions("1.2.0", "1.2"), Some(std::cmp::Ordering::Greater));
        assert_eq!(compare_versions("1.2.3.4", "1.2.3.3"), Some(std::cmp::Ordering::Greater));
        assert_eq!(compare_versions("1.2-beta", "1.2.0"), None);
        assert_eq!(compare_versions("1", "1.0"), None);
        assert_eq!(compare_versions("1.2.3.4.5", "1.2.3.4"), None);
        assert_eq!(compare_versions("2147483648.0", "1.0"), None);
    }

    #[test]
    fn rejects_non_dotnet_manifest_versions() {
        let invalid_xml = XML.replace(r#"version="1.2.0""#, r#"version="1.2-beta""#);
        assert!(parse_manifest(&invalid_xml, 42).is_err());
    }
}
