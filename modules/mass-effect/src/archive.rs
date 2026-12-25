//! Safe intake and inspection of manually downloaded LMP package archives.
//!
//! This deliberately does not write into the Steam game installation. It
//! validates the archive, identifies the LMP and launcher components, and
//! stores an immutable copy in Ferrum's module data directory. The actual
//! Milan base-game build is a separate, explicitly planned operation.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use sevenz_rust2::{ArchiveReader, Password};
use zip::ZipArchive;

static TEMP_ID: AtomicU64 = AtomicU64::new(1);
const MAX_MODDESC_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageComponent {
    pub kind: String,
    pub name: String,
    pub version: Option<String>,
    pub descriptor_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageInspection {
    pub status: String,
    pub source_path: String,
    pub format: String,
    pub archive_size: u64,
    pub entry_count: usize,
    pub uncompressed_size: u64,
    pub components: Vec<PackageComponent>,
    pub launcher_mod_found: bool,
    pub milan_delta_manifest_found: bool,
    pub slash_manifest_found: bool,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageImport {
    #[serde(flatten)]
    pub inspection: PackageInspection,
    pub sha256: String,
    pub stored_path: String,
    pub deduplicated: bool,
}

#[derive(Debug, Clone)]
struct EntryInfo {
    path: String,
    archive_name: String,
    size: u64,
    is_directory: bool,
    is_symlink: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    SevenZip,
    Zip,
}

impl ArchiveFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::SevenZip => "7z",
            Self::Zip => "zip",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::SevenZip => "7z",
            Self::Zip => "zip",
        }
    }
}

fn reject_symlink_components(path: &Path) -> Result<(), String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().map_err(|e| format!("cannot determine current directory: {e}"))?.join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component);
        let metadata = fs::symlink_metadata(&current)
            .map_err(|e| format!("cannot inspect {}: {e}", current.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("symbolic links are not accepted: {}", current.display()));
        }
    }
    Ok(())
}

fn checked_source(path: &Path) -> Result<(PathBuf, u64), String> {
    reject_symlink_components(path)?;
    let canonical = path.canonicalize().map_err(|e| format!("cannot resolve selected archive: {e}"))?;
    let metadata = fs::symlink_metadata(&canonical).map_err(|e| format!("cannot inspect selected archive: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("selected LMP package must be a regular file, not a directory or symbolic link".into());
    }
    if metadata.len() < 8 {
        return Err("selected file is too small to be a supported LMP archive".into());
    }
    Ok((canonical, metadata.len()))
}

fn detect_signature(signature: &[u8]) -> Result<ArchiveFormat, String> {
    if signature.len() >= 6 && &signature[..6] == b"7z\xBC\xAF\x27\x1C" {
        return Ok(ArchiveFormat::SevenZip);
    }
    if signature.len() >= 4 && &signature[..2] == b"PK"
        && (&signature[..4] == b"PK\x03\x04" || &signature[..4] == b"PK\x05\x06" || &signature[..4] == b"PK\x07\x08") {
        return Ok(ArchiveFormat::Zip);
    }
    Err("unsupported archive signature".into())
}

fn detect_format(path: &Path) -> Result<ArchiveFormat, String> {
    let mut file = File::open(path).map_err(|e| format!("cannot open archive: {e}"))?;
    let mut signature = [0u8; 8];
    let count = file.read(&mut signature).map_err(|e| format!("cannot read archive header: {e}"))?;
    detect_signature(&signature[..count]).map_err(|_| "unsupported archive format. The current LMP importer accepts genuine 7z and ZIP archives; file extensions alone are not trusted.".to_owned())
}

fn validate_entry_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("archive contains an empty or NUL-containing entry path".into());
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.starts_with('/')
        || trimmed.split('/').any(|part| part.is_empty() || part == "." || part == ".." || part.contains(':'))
    {
        return Err(format!("archive contains an unsafe entry path: {raw}"));
    }
    let normalized = trimmed.to_owned();
    let path = Path::new(&normalized);
    if path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err(format!("archive contains a non-relative entry path: {raw}"));
    }
    Ok(normalized)
}

fn parse_descriptor(text: &str, descriptor_path: &str) -> PackageComponent {
    let mut section = String::new();
    let mut name = None;
    let mut version = None;
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue; };
        if section != "modinfo" { continue; }
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim().to_ascii_lowercase().as_str() {
            "modname" => name = Some(value),
            "modver" | "modversion" => version = Some(value),
            _ => {}
        }
    }
    let name = name.filter(|value| !value.is_empty())
        .unwrap_or_else(|| Path::new(descriptor_path).parent()
            .and_then(Path::file_name).map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Unnamed mod".into()));
    let lower = name.to_ascii_lowercase();
    let kind = if lower.contains("launcher") {
        "launcher_mod"
    } else if lower.contains("legendary edition multiplayer") || lower.contains("project milan") || lower.contains("milan") {
        "lmp"
    } else {
        "other"
    };
    PackageComponent { kind: kind.into(), name, version, descriptor_path: descriptor_path.into() }
}

fn validate_7z_attributes(attributes: u32, is_directory: bool, name: &str) -> Result<bool, String> {
    // 7-Zip stores Unix mode in the high 16 bits and marks it with bit 15.
    // Windows reparse points are rejected as well; they can represent links.
    if attributes & 0x0000_0400 != 0 {
        return Err(format!("7z archive contains a reparse-point entry: {name}"));
    }
    if attributes & 0x0000_8000 != 0 {
        let unix_mode = attributes >> 16;
        let file_type = unix_mode & 0o170000;
        if file_type == 0o120000 {
            return Err(format!("7z archive contains a symbolic link: {name}"));
        }
        if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
            return Err(format!("7z archive contains an unsupported special file: {name}"));
        }
        if is_directory && file_type == 0o100000 {
            return Err(format!("7z archive has inconsistent directory attributes: {name}"));
        }
    }
    Ok(false)
}

fn scan_entries(path: &Path, format: ArchiveFormat) -> Result<(Vec<EntryInfo>, Vec<PackageComponent>, bool, bool), String> {
    let mut entries = Vec::new();
    let mut seen_paths = BTreeSet::new();
    let mut components = Vec::new();
    let mut milan_delta = false;
    let mut slash_manifest = false;

    match format {
        ArchiveFormat::SevenZip => {
            let mut archive = ArchiveReader::open(path, Password::empty())
                .map_err(|e| format!("cannot open 7z archive: {e}"))?;
            for entry in &archive.archive().files {
                let safe = validate_entry_path(entry.name())?;
                if !seen_paths.insert(safe.to_ascii_lowercase()) {
                    return Err(format!("archive contains duplicate case-insensitive entry paths: {}", entry.name()));
                }
                if entry.is_anti_item() {
                    return Err(format!("archive contains an unsupported anti-item entry: {}", entry.name()));
                }
                let is_symlink = validate_7z_attributes(entry.windows_attributes(), entry.is_directory(), entry.name())?;
                entries.push(EntryInfo {
                    path: safe.clone(),
                    archive_name: entry.name().to_owned(),
                    size: entry.size(),
                    is_directory: entry.is_directory(),
                    is_symlink,
                });
                let lower = safe.to_ascii_lowercase();
                if lower.ends_with("milandelta/manifest.json") { milan_delta = true; }
                if lower.ends_with("milandelta/slash/slash.json") || lower.ends_with("milandelta/slash.json") { slash_manifest = true; }
            }
            let descriptors: Vec<(String, String)> = entries.iter()
                .filter(|entry| !entry.is_directory && Path::new(&entry.path).file_name()
                    .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("moddesc.ini")))
                .filter(|entry| entry.size <= MAX_MODDESC_BYTES)
                .map(|entry| (entry.path.clone(), entry.archive_name.clone())).collect();
            for (descriptor, archive_name) in descriptors {
                let bytes = archive.read_file(&archive_name)
                    .map_err(|e| format!("cannot read {} from archive: {e}", descriptor))?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{} is not valid UTF-8 text", descriptor))?;
                components.push(parse_descriptor(&text, &descriptor));
            }
        }
        ArchiveFormat::Zip => {
            let file = File::open(path).map_err(|e| format!("cannot open ZIP archive: {e}"))?;
            let mut archive = ZipArchive::new(file).map_err(|e| format!("cannot read ZIP central directory: {e}"))?;
            for index in 0..archive.len() {
                let entry = archive.by_index(index).map_err(|e| format!("cannot read ZIP entry {index}: {e}"))?;
                let safe = validate_entry_path(entry.name())?;
                if !seen_paths.insert(safe.to_ascii_lowercase()) {
                    return Err(format!("archive contains duplicate case-insensitive entry paths: {}", entry.name()));
                }
                let is_symlink = entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000);
                if is_symlink { return Err(format!("archive contains a symbolic link: {}", entry.name())); }
                let is_directory = entry.is_dir();
                let size = entry.size();
                let lower = safe.to_ascii_lowercase();
                if lower.ends_with("milandelta/manifest.json") { milan_delta = true; }
                if lower.ends_with("milandelta/slash/slash.json") || lower.ends_with("milandelta/slash.json") { slash_manifest = true; }
                entries.push(EntryInfo { path: safe, archive_name: entry.name().to_owned(), size, is_directory, is_symlink });
            }
            let descriptors: Vec<(String, String)> = entries.iter()
                .filter(|entry| !entry.is_directory && Path::new(&entry.path).file_name()
                    .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("moddesc.ini")))
                .filter(|entry| entry.size <= MAX_MODDESC_BYTES)
                .map(|entry| (entry.path.clone(), entry.archive_name.clone())).collect();
            for (descriptor, archive_name) in descriptors {
                let mut entry = archive.by_name(&archive_name)
                    .map_err(|e| format!("cannot read {} from ZIP archive: {e}", descriptor))?;
                let mut bytes = Vec::with_capacity(entry.size() as usize);
                entry.take(MAX_MODDESC_BYTES + 1).read_to_end(&mut bytes)
                    .map_err(|e| format!("cannot extract {}: {e}", descriptor))?;
                if bytes.len() as u64 > MAX_MODDESC_BYTES {
                    return Err(format!("{} exceeds the 2 MiB descriptor limit", descriptor));
                }
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{} is not valid UTF-8 text", descriptor))?;
                components.push(parse_descriptor(&text, &descriptor));
            }
        }
    }

    if components.is_empty() {
        return Err("archive does not contain a readable ModDesc.ini; this is not a recognized ME3Tweaks mod package".into());
    }
    if !components.iter().any(|component| component.kind == "lmp") {
        return Err(format!(
            "archive contains {} mod descriptor(s), but none identifies Legendary Edition Multiplayer / Project Milan",
            components.len()
        ));
    }
    Ok((entries, components, milan_delta, slash_manifest))
}

const MAX_MILAN_DELTA_ENTRIES: usize = 100_000;
const MAX_MILAN_DELTA_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_MILAN_DELTA_TOTAL_BYTES: u64 = 16 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MilanDeltaAssets {
    /// Root containing manifest.json and all MilanDelta payload subdirectories.
    pub root: PathBuf,
    pub manifest_path: PathBuf,
    pub slash_manifest_path: PathBuf,
    pub file_count: usize,
    pub total_uncompressed_bytes: u64,
}

/// Safely extract only the MilanDelta subtree from an imported LMP package.
/// The rest of the package is left untouched; the ModInstaller payload is
/// consumed separately by install_project_milan_mod_with_slash_callback.
pub fn extract_milan_delta_assets(
    archive_path: &Path,
    destination_root: &Path,
) -> Result<MilanDeltaAssets, String> {
    let format = detect_format(archive_path)?;
    let (entries, _, has_delta_manifest, has_slash_manifest) = scan_entries(archive_path, format)?;
    if !has_delta_manifest || !has_slash_manifest {
        return Err("LMP package is missing its MilanDelta or slash manifest".into());
    }

    let manifest_entries: Vec<&EntryInfo> = entries.iter().filter(|entry| {
        !entry.is_directory && entry.path.to_ascii_lowercase().ends_with("milandelta/manifest.json")
    }).collect();
    if manifest_entries.len() != 1 {
        return Err(format!("expected exactly one MilanDelta/manifest.json, found {}", manifest_entries.len()));
    }
    let manifest_entry = manifest_entries[0];
    let lower_manifest = manifest_entry.path.to_ascii_lowercase();
    let marker = "milandelta/manifest.json";
    let marker_start = lower_manifest.rfind(marker)
        .ok_or("cannot determine MilanDelta archive prefix")?;
    if marker_start > 0 && !lower_manifest[..marker_start].ends_with('/') {
        return Err("MilanDelta manifest path has no directory boundary".into());
    }
    let prefix_end = marker_start + "milandelta/".len();
    let prefix = manifest_entry.path[..prefix_end].to_owned();
    let prefix_lower = prefix.to_ascii_lowercase();

    let slash_entries: Vec<&EntryInfo> = entries.iter().filter(|entry| {
        if entry.is_directory { return false; }
        let lower = entry.path.to_ascii_lowercase();
        lower == format!("{prefix_lower}slash/slash.json")
            || lower == format!("{prefix_lower}slash.json")
    }).collect();
    if slash_entries.len() != 1 {
        return Err(format!("expected exactly one slash manifest in MilanDelta, found {}", slash_entries.len()));
    }
    let slash_entry = slash_entries[0];

    let selected: Vec<&EntryInfo> = entries.iter()
        .filter(|entry| entry.path.to_ascii_lowercase().starts_with(&prefix_lower))
        .filter(|entry| entry.path.len() > prefix.len())
        .collect();
    let file_count = selected.iter().filter(|entry| !entry.is_directory).count();
    if file_count > MAX_MILAN_DELTA_ENTRIES {
        return Err(format!("MilanDelta contains too many files: {file_count}"));
    }
    let mut total_bytes = 0u64;
    for entry in selected.iter().filter(|entry| !entry.is_directory) {
        if entry.is_symlink {
            return Err(format!("MilanDelta contains a symbolic link: {}", entry.path));
        }
        if entry.size > MAX_MILAN_DELTA_FILE_BYTES {
            return Err(format!("MilanDelta file exceeds the extraction limit: {}", entry.path));
        }
        total_bytes = total_bytes.checked_add(entry.size)
            .ok_or("MilanDelta total uncompressed size overflow")?;
        if total_bytes > MAX_MILAN_DELTA_TOTAL_BYTES {
            return Err("MilanDelta subtree exceeds the total extraction size limit".into());
        }
    }

    // The destination must be new. This prevents extraction into an existing
    // game directory or mixing payloads from different package versions.
    match fs::symlink_metadata(destination_root) {
        Ok(_) => return Err(format!("MilanDelta extraction destination already exists: {}", destination_root.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect MilanDelta extraction destination: {error}")),
    }
    ensure_real_directory_tree(destination_root.parent().ok_or("MilanDelta destination has no parent")?)?;
    fs::create_dir(destination_root)
        .map_err(|e| format!("cannot create MilanDelta extraction destination: {e}"))?;
    let root = destination_root.canonicalize()
        .map_err(|e| format!("cannot resolve MilanDelta extraction destination: {e}"))?;

    let extraction = match format {
        ArchiveFormat::SevenZip => extract_milan_delta_7z(archive_path, &root, &prefix_lower, &selected),
        ArchiveFormat::Zip => extract_milan_delta_zip(archive_path, &root, &prefix_lower, &selected),
    };
    if let Err(error) = extraction {
        let _ = fs::remove_dir_all(&root);
        return Err(error);
    }

    let manifest_relative = manifest_entry.path[prefix.len()..].to_owned();
    let slash_relative = slash_entry.path[prefix.len()..].to_owned();
    let manifest_path = root.join(validate_entry_path(&manifest_relative)?);
    let slash_manifest_path = root.join(validate_entry_path(&slash_relative)?);
    for (label, path) in [("MilanDelta manifest", &manifest_path), ("slash manifest", &slash_manifest_path)] {
        let metadata = fs::symlink_metadata(path)
            .map_err(|e| format!("extracted {label} is missing: {e}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            let _ = fs::remove_dir_all(&root);
            return Err(format!("extracted {label} is not a regular file"));
        }
    }

    Ok(MilanDeltaAssets {
        root,
        manifest_path,
        slash_manifest_path,
        file_count,
        total_uncompressed_bytes: total_bytes,
    })
}

fn ensure_real_directory_tree(path: &Path) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!("MilanDelta extraction path traverses a symlink or non-directory: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|e| format!("cannot create MilanDelta extraction directory {}: {e}", current.display()))?;
            }
            Err(error) => return Err(format!("cannot inspect MilanDelta extraction directory {}: {error}", current.display())),
        }
    }
    Ok(())
}

fn ensure_milan_delta_directory(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let safe = validate_entry_path(relative)?;
    let mut current = root.to_path_buf();
    for component in Path::new(&safe).components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!("MilanDelta directory traverses a symlink or non-directory: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|e| format!("cannot create MilanDelta directory {}: {e}", current.display()))?;
            }
            Err(error) => return Err(format!("cannot inspect MilanDelta directory {}: {error}", current.display())),
        }
    }
    Ok(current)
}

fn prepare_milan_delta_file(root: &Path, relative: &str) -> Result<(PathBuf, PathBuf, File), String> {
    let safe = validate_entry_path(relative)?;
    let relative_path = Path::new(&safe);
    let parent_relative = relative_path.parent().unwrap_or_else(|| Path::new(""));
    let parent = if parent_relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        ensure_milan_delta_directory(root, &parent_relative.to_string_lossy())?
    };
    let filename = relative_path.file_name().ok_or("MilanDelta file has no filename")?;
    let destination = parent.join(filename);
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(format!("duplicate extracted MilanDelta destination: {}", destination.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect MilanDelta destination: {error}")),
    }
    let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".{}.ferrum-{id}.tmp", filename.to_string_lossy()));
    let file = OpenOptions::new().write(true).create_new(true).open(&temp)
        .map_err(|e| format!("cannot create temporary MilanDelta file {}: {e}", temp.display()))?;
    Ok((destination, temp, file))
}

fn finish_milan_delta_file(
    destination: &Path,
    temp: &Path,
    mut file: File,
    written: u64,
    expected_size: u64,
) -> Result<(), String> {
    if written != expected_size {
        let _ = fs::remove_file(temp);
        return Err(format!("MilanDelta extraction size mismatch for {}: expected {expected_size}, got {written}", destination.display()));
    }
    if let Err(error) = file.sync_all() {
        let _ = fs::remove_file(temp);
        return Err(format!("cannot sync extracted MilanDelta file: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(temp, destination) {
        let _ = fs::remove_file(temp);
        return Err(format!("cannot publish extracted MilanDelta file: {error}"));
    }
    Ok(())
}

fn extract_milan_delta_7z(
    archive_path: &Path,
    root: &Path,
    prefix_lower: &str,
    selected: &[&EntryInfo],
) -> Result<(), String> {
    let mut archive = ArchiveReader::open(archive_path, Password::empty())
        .map_err(|e| format!("cannot reopen 7z LMP package for MilanDelta extraction: {e}"))?;
    let selected_names: BTreeSet<String> = selected.iter().map(|entry| entry.archive_name.clone()).collect();
    archive.for_each_entries(|entry, reader| {
        let safe = validate_entry_path(entry.name())
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
        if !safe.to_ascii_lowercase().starts_with(prefix_lower)
            || !selected_names.contains(entry.name())
        {
            return Ok(true);
        }
        let is_directory = entry.is_directory();
        validate_7z_attributes(entry.windows_attributes(), is_directory, entry.name())
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
        let relative = safe[prefix_lower.len()..].to_owned();
        if relative.is_empty() { return Ok(true); }
        if is_directory {
            ensure_milan_delta_directory(root, &relative)
                .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
            return Ok(true);
        }
        let size = entry.size();
        let (destination, temp, mut output) = prepare_milan_delta_file(root, &relative)
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
        let mut limited = reader.take(size.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut output)
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error.to_string())))?;
        finish_milan_delta_file(&destination, &temp, output, written, size)
            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
        Ok(true)
    }).map_err(|e| format!("cannot extract MilanDelta subtree from 7z archive: {e}"))?;
    Ok(())
}

fn extract_milan_delta_zip(
    archive_path: &Path,
    root: &Path,
    prefix_lower: &str,
    selected: &[&EntryInfo],
) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|e| format!("cannot reopen ZIP LMP package for MilanDelta extraction: {e}"))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("cannot read ZIP archive for MilanDelta extraction: {e}"))?;
    let selected_names: BTreeSet<String> = selected.iter().map(|entry| entry.archive_name.clone()).collect();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)
            .map_err(|e| format!("cannot read ZIP entry {index} during MilanDelta extraction: {e}"))?;
        let safe = validate_entry_path(entry.name())?;
        if !safe.to_ascii_lowercase().starts_with(prefix_lower)
            || !selected_names.contains(entry.name())
        {
            continue;
        }
        if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err(format!("ZIP MilanDelta subtree contains a symbolic link: {}", entry.name()));
        }
        let relative = safe[prefix_lower.len()..].to_owned();
        if relative.is_empty() { continue; }
        if entry.is_dir() {
            ensure_milan_delta_directory(root, &relative)?;
            continue;
        }
        let size = entry.size();
        let entry_name = entry.name().to_owned();
        let (destination, temp, mut output) = prepare_milan_delta_file(root, &relative)?;
        let mut limited = entry.take(size.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut output)
            .map_err(|e| format!("cannot extract {entry_name} from ZIP: {e}"))?;
        finish_milan_delta_file(&destination, &temp, output, written, size)?;
    }
    Ok(())
}

fn build_inspection(path: &Path) -> Result<(PackageInspection, ArchiveFormat), String> {
    let (canonical, size) = checked_source(path)?;
    let format = detect_format(&canonical)?;
    let (entries, components, milan_delta, slash_manifest) = scan_entries(&canonical, format)?;
    let launcher_mod_found = components.iter().any(|component| component.kind == "launcher_mod");
    let uncompressed_size = entries.iter().filter(|entry| !entry.is_directory && !entry.is_symlink)
        .fold(0u64, |sum, entry| sum.saturating_add(entry.size));
    let status = if milan_delta && slash_manifest && launcher_mod_found {
        "recognized_complete_package"
    } else {
        "recognized_package_needs_review"
    };
    let explanation = if status == "recognized_complete_package" {
        "The combined Project Milan package contains the LMP game ModDesc, the companion LELAUNCHER ModDesc, MilanDelta and slash manifests. Ferrum can install the LMP game into the new LMP target, the launcher mod into Launcher/Content, and the MilanHost/Milan Launcher native components into their respective ASI targets. No game files have been changed yet.".into()
    } else {
        let mut missing = Vec::new();
        if !launcher_mod_found { missing.push("the companion Project Milan Launcher ModDesc"); }
        if !milan_delta { missing.push("MilanDelta/manifest.json"); }
        if !slash_manifest { missing.push("the MilanDelta slash manifest"); }
        format!("The LMP package is missing {}. The current one-step installer requires the combined package containing both mods and all Project Milan manifests. No game files were changed.", missing.join(", "))
    };
    Ok((PackageInspection {
        status: status.into(),
        source_path: canonical.display().to_string(),
        format: format.as_str().into(),
        archive_size: size,
        entry_count: entries.len(),
        uncompressed_size,
        components,
        launcher_mod_found,
        milan_delta_manifest_found: milan_delta,
        slash_manifest_found: slash_manifest,
        explanation,
    }, format))
}

pub fn inspect(path: &Path) -> Result<PackageInspection, String> {
    build_inspection(path).map(|(inspection, _)| inspection)
}

pub(crate) fn data_root() -> Result<PathBuf, String> {
    let base = if let Some(value) = env::var_os("XDG_DATA_HOME") {
        PathBuf::from(value)
    } else {
        env::var_os("HOME").map(PathBuf::from)
            .ok_or("HOME and XDG_DATA_HOME are both unavailable")?
            .join(".local/share")
    };
    if !base.is_absolute() { return Err("XDG data directory must be an absolute path".into()); }
    Ok(base.join("ferrum/mass-effect/imports"))
}

pub fn import(path: &Path) -> Result<PackageImport, String> {
    let (inspection, format) = build_inspection(path)?;
    let source = PathBuf::from(&inspection.source_path);
    let root = data_root()?;
    fs::create_dir_all(&root).map_err(|e| format!("cannot create Ferrum package library: {e}"))?;
    reject_symlink_components(&root)?;
    let temp_id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp_path = root.join(format!(".lmp-import-{}-{temp_id}.tmp", std::process::id()));
    let mut input = File::open(&source).map_err(|e| format!("cannot reopen source archive: {e}"))?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(&temp_path)
        .map_err(|e| format!("cannot create temporary archive import: {e}"))?;
    let mut hasher = Sha256::new();
    let mut copied = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    let copy_result = (|| -> Result<(), String> {
        loop {
            let count = input.read(&mut buffer).map_err(|e| format!("cannot read source archive: {e}"))?;
            if count == 0 { break; }
            output.write_all(&buffer[..count]).map_err(|e| format!("cannot write imported archive: {e}"))?;
            hasher.update(&buffer[..count]);
            copied = copied.saturating_add(count as u64);
        }
        output.sync_all().map_err(|e| format!("cannot flush imported archive: {e}"))?;
        Ok(())
    })();
    if let Err(error) = copy_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if copied != inspection.archive_size {
        let _ = fs::remove_file(&temp_path);
        return Err("source archive changed while it was being imported".into());
    }
    let sha256 = format!("{:x}", hasher.finalize());
    let (mut copied_inspection, copied_format) = match build_inspection(&temp_path) {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("copied archive failed re-inspection: {error}"));
        }
    };
    if copied_format != format
        || copied_inspection.components != inspection.components
        || copied_inspection.archive_size != inspection.archive_size {
        let _ = fs::remove_file(&temp_path);
        return Err("archive contents changed between inspection and import".into());
    }
    copied_inspection.source_path = source.display().to_string();
    let final_dir = root.join(&sha256);
    fs::create_dir_all(&final_dir).map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        format!("cannot create content-addressed package directory: {e}")
    })?;
    reject_symlink_components(&final_dir)?;
    let stored_path = final_dir.join(format!("lmp-package.{}", format.extension()));
    let existing_metadata = fs::symlink_metadata(&stored_path);
    let deduplicated = if existing_metadata.is_ok() {
        let metadata = existing_metadata.map_err(|e| format!("cannot inspect cached archive: {e}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            let _ = fs::remove_file(&temp_path);
            return Err("cached archive path is not a regular file".into());
        }
        let mut cached = File::open(&stored_path).map_err(|e| format!("cannot read cached archive: {e}"))?;
        let mut cached_hash = Sha256::new();
        let mut cache_buffer = vec![0u8; 1024 * 1024];
        loop {
            let count = cached.read(&mut cache_buffer).map_err(|e| format!("cannot verify cached archive: {e}"))?;
            if count == 0 { break; }
            cached_hash.update(&cache_buffer[..count]);
        }
        if format!("{:x}", cached_hash.finalize()) != sha256 {
            let _ = fs::remove_file(&temp_path);
            return Err("content-addressed archive cache entry failed its SHA-256 integrity check".into());
        }
        let _ = fs::remove_file(&temp_path);
        true
    } else {
        fs::rename(&temp_path, &stored_path).map_err(|e| {
            let _ = fs::remove_file(&temp_path);
            format!("cannot finalize imported package: {e}")
        })?;
        false
    };
    let imported = PackageImport {
        inspection: copied_inspection,
        sha256,
        stored_path: stored_path.display().to_string(),
        deduplicated,
    };
    write_import_metadata(&final_dir, &imported)?;
    Ok(imported)
}

fn write_import_metadata(directory: &Path, imported: &PackageImport) -> Result<(), String> {
    let metadata_path = directory.join("package.json");
    if metadata_path.exists() {
        let metadata = fs::symlink_metadata(&metadata_path)
            .map_err(|e| format!("cannot inspect imported package metadata: {e}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err("imported package metadata path is not a regular file".into());
        }
    }
    let temp_id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp_path = directory.join(format!(".package-{}-{temp_id}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(imported)
        .map_err(|e| format!("cannot serialize imported package metadata: {e}"))?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp_path)
        .map_err(|e| format!("cannot create package metadata staging file: {e}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("cannot persist package metadata: {error}"));
    }
    fs::rename(&temp_path, &metadata_path).map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        format!("cannot finalize package metadata: {e}")
    })
}

/// Lists previously imported archives from Ferrum's private module library.
/// Cached files are checked for path, type and size consistency; their full
/// SHA-256 is rechecked when the installer consumes them.
pub fn list_imports() -> Result<Vec<PackageImport>, String> {
    let root = data_root()?;
    if !root.exists() { return Ok(Vec::new()); }
    reject_symlink_components(&root)?;
    let mut imports = Vec::new();
    let directories = fs::read_dir(&root).map_err(|e| format!("cannot list imported packages: {e}"))?;
    for entry in directories.flatten() {
        let directory = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() != 64 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) { continue; }
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            _ => continue,
        }
        let metadata_path = directory.join("package.json");
        let metadata = match fs::symlink_metadata(&metadata_path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            _ => continue,
        };
        if metadata.len() > 4 * 1024 * 1024 { continue; }
        let Ok(bytes) = fs::read(&metadata_path) else { continue; };
        let Ok(imported) = serde_json::from_slice::<PackageImport>(&bytes) else { continue; };
        if !imported.sha256.eq_ignore_ascii_case(&name)
            || !matches!(imported.inspection.format.as_str(), "7z" | "zip") {
            continue;
        }
        let expected_path = directory.join(format!("lmp-package.{}", imported.inspection.format));
        if Path::new(&imported.stored_path) != expected_path.as_path() { continue; }
        let archive_metadata = match fs::symlink_metadata(&expected_path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            _ => continue,
        };
        if archive_metadata.len() != imported.inspection.archive_size { continue; }
        imports.push(imported);
    }
    imports.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    Ok(imports)
}

/// Result of installing the Project Milan custom-DLC component into an
/// unpublished LMP staging tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectMilanInstallResult {
    pub mod_name: String,
    pub mod_version: Option<String>,
    pub installed_file_count: usize,
    pub splash_installed: bool,
    pub mod_outputs: Vec<String>,
}

/// Result of installing the companion Project Milan launcher mod into the
/// existing Legendary Edition Launcher/Content directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectMilanLauncherInstallResult {
    pub mod_name: String,
    pub mod_version: Option<String>,
    pub installed_file_count: usize,
    pub installed_files: Vec<String>,
    pub retained_backup: Option<String>,
}

fn checked_install_destination(root: &Path, relative: &str) -> Result<PathBuf, String> {
    reject_symlink_components(root)?;
    let relative = crate::installer::validate_manifest_path(relative)?;
    let root_meta = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect LMP staging root: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("LMP staging root must be an existing real directory".into());
    }
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let last = index + 1 == components.len();
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("ModInstaller output traverses a symbolic link: {}", current.display()));
            }
            Ok(metadata) if !last && !metadata.is_dir() => {
                return Err(format!("ModInstaller output parent is not a directory: {}", current.display()));
            }
            Ok(metadata) if last && !metadata.is_file() => {
                return Err(format!("ModInstaller output is not a regular file: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if !last && error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|e| format!("cannot create ModInstaller output directory {}: {e}", current.display()))?;
            }
            Err(error) if last && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect ModInstaller output {}: {error}", current.display())),
        }
    }
    Ok(current)
}

fn write_mod_output_from_reader<R: Read + ?Sized>(
    staging_root: &Path,
    relative: &str,
    reader: &mut R,
    expected_size: u64,
    mut post_file_installed: Option<&mut dyn FnMut(&str, &Path) -> Result<(), String>>,
) -> Result<(), String> {
    let destination = checked_install_destination(staging_root, relative)?;
    let parent = destination.parent().ok_or("ModInstaller output has no parent directory")?;
    let mut temporary = None;
    for _ in 0..128 {
        let sequence = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".ferrum-modinstall-{}-{sequence}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut file) => {
                let mut limited = reader.take(expected_size.saturating_add(1));
                let copied = match std::io::copy(&mut limited, &mut file) {
                    Ok(size) => size,
                    Err(error) => {
                        let _ = fs::remove_file(&candidate);
                        return Err(format!("cannot stream ModInstaller output {relative}: {error}"));
                    }
                };
                if copied != expected_size {
                    let _ = fs::remove_file(&candidate);
                    return Err(format!(
                        "ModInstaller output {relative} has {} bytes; archive metadata expected {}",
                        copied, expected_size
                    ));
                }
                if let Err(error) = file.sync_all() {
                    let _ = fs::remove_file(&candidate);
                    return Err(format!("cannot flush ModInstaller output {relative}: {error}"));
                }
                temporary = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("cannot create ModInstaller output staging file: {error}")),
        }
    }
    let temporary = temporary.ok_or("cannot allocate a unique ModInstaller output staging file")?;
    if let Err(error) = fs::rename(&temporary, &destination) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot publish ModInstaller output {relative}: {error}"));
    }
    if let Some(callback) = post_file_installed.as_mut() {
        callback(relative, &destination)?;
    }
    Ok(())
}

fn build_archive_mod_plan(
    archive_path: &Path,
    format: ArchiveFormat,
    entries: &[EntryInfo],
    components: &[PackageComponent],
    has_delta: bool,
    has_slash: bool,
) -> Result<crate::mod_installer::ModInstallPlan, String> {
    if !has_delta || !has_slash {
        return Err("Project Milan archive is missing its MilanDelta or slash manifest".into());
    }
    let lmp_descriptors: Vec<_> = components.iter().filter(|component| component.kind == "lmp").collect();
    if lmp_descriptors.len() != 1 {
        return Err(format!("expected exactly one Project Milan ModDesc, found {}", lmp_descriptors.len()));
    }
    let descriptor_path = &lmp_descriptors[0].descriptor_path;
    let descriptor_entry = entries.iter().find(|entry| entry.path.eq_ignore_ascii_case(descriptor_path))
        .ok_or("Project Milan ModDesc entry is missing from the archive index")?;
    let descriptor_bytes = match format {
        ArchiveFormat::SevenZip => {
            let mut archive = ArchiveReader::open(archive_path, Password::empty())
                .map_err(|e| format!("cannot reopen Project Milan 7z archive: {e}"))?;
            archive.read_file(&descriptor_entry.archive_name)
                .map_err(|e| format!("cannot read Project Milan ModDesc: {e}"))?
        }
        ArchiveFormat::Zip => {
            let file = File::open(archive_path).map_err(|e| format!("cannot reopen Project Milan ZIP archive: {e}"))?;
            let mut archive = ZipArchive::new(file).map_err(|e| format!("cannot reopen ZIP central directory: {e}"))?;
            let mut entry = archive.by_name(&descriptor_entry.archive_name)
                .map_err(|e| format!("cannot read Project Milan ModDesc: {e}"))?;
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            entry.take(MAX_MODDESC_BYTES + 1).read_to_end(&mut bytes)
                .map_err(|e| format!("cannot extract Project Milan ModDesc: {e}"))?;
            if bytes.len() as u64 > MAX_MODDESC_BYTES {
                return Err("Project Milan ModDesc exceeds the 2 MiB safety limit".into());
            }
            bytes
        }
    };
    let descriptor_text = String::from_utf8(descriptor_bytes)
        .map_err(|_| "Project Milan ModDesc is not valid UTF-8".to_string())?;
    let archive_files: Vec<(String, u64)> = entries.iter()
        .filter(|entry| !entry.is_directory && !entry.is_symlink)
        .map(|entry| (entry.path.clone(), entry.size))
        .collect();
    crate::mod_installer::build_project_milan_install_plan(
        descriptor_path, &descriptor_text, &archive_files,
    )
}


fn collect_library_files(root: &Path) -> Result<BTreeMap<String, (String, PathBuf, u64)>, String> {
    fn walk(
        root: &Path,
        current: &Path,
        output: &mut BTreeMap<String, (String, PathBuf, u64)>,
        total: &mut u64,
    ) -> Result<(), String> {
        let mut entries = fs::read_dir(current)
            .map_err(|error| format!("cannot enumerate LMP source library {}: {error}", current.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read LMP source library entry: {error}"))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("cannot inspect LMP source library entry: {error}"))?;
            if metadata.file_type().is_symlink() {
                return Err(format!("LMP source library contains a symbolic link: {}", path.display()));
            }
            if metadata.is_dir() {
                walk(root, &path, output, total)?;
                continue;
            }
            if !metadata.is_file() {
                return Err(format!("LMP source library contains a special file: {}", path.display()));
            }
            let relative = path.strip_prefix(root)
                .map_err(|_| "LMP source library path escaped its root")?
                .to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
            validate_entry_path(&relative)?;
            let key = relative.to_ascii_lowercase();
            if output.contains_key(&key) {
                return Err(format!("LMP source library contains duplicate case-insensitive file paths: {relative}"));
            }
            *total = total.checked_add(metadata.len()).ok_or("LMP source library size overflow")?;
            if *total > MAX_MILAN_DELTA_TOTAL_BYTES {
                return Err("updated LMP source library exceeds the 16 GiB packaging limit".into());
            }
            output.insert(key, (relative, path, metadata.len()));
        }
        Ok(())
    }
    let root = root.canonicalize().map_err(|error| format!("cannot resolve updated LMP source library: {error}"))?;
    let metadata = fs::symlink_metadata(&root).map_err(|error| format!("cannot inspect updated LMP source library: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("updated LMP source library must be a real directory".into());
    }
    let mut files = BTreeMap::new();
    let mut total = 0u64;
    walk(&root, &root, &mut files, &mut total)?;
    Ok(files)
}

fn write_zip_entry_from_file(
    zip: &mut zip::ZipWriter<File>,
    archive_name: &str,
    source: &Path,
    expected_size: u64,
) -> Result<(), String> {
    use zip::write::SimpleFileOptions;
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(archive_name, options)
        .map_err(|error| format!("cannot add {archive_name} to rebuilt LMP package: {error}"))?;
    let mut input = File::open(source)
        .map_err(|error| format!("cannot open rebuilt LMP package source {}: {error}", source.display()))?;
    let mut limited = input.take(expected_size.saturating_add(1));
    let written = std::io::copy(&mut limited, zip)
        .map_err(|error| format!("cannot write {archive_name} into rebuilt LMP package: {error}"))?;
    if written != expected_size {
        return Err(format!("rebuilt source file {archive_name} changed size during packaging"));
    }
    Ok(())
}

fn write_zip_entry_from_reader<R: Read + ?Sized>(
    zip: &mut zip::ZipWriter<File>,
    archive_name: &str,
    reader: &mut R,
    expected_size: u64,
) -> Result<(), String> {
    use zip::write::SimpleFileOptions;
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(archive_name, options)
        .map_err(|error| format!("cannot add {archive_name} to rebuilt LMP package: {error}"))?;
    let mut limited = reader.take(expected_size.saturating_add(1));
    let written = std::io::copy(&mut limited, zip)
        .map_err(|error| format!("cannot copy {archive_name} into rebuilt LMP package: {error}"))?;
    if written != expected_size {
        return Err(format!("original package entry {archive_name} was truncated or changed during rebuild"));
    }
    Ok(())
}

/// Rebuilds a combined Project Milan package as a ZIP, replacing only the
/// original LMP Mod Manager library subtree with an already-verified Delta
/// result. The companion Launcher mod and all other original package assets
/// are copied unchanged, allowing the normal installer to redeploy the game.
pub fn repack_project_milan_with_updated_library(
    original_archive: &Path,
    updated_library_root: &Path,
    destination_zip: &Path,
) -> Result<PackageImport, String> {
    let (original_archive, _) = checked_source(original_archive)?;
    let format = detect_format(&original_archive)?;
    let (entries, components, _, _) = scan_entries(&original_archive, format)?;
    let descriptors: Vec<_> = components.iter().filter(|component| component.kind == "lmp").collect();
    if descriptors.len() != 1 {
        return Err(format!("expected exactly one LMP source component while rebuilding package, found {}", descriptors.len()));
    }
    let descriptor = &descriptors[0].descriptor_path;
    let prefix = Path::new(descriptor).parent()
        .map(|parent| {
            let value = parent.to_string_lossy().replace('\\', "/");
            if value.is_empty() { String::new() } else { format!("{value}/") }
        })
        .unwrap_or_default();
    let prefix_lower = prefix.to_ascii_lowercase();
    let mut library_files = collect_library_files(updated_library_root)?;
    if !library_files.contains_key("moddesc.ini") {
        return Err("updated LMP source library does not contain its root ModDesc.ini".into());
    }
    let destination_parent = destination_zip.parent().ok_or("rebuilt package destination has no parent directory")?;
    ensure_real_directory_tree(destination_parent)?;
    match fs::symlink_metadata(destination_zip) {
        Ok(_) => return Err(format!("rebuilt package destination already exists: {}", destination_zip.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect rebuilt package destination: {error}")),
    }
    let output = OpenOptions::new().write(true).create_new(true).open(destination_zip)
        .map_err(|error| format!("cannot create rebuilt LMP package ZIP: {error}"))?;
    let mut zip = zip::ZipWriter::new(output);
    let mut written_paths = HashSet::new();

    let rebuild_result = match format {
        ArchiveFormat::SevenZip => {
            let mut archive = ArchiveReader::open(&original_archive, Password::empty())
                .map_err(|error| format!("cannot reopen original Project Milan 7z package: {error}"))?;
            archive.for_each_entries(|entry, reader| {
                let raw = entry.name().to_owned();
                let safe = validate_entry_path(&raw)
                    .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
                if validate_7z_attributes(entry.windows_attributes(), entry.is_directory(), &raw)
                    .is_err() {
                    return Err(sevenz_rust2::Error::Other(std::borrow::Cow::Owned(
                        format!("unsafe original package entry: {raw}")
                    )));
                }
                if entry.is_directory() { return Ok(true); }
                let key = safe.to_ascii_lowercase();
                if !written_paths.insert(key.clone()) {
                    return Err(sevenz_rust2::Error::Other(std::borrow::Cow::Owned(
                        format!("original Project Milan package contains duplicate path: {safe}")
                    )));
                }
                if safe.to_ascii_lowercase().starts_with(&prefix_lower) {
                    let relative = &safe[prefix.len()..];
                    let relative_key = relative.to_ascii_lowercase();
                    if let Some((_, source, size)) = library_files.remove(&relative_key) {
                        write_zip_entry_from_file(&mut zip, &safe, &source, size)
                            .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
                    }
                    // If the LMP Delta removed this file, omit it from the new archive.
                } else {
                    write_zip_entry_from_reader(&mut zip, &safe, reader, entry.size())
                        .map_err(|error| sevenz_rust2::Error::Other(std::borrow::Cow::Owned(error)))?;
                }
                Ok(true)
            }).map_err(|error| format!("cannot copy original Project Milan package entries: {error}"))
        }
        ArchiveFormat::Zip => {
            let file = File::open(&original_archive)
                .map_err(|error| format!("cannot reopen original Project Milan ZIP package: {error}"))?;
            let mut archive = ZipArchive::new(file)
                .map_err(|error| format!("cannot read original Project Milan ZIP package: {error}"))?;
            let mut error_message = None;
            for index in 0..archive.len() {
                let mut entry = archive.by_index(index)
                    .map_err(|error| format!("cannot read original package entry {index}: {error}"))?;
                let raw = entry.name().to_owned();
                let safe = match validate_entry_path(&raw) {
                    Ok(value) => value,
                    Err(error) => { error_message = Some(error); break; }
                };
                if entry.is_dir() { continue; }
                if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
                    error_message = Some(format!("original package contains a symbolic link: {safe}"));
                    break;
                }
                let key = safe.to_ascii_lowercase();
                if !written_paths.insert(key.clone()) {
                    error_message = Some(format!("original Project Milan package contains duplicate path: {safe}"));
                    break;
                }
                if safe.to_ascii_lowercase().starts_with(&prefix_lower) {
                    let relative = &safe[prefix.len()..];
                    if let Some((_, source, size)) = library_files.remove(&relative.to_ascii_lowercase()) {
                        if let Err(error) = write_zip_entry_from_file(&mut zip, &safe, &source, size) {
                            error_message = Some(error);
                            break;
                        }
                    }
                } else {
                    let entry_size = entry.size();
                    if let Err(error) = write_zip_entry_from_reader(&mut zip, &safe, &mut entry, entry_size) {
                        error_message = Some(error);
                        break;
                    }
                }
            }
            match error_message {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
    };
    if let Err(error) = rebuild_result {
        drop(zip);
        let _ = fs::remove_file(destination_zip);
        return Err(error);
    }

    // Include files added by the Delta that were not present in the old package.
    for (_, (relative, source, size)) in library_files {
        let archive_name = if prefix.is_empty() { relative } else { format!("{prefix}{relative}") };
        if !written_paths.insert(archive_name.to_ascii_lowercase()) {
            drop(zip);
            let _ = fs::remove_file(destination_zip);
            return Err(format!("new LMP Delta file collides with an existing package path: {archive_name}"));
        }
        if let Err(error) = write_zip_entry_from_file(&mut zip, &archive_name, &source, size) {
            drop(zip);
            let _ = fs::remove_file(destination_zip);
            return Err(error);
        }
    }

    let output = zip.finish()
        .map_err(|error| format!("cannot finalize rebuilt LMP package ZIP: {error}"))?;
    output.sync_all().map_err(|error| format!("cannot flush rebuilt LMP package ZIP: {error}"))?;
    drop(output);

    match import(destination_zip) {
        Ok(imported) => Ok(imported),
        Err(error) => {
            let _ = fs::remove_file(destination_zip);
            Err(format!("rebuilt LMP package did not pass Ferrum's combined-package inspection: {error}"))
        }
    }
}


pub fn extract_project_milan_library(
    archive_path: &Path,
    destination_root: &Path,
) -> Result<PathBuf, String> {
    let (canonical, _) = checked_source(archive_path)?;
    let format = detect_format(&canonical)?;
    let (entries, components, _, _) = scan_entries(&canonical, format)?;
    let descriptors: Vec<_> = components.iter().filter(|component| component.kind == "lmp").collect();
    if descriptors.len() != 1 {
        return Err(format!("expected exactly one LMP ModDesc for source library extraction, found {}", descriptors.len()));
    }
    let descriptor = &descriptors[0].descriptor_path;
    let prefix = Path::new(descriptor).parent()
        .map(|parent| {
            let value = parent.to_string_lossy().replace('\\', "/");
            if value.is_empty() { String::new() } else { format!("{value}/") }
        })
        .unwrap_or_default();
    let prefix_lower = prefix.to_ascii_lowercase();
    let selected: Vec<&EntryInfo> = entries.iter()
        .filter(|entry| {
            let path = entry.path.to_ascii_lowercase();
            if prefix_lower.is_empty() { true } else { path.starts_with(&prefix_lower) }
        })
        .filter(|entry| entry.path.len() > prefix.len())
        .collect();
    let mut total = 0u64;
    let mut file_count = 0usize;
    for entry in selected.iter().filter(|entry| !entry.is_directory) {
        if entry.is_symlink { return Err(format!("LMP source library contains a symbolic link: {}", entry.path)); }
        if entry.size > MAX_MILAN_DELTA_FILE_BYTES {
            return Err(format!("LMP source library file exceeds extraction limit: {}", entry.path));
        }
        total = total.checked_add(entry.size).ok_or("LMP source library size overflow")?;
        file_count += 1;
        if total > MAX_MILAN_DELTA_TOTAL_BYTES || file_count > MAX_MILAN_DELTA_ENTRIES {
            return Err("LMP source library exceeds extraction size or file-count limits".into());
        }
    }
    if file_count == 0 { return Err("LMP source library subtree contains no files".into()); }
    match fs::symlink_metadata(destination_root) {
        Ok(_) => return Err(format!("LMP source library destination already exists: {}", destination_root.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect LMP source library destination: {error}")),
    }
    ensure_real_directory_tree(destination_root.parent().ok_or("LMP source library destination has no parent")?)?;
    fs::create_dir(destination_root).map_err(|error| format!("cannot create LMP source library directory: {error}"))?;
    let root = destination_root.canonicalize().map_err(|error| format!("cannot resolve LMP source library directory: {error}"))?;
    let result = match format {
        ArchiveFormat::SevenZip => extract_milan_delta_7z(&canonical, &root, &prefix_lower, &selected),
        ArchiveFormat::Zip => extract_milan_delta_zip(&canonical, &root, &prefix_lower, &selected),
    };
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&root);
        return Err(format!("cannot extract LMP source library: {error}"));
    }
    let descriptor_relative = if prefix.is_empty() { descriptor.clone() } else { descriptor[prefix.len()..].to_owned() };
    let descriptor_path = root.join(validate_entry_path(&descriptor_relative)?);
    let metadata = match fs::symlink_metadata(&descriptor_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            let _ = fs::remove_dir_all(&root);
            return Err(format!("extracted LMP source ModDesc is missing: {error}"));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_MODDESC_BYTES {
        let _ = fs::remove_dir_all(&root);
        return Err("extracted LMP source ModDesc is not a small regular file".into());
    }
    match crate::update::read_classic_mod_metadata(&root) {
        Ok(metadata) if metadata.mod_name.as_deref().is_some_and(|name| {
            name.to_ascii_lowercase().contains("legendary edition multiplayer")
                || name.to_ascii_lowercase().contains("milan")
                || name.to_ascii_lowercase().starts_with("lmp")
        }) => Ok(root),
        Ok(_) => {
            let _ = fs::remove_dir_all(&root);
            Err("extracted source directory does not identify Legendary Edition Multiplayer".into())
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&root);
            Err(format!("cannot validate extracted LMP source ModDesc: {error}"))
        }
    }
}

pub fn resolve_imported_package(sha256: &str) -> Result<PathBuf, String> {
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("stored LMP archive SHA-256 is malformed".into());
    }
    let directory = data_root()?.join(sha256.to_ascii_lowercase());
    for extension in ["7z", "zip"] {
        let path = directory.join(format!("lmp-package.{extension}"));
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(format!("content-addressed LMP archive is not a regular file: {}", path.display()));
            }
            Ok(_) => {
                let digest = crate::sha256_file(&path)?;
                if digest.sha256.eq_ignore_ascii_case(sha256) { return Ok(path); }
                return Err("content-addressed LMP archive failed its SHA-256 integrity check".into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot inspect stored LMP archive: {error}")),
        }
    }
    Err("original combined LMP package is missing from Ferrum's import library; import it again before applying a Delta update".into())
}

pub fn source_library_cache_path(archive_sha256: &str) -> Result<PathBuf, String> {
    if archive_sha256.len() != 64 || !archive_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("stored LMP archive SHA-256 is malformed".into());
    }
    let imports = data_root()?;
    let module_data = imports.parent().ok_or("cannot determine Mass Effect module data directory")?;
    Ok(module_data.join("lmp-library").join(archive_sha256.to_ascii_lowercase()).join("source"))
}

/// Install an imported, content-addressed LMP package after verifying its
/// SHA-256 before and after extraction. This is the preferred entry point for
/// Ferrum-managed imports; the raw-path installer remains useful for tests.
pub fn install_imported_project_milan_mod(
    archive_path: &Path,
    expected_sha256: &str,
    staging_root: &Path,
    post_file_installed: impl FnMut(&str, &Path) -> Result<(), String>,
) -> Result<ProjectMilanInstallResult, String> {
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("imported LMP archive SHA-256 is malformed".into());
    }
    let before = crate::sha256_file(archive_path)?;
    if !before.sha256.eq_ignore_ascii_case(expected_sha256) {
        return Err("imported LMP archive failed its SHA-256 integrity check before installation".into());
    }
    let result = install_project_milan_mod(archive_path, staging_root, post_file_installed)?;
    let after = crate::sha256_file(archive_path)?;
    if !after.sha256.eq_ignore_ascii_case(expected_sha256) || after.size != before.size {
        return Err("imported LMP archive changed while ModInstaller was extracting it".into());
    }
    Ok(result)
}

/// Inspect the actual ModInstaller file mapping without writing any files.
/// This gives the slash planner the exact ModOutputs set before installation.
pub fn inspect_project_milan_mod_archive(
    archive_path: &Path,
) -> Result<crate::mod_installer::ModInstallPlan, String> {
    let (canonical, _) = checked_source(archive_path)?;
    let format = detect_format(&canonical)?;
    let (entries, components, has_delta, has_slash) = scan_entries(&canonical, format)?;
    build_archive_mod_plan(&canonical, format, &entries, &components, has_delta, has_slash)
}

/// Install the Project Milan custom-DLC component using the supported
/// ModDesc/CUSTOMDLC mapping semantics. The caller supplies an unpublished
/// transaction staging root. The callback is invoked after each ModInstaller
/// file is written, matching the upstream slash callback.
///
/// This initial native implementation deliberately fails closed on alternate
/// options and non-CUSTOMDLC jobs instead of silently omitting their effects.
pub(crate) fn install_project_milan_mod(
    archive_path: &Path,
    staging_root: &Path,
    mut post_file_installed: impl FnMut(&str, &Path) -> Result<(), String>,
) -> Result<ProjectMilanInstallResult, String> {
    let (canonical, _) = checked_source(archive_path)?;
    let format = detect_format(&canonical)?;
    let (entries, components, has_delta, has_slash) = scan_entries(&canonical, format)?;
    let plan = build_archive_mod_plan(&canonical, format, &entries, &components, has_delta, has_slash)?;
    let by_path: std::collections::HashMap<String, &EntryInfo> = entries.iter()
        .filter(|entry| !entry.is_directory && !entry.is_symlink)
        .map(|entry| (entry.path.to_ascii_lowercase(), entry))
        .collect();

    #[derive(Clone)]
    struct WantedOutput {
        destination: String,
        size: u64,
        is_splash: bool,
    }
    let mut wanted = std::collections::HashMap::<String, WantedOutput>::new();
    for output in &plan.files {
        let key = output.source_path.replace('\\', "/").to_ascii_lowercase();
        if wanted.insert(key.clone(), WantedOutput {
            destination: output.destination_path.clone(),
            size: output.size,
            is_splash: false,
        }).is_some() {
            return Err(format!("multiple ModInstaller destinations use the same archive source: {}", output.source_path));
        }
    }
    if let Some(splash) = &plan.splash_source_path {
        let entry = by_path.get(&splash.replace('\\', "/").to_ascii_lowercase())
            .ok_or_else(|| format!("Project Milan splash source disappeared: {splash}"))?;
        let key = splash.replace('\\', "/").to_ascii_lowercase();
        if wanted.insert(key.clone(), WantedOutput {
            // Stage the splash separately and publish it only after all
            // ModInstaller files and their callbacks have completed.
            destination: ".ferrum-splash-staged.bmp".into(),
            size: entry.size,
            is_splash: true,
        }).is_some() {
            return Err("Project Milan splash source is also mapped as a custom-DLC file".into());
        }
    }

    let mut installed = 0usize;
    let splash_installed = plan.splash_source_path.is_some();
    match format {
        ArchiveFormat::SevenZip => {
            let mut archive = ArchiveReader::open(&canonical, Password::empty())
                .map_err(|e| format!("cannot reopen Project Milan 7z archive: {e}"))?;
            let mut found = std::collections::HashSet::new();
            let mut extraction_error = None;
            archive.for_each_entries(|entry, reader| {
                let key = entry.name().replace('\\', "/").trim_end_matches('/')
                    .to_ascii_lowercase();
                if let Some(output) = wanted.get(&key) {
                    if extraction_error.is_none() {
                        let callback = if output.is_splash {
                            None
                        } else {
                            Some(&mut post_file_installed as &mut dyn FnMut(&str, &Path) -> Result<(), String>)
                        };
                        match write_mod_output_from_reader(
                            staging_root, &output.destination, reader, output.size, callback,
                        ) {
                            Ok(()) => {
                                found.insert(key);
                                if !output.is_splash { installed += 1; }
                            }
                            Err(error) => extraction_error = Some(error),
                        }
                    } else {
                        std::io::copy(reader, &mut std::io::sink())?;
                    }
                } else {
                    std::io::copy(reader, &mut std::io::sink())?;
                }
                Ok(true)
            }).map_err(|e| format!("cannot stream Project Milan 7z archive: {e}"))?;
            if let Some(error) = extraction_error { return Err(error); }
            let missing: Vec<String> = wanted.keys().filter(|key| !found.contains(*key)).cloned().collect();
            if !missing.is_empty() {
                return Err(format!("Project Milan archive is missing {} planned file(s); first: {}", missing.len(), missing[0]));
            }
        }
        ArchiveFormat::Zip => {
            let file = File::open(&canonical).map_err(|e| format!("cannot reopen Project Milan ZIP archive: {e}"))?;
            let mut archive = ZipArchive::new(file).map_err(|e| format!("cannot reopen ZIP central directory: {e}"))?;
            for (key, output) in &wanted {
                let entry = by_path.get(key)
                    .ok_or_else(|| format!("ModInstaller source disappeared from archive: {key}"))?;
                let mut source = archive.by_name(&entry.archive_name)
                    .map_err(|e| format!("cannot open ModInstaller source {}: {e}", entry.archive_name))?;
                let callback = if output.is_splash {
                    None
                } else {
                    Some(&mut post_file_installed as &mut dyn FnMut(&str, &Path) -> Result<(), String>)
                };
                write_mod_output_from_reader(
                    staging_root, &output.destination, &mut source, output.size, callback,
                )?;
                if !output.is_splash { installed += 1; }
            }
        }
    }

    if splash_installed {
        let staged_splash = staging_root.join(".ferrum-splash-staged.bmp");
        let staged_metadata = fs::symlink_metadata(&staged_splash)
            .map_err(|e| format!("cannot inspect staged Project Milan splash: {e}"))?;
        if staged_metadata.file_type().is_symlink() || !staged_metadata.is_file() {
            return Err("staged Project Milan splash must be a regular file".into());
        }
        let destination = checked_install_destination(staging_root, "BioGame/Splash/PC/splash.bmp")?;
        match fs::symlink_metadata(&destination) {
            Ok(_) => return Err("Project Milan splash destination already exists".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect Project Milan splash destination: {error}")),
        }
        fs::rename(&staged_splash, &destination)
            .map_err(|e| format!("cannot publish Project Milan splash asset: {e}"))?;
    }

    let mut mod_outputs: Vec<String> = plan.mod_outputs.into_iter().collect();
    mod_outputs.sort();
    Ok(ProjectMilanInstallResult {
        mod_name: plan.mod_name,
        mod_version: plan.mod_version,
        installed_file_count: installed,
        splash_installed,
        mod_outputs,
    })
}


fn read_archive_descriptor(
    archive_path: &Path,
    format: ArchiveFormat,
    entries: &[EntryInfo],
    descriptor_path: &str,
) -> Result<String, String> {
    let descriptor = entries.iter().find(|entry| entry.path.eq_ignore_ascii_case(descriptor_path))
        .ok_or_else(|| format!("ModDesc.ini entry is missing from archive: {descriptor_path}"))?;
    if descriptor.is_directory || descriptor.is_symlink || descriptor.size > MAX_MODDESC_BYTES {
        return Err(format!("ModDesc.ini is not a safe regular descriptor: {descriptor_path}"));
    }
    let bytes = match format {
        ArchiveFormat::SevenZip => {
            let mut archive = ArchiveReader::open(archive_path, Password::empty())
                .map_err(|error| format!("cannot reopen 7z archive to read {descriptor_path}: {error}"))?;
            archive.read_file(&descriptor.archive_name)
                .map_err(|error| format!("cannot read {descriptor_path} from 7z archive: {error}"))?
        }
        ArchiveFormat::Zip => {
            let file = File::open(archive_path)
                .map_err(|error| format!("cannot reopen ZIP archive to read {descriptor_path}: {error}"))?;
            let mut archive = ZipArchive::new(file)
                .map_err(|error| format!("cannot read ZIP archive to read {descriptor_path}: {error}"))?;
            let mut entry = archive.by_name(&descriptor.archive_name)
                .map_err(|error| format!("cannot read {descriptor_path} from ZIP archive: {error}"))?;
            let mut bytes = Vec::with_capacity(descriptor.size.min(MAX_MODDESC_BYTES) as usize);
            entry.take(MAX_MODDESC_BYTES + 1).read_to_end(&mut bytes)
                .map_err(|error| format!("cannot extract {descriptor_path}: {error}"))?;
            if bytes.len() as u64 > MAX_MODDESC_BYTES {
                return Err(format!("{descriptor_path} exceeds the 2 MiB descriptor limit"));
            }
            bytes
        }
    };
    String::from_utf8(bytes).map_err(|_| format!("{descriptor_path} is not valid UTF-8"))
}

fn build_archive_launcher_mod_plan(
    archive_path: &Path,
    format: ArchiveFormat,
    entries: &[EntryInfo],
    components: &[PackageComponent],
) -> Result<crate::mod_installer::LauncherModInstallPlan, String> {
    let launcher_descriptors: Vec<_> = components.iter()
        .filter(|component| component.kind == "launcher_mod")
        .collect();
    if launcher_descriptors.len() != 1 {
        return Err(format!(
            "official Project Milan package must contain exactly one companion LELAUNCHER ModDesc; found {}",
            launcher_descriptors.len()
        ));
    }
    let descriptor_path = &launcher_descriptors[0].descriptor_path;
    let descriptor_text = read_archive_descriptor(archive_path, format, entries, descriptor_path)?;
    let archive_files = entries.iter()
        .filter(|entry| !entry.is_directory && !entry.is_symlink)
        .map(|entry| (entry.path.clone(), entry.size))
        .collect::<Vec<_>>();
    crate::mod_installer::build_project_milan_launcher_install_plan(
        descriptor_path, &descriptor_text, &archive_files,
    )
}

/// Read-only preview of the companion Project Milan Launcher ModDesc mapping.
pub fn inspect_project_milan_launcher_mod_archive(
    archive_path: &Path,
) -> Result<crate::mod_installer::LauncherModInstallPlan, String> {
    let (canonical, _) = checked_source(archive_path)?;
    let format = detect_format(&canonical)?;
    let (entries, components, _, _) = scan_entries(&canonical, format)?;
    build_archive_launcher_mod_plan(&canonical, format, &entries, &components)
}

fn create_real_relative_directories(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let safe = validate_entry_path(relative)?;
    let mut current = root.to_path_buf();
    for component in Path::new(&safe).components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
                return Err(format!("unsafe launcher directory component: {}", current.display())),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
                fs::create_dir(&current).map_err(|error| format!("cannot create launcher directory {}: {error}", current.display()))?,
            Err(error) => return Err(format!("cannot inspect launcher directory {}: {error}", current.display())),
        }
    }
    Ok(current)
}

/// Install only the LELAUNCHER Content files described by the companion
/// ModDesc. Existing files are moved into a same-filesystem hidden backup;
/// any partial failure rolls back published files and restores those backups.
pub fn install_project_milan_launcher_mod_from_archive(
    archive_path: &Path,
    launcher_root: &Path,
) -> Result<ProjectMilanLauncherInstallResult, String> {
    let (canonical_archive, _) = checked_source(archive_path)?;
    let launcher_root = launcher_root.canonicalize()
        .map_err(|error| format!("cannot resolve Legendary Edition Launcher target: {error}"))?;
    let root_meta = fs::symlink_metadata(&launcher_root)
        .map_err(|error| format!("cannot inspect Legendary Edition Launcher target: {error}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("Legendary Edition Launcher target must be a real directory, not a symlink".into());
    }
    let content_root = launcher_root.join("Content");
    let content_meta = fs::symlink_metadata(&content_root)
        .map_err(|error| format!("cannot inspect Launcher/Content: {error}"))?;
    if content_meta.file_type().is_symlink() || !content_meta.is_dir() {
        return Err("Launcher/Content must be an existing real directory".into());
    }

    let format = detect_format(&canonical_archive)?;
    let (entries, components, _, _) = scan_entries(&canonical_archive, format)?;
    let plan = build_archive_launcher_mod_plan(&canonical_archive, format, &entries, &components)?;
    let by_path = entries.iter()
        .filter(|entry| !entry.is_directory && !entry.is_symlink)
        .map(|entry| (entry.path.to_ascii_lowercase(), entry))
        .collect::<std::collections::HashMap<_, _>>();

    let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let stage_name = format!(".ferrum-project-milan-launcher-stage-{}-{id}", std::process::id());
    let stage_root = launcher_root.join(&stage_name);
    fs::create_dir(&stage_root)
        .map_err(|error| format!("cannot create launcher ModDesc staging directory: {error}"))?;
    let stage_result = (|| -> Result<ProjectMilanLauncherInstallResult, String> {
        match format {
            ArchiveFormat::SevenZip => {
                let mut archive = ArchiveReader::open(&canonical_archive, Password::empty())
                    .map_err(|error| format!("cannot reopen combined LMP package: {error}"))?;
                let wanted = plan.files.iter().map(|file| (
                    file.source_path.to_ascii_lowercase(), file,
                )).collect::<std::collections::HashMap<_, _>>();
                let mut found = std::collections::HashSet::new();
                let mut extraction_error = None;
                archive.for_each_entries(|entry, reader| {
                    let key = entry.name().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
                    if let Some(file_plan) = wanted.get(&key) {
                        if extraction_error.is_none() {
                            match write_mod_output_from_reader(
                                &stage_root, &file_plan.destination_path, reader, file_plan.size, None,
                            ) {
                                Ok(()) => { found.insert(key); }
                                Err(error) => extraction_error = Some(error),
                            }
                        } else {
                            std::io::copy(reader, &mut std::io::sink())?;
                        }
                    } else {
                        std::io::copy(reader, &mut std::io::sink())?;
                    }
                    Ok(true)
                }).map_err(|error| format!("cannot extract Project Milan Launcher from 7z archive: {error}"))?;
                if let Some(error) = extraction_error { return Err(error); }
                if found.len() != plan.files.len() {
                    return Err(format!("launcher archive extraction found {} of {} planned files", found.len(), plan.files.len()));
                }
            }
            ArchiveFormat::Zip => {
                let file = File::open(&canonical_archive)
                    .map_err(|error| format!("cannot reopen combined LMP ZIP: {error}"))?;
                let mut archive = ZipArchive::new(file)
                    .map_err(|error| format!("cannot reopen combined LMP ZIP central directory: {error}"))?;
                for planned in &plan.files {
                    let entry = by_path.get(&planned.source_path.to_ascii_lowercase())
                        .ok_or_else(|| format!("launcher ModInstaller source is missing: {}", planned.source_path))?;
                    let mut source = archive.by_name(&entry.archive_name)
                        .map_err(|error| format!("cannot open launcher source {}: {error}", planned.source_path))?;
                    write_mod_output_from_reader(
                        &stage_root, &planned.destination_path, &mut source, planned.size, None,
                    )?;
                }
            }
        }

        for planned in &plan.files {
            let relative = planned.destination_path.strip_prefix("Content/")
                .ok_or("launcher ModDesc generated a path outside Content")?;
            let staged = stage_root.join(&planned.destination_path);
            let staged_meta = fs::symlink_metadata(&staged)
                .map_err(|error| format!("staged launcher output is missing {}: {error}", planned.destination_path))?;
            if staged_meta.file_type().is_symlink() || !staged_meta.is_file() || staged_meta.len() != planned.size {
                return Err(format!("staged launcher output failed validation: {}", planned.destination_path));
            }
            let destination_relative = format!("Content/{relative}");
            let destination = checked_install_destination(&launcher_root, &destination_relative)?;
            match fs::symlink_metadata(&destination) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() =>
                    return Err(format!("launcher destination is not a regular file: {}", destination.display())),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("cannot inspect launcher destination {}: {error}", destination.display())),
            }
        }

        let backup_name = format!(".ferrum-project-milan-launcher-backup-{}-{id}", std::process::id());
        let backup_root = launcher_root.join(&backup_name);
        fs::create_dir(&backup_root)
            .map_err(|error| format!("cannot create launcher ModDesc rollback directory: {error}"))?;
        let mut backed_up = Vec::<(PathBuf, PathBuf)>::new();
        let mut published = Vec::<PathBuf>::new();
        let publish_result = (|| -> Result<(), String> {
            for planned in &plan.files {
                let relative = planned.destination_path.strip_prefix("Content/")
                    .ok_or("launcher ModDesc generated a path outside Content")?;
                let destination_relative = format!("Content/{relative}");
                let destination = checked_install_destination(&launcher_root, &destination_relative)?;
                let staged = stage_root.join(&planned.destination_path);
                match fs::symlink_metadata(&destination) {
                    Ok(metadata) => {
                        if metadata.file_type().is_symlink() || !metadata.is_file() {
                            return Err(format!("launcher destination changed before publication: {}", destination.display()));
                        }
                        let backup_relative = destination_relative.clone();
                        let backup_parent = Path::new(&backup_relative).parent()
                            .ok_or("launcher backup file has no parent")?;
                        create_real_relative_directories(&backup_root, &backup_parent.to_string_lossy())?;
                        let backup_file = backup_root.join(&backup_relative);
                        fs::rename(&destination, &backup_file)
                            .map_err(|error| format!("cannot preserve previous launcher file {}: {error}", destination.display()))?;
                        backed_up.push((backup_file, destination.clone()));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("cannot inspect launcher destination {}: {error}", destination.display())),
                }
                fs::rename(&staged, &destination)
                    .map_err(|error| format!("cannot publish launcher mod file {}: {error}", destination.display()))?;
                published.push(destination);
            }
            Ok(())
        })();
        if let Err(error) = publish_result {
            for path in published.iter().rev() { let _ = fs::remove_file(path); }
            for (saved, original) in backed_up.iter().rev() {
                if let Some(parent) = original.parent() { let _ = fs::create_dir_all(parent); }
                let _ = fs::rename(saved, original);
            }
            let _ = fs::remove_dir_all(&backup_root);
            return Err(error);
        }
        let retained_backup = if backed_up.is_empty() {
            let _ = fs::remove_dir_all(&backup_root);
            None
        } else {
            Some(backup_root.display().to_string())
        };
        let _ = fs::remove_dir_all(&stage_root);
        Ok(ProjectMilanLauncherInstallResult {
            mod_name: plan.mod_name,
            mod_version: plan.mod_version,
            installed_file_count: plan.files.len(),
            installed_files: plan.files.into_iter().map(|file| file.destination_path).collect(),
            retained_backup,
        })
    })();
    if stage_result.is_err() {
        let _ = fs::remove_dir_all(&stage_root);
    }
    stage_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_7z_symlinks_reparse_points_and_special_files() {
        let unix_symlink = 0x0000_8000 | (0o120777u32 << 16);
        let unix_fifo = 0x0000_8000 | (0o010644u32 << 16);
        let unix_regular = 0x0000_8000 | (0o100644u32 << 16);
        assert!(validate_7z_attributes(unix_symlink, false, "link").is_err());
        assert!(validate_7z_attributes(0x0000_0400, false, "reparse").is_err());
        assert!(validate_7z_attributes(unix_fifo, false, "fifo").is_err());
        assert!(!validate_7z_attributes(unix_regular, false, "regular").unwrap());
        assert!(!validate_7z_attributes(0, true, "directory").unwrap());
    }

    #[test]
    fn extracts_only_the_safe_milan_delta_subtree_from_zip() {
        use zip::{write::SimpleFileOptions, ZipWriter};

        let root = env::temp_dir().join(format!("ferrum-milan-delta-extract-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let archive_path = root.join("lmp-package.zip");
        let file = File::create(&archive_path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        for (name, bytes) in [
            ("LMP/ModDesc.ini", b"[ModInfo]\nModName=Project Milan\nModVersion=1.0\n".as_slice()),
            ("LMP/MilanDelta/manifest.json", b"{}".as_slice()),
            ("LMP/MilanDelta/Slash/Slash.json", b"{\"slash\":true}".as_slice()),
            ("LMP/MilanDelta/patches/test.delta", b"patch payload".as_slice()),
            ("LMP/ProjectMilan/test.pcc", b"must not be extracted".as_slice()),
        ] {
            zip.start_file(name, options.clone()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();

        let destination = root.join("temp/MilanDelta");
        let extracted = extract_milan_delta_assets(&archive_path, &destination).unwrap();
        assert!(extracted.manifest_path.ends_with("manifest.json"));
        assert!(extracted.slash_manifest_path.ends_with("Slash/Slash.json"));
        assert_eq!(extracted.file_count, 3);
        assert_eq!(fs::read(extracted.manifest_path).unwrap(), b"{}");
        assert_eq!(fs::read(extracted.slash_manifest_path).unwrap(), b"{\"slash\":true}");
        assert_eq!(fs::read(extracted.root.join("patches/test.delta")).unwrap(), b"patch payload");
        assert!(!root.join("temp/ProjectMilan/test.pcc").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn installs_project_milan_custom_dlc_and_invokes_file_callback() {
        use zip::{write::SimpleFileOptions, ZipWriter};

        let root = env::temp_dir().join(format!("ferrum-milan-modinstall-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let archive_path = root.join("lmp-package.zip");
        let file = File::create(&archive_path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        let descriptor = "[ModManager]\ncmmver=9.0\n[ModInfo]\nModName=Legendary Edition Multiplayer\nModDesc=Project Milan multiplayer installation\nModVer=1.1\n[CUSTOMDLC]\nSourceDirs=ProjectMilan\nDestDirs=DLC_MOD_Milan\n";
        for (name, bytes) in [
            ("LMP/ModDesc.ini", descriptor.as_bytes()),
            ("LMP/ProjectMilan/test.pcc", b"package payload".as_slice()),
            ("LMP/MilanDelta/manifest.json", b"{}".as_slice()),
            ("LMP/MilanDelta/Slash/Slash.json", b"{}".as_slice()),
            ("LMP/MilanSplash/splash.bmp", b"bitmap".as_slice()),
        ] {
            zip.start_file(name, options.clone()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();

        let staging = root.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let archive_hash = crate::sha256_file(&archive_path).unwrap().sha256;
        let mut callbacks = Vec::new();
        let result = install_imported_project_milan_mod(&archive_path, &archive_hash, &staging, |relative, _| {
            callbacks.push(relative.to_owned());
            Ok(())
        }).unwrap();

        assert_eq!(result.mod_name, "Legendary Edition Multiplayer");
        assert_eq!(result.installed_file_count, 1);
        assert!(result.splash_installed);
        assert_eq!(callbacks, vec!["BioGame/DLC/DLC_MOD_Milan/test.pcc"]);
        assert_eq!(fs::read(staging.join("BioGame/DLC/DLC_MOD_Milan/test.pcc")).unwrap(), b"package payload");
        assert_eq!(fs::read(staging.join("BioGame/Splash/PC/splash.bmp")).unwrap(), b"bitmap");
        assert!(result.mod_outputs.contains(&"biogame/dlc/dlc_mod_milan/test.pcc".into()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn streams_project_milan_7z_payloads_and_invokes_callbacks() {
        use sevenz_rust2::{ArchiveEntry, ArchiveWriter};

        let root = env::temp_dir().join(format!("ferrum-milan-7z-modinstall-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let archive_path = root.join("lmp-package.7z");
        let descriptor = b"[ModManager]\ncmmver=9.0\n[ModInfo]\nModName=Legendary Edition Multiplayer\nModDesc=Project Milan multiplayer installation\nModVer=1.1\n[CUSTOMDLC]\nSourceDirs=ProjectMilan\nDestDirs=DLC_MOD_Milan\n";
        let entries: [(&str, &[u8]); 5] = [
            ("LMP/ModDesc.ini", descriptor),
            ("LMP/ProjectMilan/test.pcc", b"package payload"),
            ("LMP/MilanDelta/manifest.json", b"{}"),
            ("LMP/MilanDelta/Slash/Slash.json", b"{}"),
            ("LMP/MilanSplash/splash.bmp", b"bitmap"),
        ];
        let mut writer = ArchiveWriter::create(&archive_path).unwrap();
        for (name, bytes) in entries {
            writer.push_archive_entry(
                ArchiveEntry::new_file(name),
                Some(bytes),
            ).unwrap();
        }
        writer.finish().unwrap();

        let staging = root.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let archive_hash = crate::sha256_file(&archive_path).unwrap().sha256;
        let mut callbacks = Vec::new();
        let result = install_imported_project_milan_mod(
            &archive_path, &archive_hash, &staging, |relative, _| {
                assert!(!staging.join("BioGame/Splash/PC/splash.bmp").exists());
                callbacks.push(relative.to_owned());
                Ok(())
            },
        ).unwrap();
        assert_eq!(result.installed_file_count, 1);
        assert!(result.splash_installed);
        assert_eq!(callbacks, vec!["BioGame/DLC/DLC_MOD_Milan/test.pcc"]);
        assert_eq!(fs::read(staging.join("BioGame/DLC/DLC_MOD_Milan/test.pcc")).unwrap(), b"package payload");
        assert_eq!(fs::read(staging.join("BioGame/Splash/PC/splash.bmp")).unwrap(), b"bitmap");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_7z_and_zip_by_signature_not_extension() {
        assert_eq!(detect_signature(b"7z\xBC\xAF\x27\x1C\x00\x04").unwrap(), ArchiveFormat::SevenZip);
        assert_eq!(detect_signature(b"PK\x03\x04rest").unwrap(), ArchiveFormat::Zip);
        assert!(detect_signature(b"not an archive").is_err());
    }

    #[test]
    fn rejects_archive_traversal_paths() {
        for path in ["../outside", "/etc/passwd", "C:/Windows/file", "a/../../b", "a\\..\\b", ""] {
            assert!(validate_entry_path(path).is_err(), "accepted {path:?}");
        }
        assert_eq!(validate_entry_path("LMP/BioGame/DLC/file.pcc").unwrap(), "LMP/BioGame/DLC/file.pcc");
        assert_eq!(validate_entry_path("LMP/").unwrap(), "LMP");
        assert!(validate_entry_path("LMP//file.pcc").is_err());
        assert!(validate_entry_path("LMP/./file.pcc").is_err());
    }

    #[test]
    fn identifies_lmp_and_launcher_descriptors() {
        let lmp = parse_descriptor("[ModInfo]\nModName=Legendary Edition Multiplayer\nModVer=1.1", "LMP/moddesc.ini");
        let launcher = parse_descriptor("[ModInfo]\nModName=Legendary Edition Multiplayer Launcher\nModVer=1.1", "Launcher/moddesc.ini");
        assert_eq!(lmp.kind, "lmp");
        assert_eq!(launcher.kind, "launcher_mod");
        assert_eq!(lmp.version.as_deref(), Some("1.1"));
    }



    #[test]
    fn source_library_extract_and_repack_preserve_companion_launcher() {
        use zip::{write::SimpleFileOptions, ZipWriter};

        let root = env::temp_dir().join(format!("ferrum-lmp-delta-repack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let original = root.join("combined-original.zip");
        let mut zip = ZipWriter::new(File::create(&original).unwrap());
        let options = SimpleFileOptions::default();
        let lmp_descriptor = "[ModManager]\ncmmver=9.0\n[ModInfo]\nModName=Legendary Edition Multiplayer\nModDesc=Project Milan multiplayer installation\nModVer=1.1\n[CUSTOMDLC]\nSourceDirs=ProjectMilan\nDestDirs=DLC_MOD_Milan\n";
        let launcher_descriptor = "[ModManager]\ncmmver=10.0\n[ModInfo]\nModName=Project Milan Launcher\nGame=LELAUNCHER\nMilan=true\nModVer=2.0\n[LELAUNCHER]\nModDir=Launcher\n";
        for (name, bytes) in [
            ("LMP/ModDesc.ini", lmp_descriptor.as_bytes()),
            ("LMP/ProjectMilan/old.pcc", b"old package".as_slice()),
            ("LMP/MilanDelta/manifest.json", b"{}".as_slice()),
            ("LMP/MilanDelta/Slash/Slash.json", b"{}".as_slice()),
            ("LauncherMod/ModDesc.ini", launcher_descriptor.as_bytes()),
            ("LauncherMod/Launcher/LauncherUI.swf", b"launcher ui".as_slice()),
        ] {
            zip.start_file(name, options.clone()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();

        let source = root.join("source-library");
        extract_project_milan_library(&original, &source).unwrap();
        assert!(source.join("ModDesc.ini").is_file());
        assert!(source.join("ProjectMilan/old.pcc").is_file());
        assert!(!source.join("Launcher/LauncherUI.swf").exists());
        fs::remove_file(source.join("ProjectMilan/old.pcc")).unwrap();
        fs::write(source.join("ProjectMilan/new.pcc"), b"new package").unwrap();

        let rebuilt = root.join("updated-combined.zip");
        let imported = repack_project_milan_with_updated_library(&original, &source, &rebuilt).unwrap();
        let imported_path = PathBuf::from(&imported.stored_path);
        let preview = inspect_project_milan_mod_archive(&imported_path).unwrap();
        assert_eq!(preview.mod_name, "Legendary Edition Multiplayer");
        assert_eq!(preview.mod_version.as_deref(), Some("1.1"));
        assert!(!preview.files.is_empty());
        assert!(preview.files.iter().any(|file| file.source_path.ends_with("ProjectMilan/new.pcc")));

        // Import validates the combined LMP, companion Launcher, MilanDelta
        // and slash components together. The dedicated launcher planner then
        // verifies the companion content independently.
        let launcher = inspect_project_milan_launcher_mod_archive(&imported_path).unwrap();
        assert_eq!(launcher.mod_name, "Project Milan Launcher");
        assert_eq!(launcher.files.len(), 1);

        let updated_source = root.join("updated-source-library");
        extract_project_milan_library(&imported_path, &updated_source).unwrap();
        assert!(!updated_source.join("ProjectMilan/old.pcc").exists());
        assert_eq!(fs::read(updated_source.join("ProjectMilan/new.pcc")).unwrap(), b"new package");

        if !imported.deduplicated {
            let _ = fs::remove_dir_all(imported_path.parent().unwrap());
        }
        fs::remove_dir_all(root).unwrap();
    }


    #[test]
    fn installs_launcher_mod_content_from_the_combined_lmp_archive_with_backup() {
        use zip::{write::SimpleFileOptions, ZipWriter};

        let root = env::temp_dir().join(format!("ferrum-lmp-launcher-mod-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let archive_path = root.join("combined-lmp-package.zip");
        let mut zip = ZipWriter::new(File::create(&archive_path).unwrap());
        let options = SimpleFileOptions::default();
        let lmp_descriptor = "[ModManager]\ncmmver=9.0\n[ModInfo]\nModName=Legendary Edition Multiplayer\nModDesc=Project Milan multiplayer installation\nModVer=1.1\n";
        let launcher_descriptor = "[ModManager]\ncmmver=10.0\n[ModInfo]\nModName=Project Milan Launcher\nGame=LELAUNCHER\nMilan=true\nModVer=2.0\n[LELAUNCHER]\nModDir=Launcher\n";
        for (name, bytes) in [
            ("LMP/ModDesc.ini", lmp_descriptor.as_bytes()),
            ("LauncherMod/ModDesc.ini", launcher_descriptor.as_bytes()),
            ("LauncherMod/Launcher/LauncherUI.swf", b"new launcher ui".as_slice()),
            ("LauncherMod/Launcher/Sounds/click.wav", b"click".as_slice()),
        ] {
            zip.start_file(name, options.clone()).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();

        let launcher_root = root.join("Game/Launcher");
        fs::create_dir_all(launcher_root.join("Content/Sounds")).unwrap();
        fs::write(launcher_root.join("Content/LauncherUI.swf"), b"old launcher ui").unwrap();
        fs::write(launcher_root.join("Content/Sounds/click.wav"), b"old click").unwrap();

        let preview = inspect_project_milan_launcher_mod_archive(&archive_path).unwrap();
        assert_eq!(preview.mod_name, "Project Milan Launcher");
        assert_eq!(preview.mod_version.as_deref(), Some("2.0"));
        assert_eq!(preview.files.len(), 2);

        let result = install_project_milan_launcher_mod_from_archive(&archive_path, &launcher_root).unwrap();
        assert_eq!(result.mod_name, "Project Milan Launcher");
        assert_eq!(result.mod_version.as_deref(), Some("2.0"));
        assert_eq!(result.installed_file_count, 2);
        assert_eq!(fs::read(launcher_root.join("Content/LauncherUI.swf")).unwrap(), b"new launcher ui");
        assert_eq!(fs::read(launcher_root.join("Content/Sounds/click.wav")).unwrap(), b"click");
        let backup = PathBuf::from(result.retained_backup.expect("previous content must be retained"));
        assert_eq!(fs::read(backup.join("Content/LauncherUI.swf")).unwrap(), b"old launcher ui");
        assert_eq!(fs::read(backup.join("Content/Sounds/click.wav")).unwrap(), b"old click");
        fs::remove_dir_all(root).unwrap();
    }


}
