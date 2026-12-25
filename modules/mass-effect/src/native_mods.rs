//! Verified Project Milan native runtime support.
//!
//! These assets are downloaded from the official ME3Tweaks repositories/releases
//! at pinned versions. They are staged into the standalone LMP target only; no
//! Steam game files or Proton prefix contents are modified.

use md5::Md5;
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use zip::ZipArchive;

const BINK_PROXY_URL: &str = "https://raw.githubusercontent.com/ME3Tweaks/ME3TweaksCore/ece907abbe587442c43058203958eeeeb7f83e20/ME3TweaksCore/GameFilesystem/Bink/64/bink2w64.dll";
const BINK_ENHANCED_URL: &str = "https://raw.githubusercontent.com/ME3Tweaks/ME3TweaksCore/ece907abbe587442c43058203958eeeeb7f83e20/ME3TweaksCore/GameFilesystem/Bink/64/bink2w64_enhanced.dll";
const BINK_PROXY_SHA256: &str = "cb819e040f04ca4633993b6d877c7813daba9f0fbb5999b5d59dbeaf8a760c2c";
const BINK_ENHANCED_SHA256: &str = "59db3ee4dc7ff3a4cb74bbf4261baf24b40c4109f23883e81061164ed904a04a";
const BINK_PROXY_MD5: &str = "f748fbf1a07c311f357e863937cd41a9";
const VC145_URL: &str = "https://github.com/ME3Tweaks/ME3TweaksAssets/releases/download/msvc-v145/vc145.zip";
const VC145_SHA256: &str = "abbe01fb7c250cf1bbb16c6f6e0f264d49a6ff413d0174aff9a0bf444d60e107";
const VC145_MD5: &str = "b80dfe7a90dee0bb31af9f7f2173a6f3";
const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
const MAX_VC145_TOTAL_UNCOMPRESSED: u64 = 64 * 1024 * 1024;
const MAX_VC145_ENTRIES: usize = 128;

/// Download and install the official x64 Bink ASI loader, MilanHost ASI, and
/// the MSVC 14.50 runtime required by ASI mods under Wine/Proton.
///
/// The operation must run against an unpublished staging tree. Any failure
/// aborts the enclosing install transaction, leaving the source LE3 install
/// and any previously installed LMP target untouched.
/// Install the Bink ASI proxy before final-state verification, matching the
/// upstream Project Milan base-installer order. These two paths are excluded
/// by MilanFinalState and are independently SHA-256/MD5 verified.
pub fn install_bink_asi_loader(staging_root: &Path) -> Result<Vec<String>, String> {
    let root = canonical_staging_root(staging_root)?;
    ensure_directory(&root, "Binaries/Win64")?;
    let client = download_client()?;

    let bink_proxy = download_verified(&client, BINK_PROXY_URL, BINK_PROXY_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&bink_proxy, BINK_PROXY_MD5, "ME3Tweaks Bink ASI loader")?;
    let bink_enhanced = download_verified(&client, BINK_ENHANCED_URL, BINK_ENHANCED_SHA256, MAX_ASSET_BYTES)?;

    write_asset(&root, "Binaries/Win64/bink2w64.dll", &bink_proxy)?;
    write_asset(&root, "Binaries/Win64/bink2w64_original.dll", &bink_enhanced)?;
    Ok(vec![
        "Binaries/Win64/bink2w64.dll".to_owned(),
        "Binaries/Win64/bink2w64_original.dll".to_owned(),
    ])
}

/// Install the required MilanHost ASI and its Wine/Proton VC145 runtime after
/// the base game's final-file verification, matching ME3Tweaks ASIManager's
/// Wine support path. These files are committed as explicitly allowed extras.
pub fn install_milan_host_asi_and_vc145(staging_root: &Path) -> Result<Vec<String>, String> {
    let root = canonical_staging_root(staging_root)?;
    ensure_directory(&root, "Binaries/Win64")?;
    ensure_directory(&root, "Binaries/Win64/ASI")?;
    let client = download_client()?;

    let latest = fetch_latest_milan_host(&client)?;
    let milan_host = download_verified(&client, &latest.download_url, &latest.sha256, MAX_ASSET_BYTES)?;
    let vc145 = download_verified(&client, VC145_URL, VC145_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&vc145, VC145_MD5, "ME3Tweaks VC145 runtime archive")?;

    let mut installed = extract_vc145_runtime(&root, &vc145)?;
    let relative = format!("Binaries/Win64/ASI/{}", latest.asset_name);
    write_asset(&root, &relative, &milan_host)?;
    installed.push(relative);
    installed.sort();
    installed.dedup();
    Ok(installed)
}


#[derive(Debug, Clone, serde::Serialize)]
pub struct MilanHostUpdateCheck {
    pub status: String,
    pub installed_version: Option<String>,
    pub latest_version: String,
    pub update_available: bool,
    pub installed_sha256: Option<String>,
    pub latest_sha256: String,
    pub release_url: String,
    pub asset_name: String,
    pub explanation: String,
}

struct MilanHostReleaseAsset {
    version: String,
    release_url: String,
    asset_name: String,
    download_url: String,
    sha256: String,
}

const MILAN_HOST_LATEST_API: &str =
    "https://api.github.com/repos/ME3Tweaks/MilanClientServer/releases/latest";
const MILAN_HOST_ASI_DIR: &str = "Binaries/Win64/ASI";
const MILAN_HOST_PREFIX: &str = "LMPMilanHost-v";

fn fetch_latest_milan_host(client: &Client) -> Result<MilanHostReleaseAsset, String> {
    let response = client.get(MILAN_HOST_LATEST_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("cannot query the official MilanHost release: {e}"))?
        .error_for_status()
        .map_err(|e| format!("official MilanHost release query failed: {e}"))?;
    let body = response.text()
        .map_err(|e| format!("cannot read official MilanHost release metadata: {e}"))?;
    let release: serde_json::Value = serde_json::from_str(&body)
        .map_err(|e| format!("official MilanHost release metadata is invalid JSON: {e}"))?;
    if release.get("draft").and_then(serde_json::Value::as_bool).unwrap_or(true)
        || release.get("prerelease").and_then(serde_json::Value::as_bool).unwrap_or(true) {
        return Err("the latest MilanHost release is a draft or prerelease".into());
    }
    let tag = release.get("tag_name").and_then(serde_json::Value::as_str)
        .ok_or("official MilanHost release has no tag name")?;
    let version = tag.strip_prefix("MilanHost-v")
        .ok_or_else(|| format!("unexpected official MilanHost release tag: {tag}"))?;
    if version.is_empty() || !version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) {
        return Err(format!("invalid MilanHost version in release tag: {tag}"));
    }
    let release_url = release.get("html_url").and_then(serde_json::Value::as_str)
        .ok_or("official MilanHost release has no web URL")?.to_owned();
    let assets = release.get("assets").and_then(serde_json::Value::as_array)
        .ok_or("official MilanHost release has no asset list")?;
    let asset = assets.iter().find(|asset| {
        asset.get("name").and_then(serde_json::Value::as_str)
            .is_some_and(|name| name == format!("{MILAN_HOST_PREFIX}{version}.asi"))
    }).ok_or_else(|| format!("official MilanHost release {tag} has no matching ASI asset"))?;
    let asset_name = asset.get("name").and_then(serde_json::Value::as_str)
        .ok_or("official MilanHost ASI asset has no name")?.to_owned();
    let download_url = asset.get("browser_download_url").and_then(serde_json::Value::as_str)
        .ok_or("official MilanHost ASI asset has no download URL")?.to_owned();
    let digest = asset.get("digest").and_then(serde_json::Value::as_str)
        .ok_or("official MilanHost ASI asset has no published digest")?;
    let sha256 = digest.strip_prefix("sha256:")
        .ok_or("official MilanHost asset digest is not SHA-256")?.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("official MilanHost asset contains an invalid SHA-256 digest".into());
    }
    Ok(MilanHostReleaseAsset { version: version.to_owned(), release_url, asset_name, download_url, sha256 })
}

fn compare_numeric_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let mut a = left.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    let mut b = right.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) if x != y => return x.cmp(&y),
            (Some(_), Some(_)) => continue,
            (Some(x), None) if x != 0 => return x.cmp(&0),
            (None, Some(y)) if y != 0 => return 0u64.cmp(&y),
            (None, None) => return std::cmp::Ordering::Equal,
            _ => continue,
        }
    }
}

fn inspect_installed_milan_host(root: &Path) -> Result<(Option<String>, Option<String>), String> {
    let asi_dir = root.join(MILAN_HOST_ASI_DIR);
    let metadata = match fs::symlink_metadata(&asi_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(error) => return Err(format!("cannot inspect MilanHost ASI directory: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("MilanHost ASI directory must be a real directory, not a symlink".into());
    }
    let mut installed: Option<(String, PathBuf)> = None;
    for entry in fs::read_dir(&asi_dir).map_err(|e| format!("cannot enumerate MilanHost ASI directory: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name.strip_prefix(MILAN_HOST_PREFIX).and_then(|v| v.strip_suffix(".asi")) else { continue; };
        if version.is_empty() || !version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) { continue; }
        let metadata = entry.file_type().map_err(|e| e.to_string())?;
        if metadata.is_symlink() || !metadata.is_file() {
            return Err(format!("refusing to inspect a non-regular managed MilanHost file: {name}"));
        }
        if installed.as_ref().is_none_or(|(current, _)| compare_numeric_versions(version, current).is_gt()) {
            installed = Some((version.to_owned(), entry.path()));
        }
    }
    if let Some((version, path)) = installed {
        let bytes = fs::read(&path).map_err(|e| format!("cannot read installed MilanHost {}: {e}", path.display()))?;
        Ok((Some(version), Some(format!("{:x}", Sha256::digest(&bytes)))))
    } else {
        Ok((None, None))
    }
}

/// Read-only check against the official ME3Tweaks GitHub release and the
/// versioned MilanHost ASI installed in the selected LMP game root.
pub fn check_milan_host_update(game_root: &Path) -> Result<MilanHostUpdateCheck, String> {
    let root = game_root.canonicalize()
        .map_err(|e| format!("cannot resolve selected LMP game directory: {e}"))?;
    if !root.is_dir() { return Err("selected LMP game path is not a directory".into()); }
    let (installed_version, installed_sha256) = inspect_installed_milan_host(&root)?;
    let client = download_client()?;
    let latest = fetch_latest_milan_host(&client)?;
    let same_version_hash_changed = installed_version.as_deref() == Some(latest.version.as_str())
        && installed_sha256.as_deref() != Some(latest.sha256.as_str());
    let update_available = installed_version.as_deref().is_none_or(|version| {
        compare_numeric_versions(version, &latest.version).is_lt()
    }) || same_version_hash_changed;
    let status = if installed_version.is_none() { "missing" }
        else if update_available { "update_available" } else { "up_to_date" };
    let explanation = if installed_version.is_none() {
        "No managed versioned MilanHost ASI was found. The official release can be installed.".into()
    } else if same_version_hash_changed {
        "The installed MilanHost version matches the latest tag but its SHA-256 differs. A verified replacement is available.".into()
    } else if update_available {
        "A newer official MilanHost release is available.".into()
    } else {
        "The installed MilanHost version matches the latest official release.".into()
    };
    Ok(MilanHostUpdateCheck {
        status: status.into(), installed_version, latest_version: latest.version,
        update_available, installed_sha256, latest_sha256: latest.sha256,
        release_url: latest.release_url, asset_name: latest.asset_name, explanation,
    })
}

/// Install the latest official MilanHost ASI into an existing LMP game root.
/// The new file is downloaded and hash-verified before any older Ferrum-managed
/// version is removed. Other ASI files and the VC runtime are left untouched.
pub fn apply_milan_host_update(game_root: &Path) -> Result<MilanHostUpdateCheck, String> {
    let root = game_root.canonicalize()
        .map_err(|e| format!("cannot resolve selected LMP game directory: {e}"))?;
    if !root.is_dir() { return Err("selected LMP game path is not a directory".into()); }
    let client = download_client()?;
    let latest = fetch_latest_milan_host(&client)?;
    let (installed_version, installed_sha256) = inspect_installed_milan_host(&root)?;
    let needs_update = installed_version.as_deref().is_none_or(|version| {
        compare_numeric_versions(version, &latest.version).is_lt()
    }) || (installed_version.as_deref() == Some(latest.version.as_str())
        && installed_sha256.as_deref() != Some(latest.sha256.as_str()));
    if !needs_update {
        return Ok(MilanHostUpdateCheck {
            status: "up_to_date".into(), installed_version, latest_version: latest.version,
            update_available: false, installed_sha256, latest_sha256: latest.sha256,
            release_url: latest.release_url, asset_name: latest.asset_name,
            explanation: "MilanHost is already at the latest verified official version.".into(),
        });
    }
    let bytes = download_verified(&client, &latest.download_url, &latest.sha256, MAX_ASSET_BYTES)?;
    let asi_dir = ensure_directory(&root, MILAN_HOST_ASI_DIR)?;
    write_asset(&root, &format!("{MILAN_HOST_ASI_DIR}/{}", latest.asset_name), &bytes)?;
    for entry in fs::read_dir(&asi_dir).map_err(|e| format!("cannot enumerate MilanHost ASI directory after update: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == latest.asset_name { continue; }
        if name.starts_with(MILAN_HOST_PREFIX) && name.ends_with(".asi") {
            let metadata = entry.file_type().map_err(|e| e.to_string())?;
            if metadata.is_symlink() || !metadata.is_file() {
                return Err(format!("refusing to remove a non-regular managed MilanHost file: {name}"));
            }
            fs::remove_file(entry.path()).map_err(|e| format!("updated MilanHost, but could not remove old managed version {name}: {e}"))?;
        }
    }
    Ok(MilanHostUpdateCheck {
        status: "updated".into(), installed_version: Some(latest.version.clone()),
        latest_version: latest.version, update_available: false,
        installed_sha256: Some(format!("{:x}", Sha256::digest(&bytes))),
        latest_sha256: latest.sha256, release_url: latest.release_url,
        asset_name: latest.asset_name,
        explanation: "The latest official MilanHost ASI was SHA-256 verified and installed. Other ASI plugins and VC runtime files were not changed.".into(),
    })
}

fn canonical_staging_root(staging_root: &Path) -> Result<PathBuf, String> {
    let root = staging_root.canonicalize()
        .map_err(|e| format!("cannot resolve staged LMP target for native support: {e}"))?;
    let metadata = fs::symlink_metadata(&root)
        .map_err(|e| format!("cannot inspect staged LMP target for native support: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("native support can only be installed into a real staged LMP directory".into());
    }
    Ok(root)
}

fn download_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(120))
        .user_agent("Ferrum-Mass-Effect-Module")
        .build()
        .map_err(|e| format!("cannot create native asset download client: {e}"))
}

fn download_verified(
    client: &Client,
    url: &str,
    expected_sha256: &str,
    max_size: usize,
) -> Result<Vec<u8>, String> {
    let response = client.get(url).send()
        .map_err(|e| format!("download failed for {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("download returned an unsuccessful HTTP status for {url}: {e}"))?;
    if response.content_length().is_some_and(|length| length > max_size as u64) {
        return Err(format!("download exceeds the {max_size}-byte limit: {url}"));
    }
    let mut bytes = Vec::new();
    response.take(max_size as u64 + 1).read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read downloaded asset {url}: {e}"))?;
    if bytes.len() > max_size {
        return Err(format!("download exceeds the {max_size}-byte limit: {url}"));
    }
    verify_sha256(&bytes, expected_sha256, url)?;
    Ok(bytes)
}

fn verify_sha256(bytes: &[u8], expected: &str, label: &str) -> Result<(), String> {
    let actual = format!("{:x}", Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!("{label} SHA-256 mismatch: expected {expected}, received {actual}"));
    }
    Ok(())
}

fn verify_md5(bytes: &[u8], expected: &str, label: &str) -> Result<(), String> {
    let actual = format!("{:x}", Md5::digest(bytes));
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!("{label} MD5 mismatch: expected {expected}, received {actual}"));
    }
    Ok(())
}

fn ensure_directory(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = crate::validate_relative_path(relative)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!("native support path traverses a non-directory or symlink: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|e| format!("cannot create native support directory {}: {e}", current.display()))?;
            }
            Err(error) => return Err(format!("cannot inspect native support directory {}: {error}", current.display())),
        }
    }
    Ok(current)
}

fn write_asset(root: &Path, relative: &str, bytes: &[u8]) -> Result<(), String> {
    let relative_path = crate::validate_relative_path(relative)?;
    let root_metadata = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect native asset root {}: {e}", root.display()))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(format!("native asset root is not a real directory: {}", root.display()));
    }
    let parent_relative = relative_path.parent()
        .ok_or_else(|| format!("native asset path has no parent: {relative}"))?;
    let parent = if parent_relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        ensure_directory(root, &parent_relative.to_string_lossy())?
    };
    let filename = relative_path.file_name()
        .ok_or_else(|| format!("native asset path has no filename: {relative}"))?;
    let destination = parent.join(filename);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(format!("refusing to overwrite a non-regular native asset destination: {}", destination.display()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect native asset destination {}: {error}", destination.display())),
    }

    let temp = parent.join(format!(".{}.ferrum-{}.tmp", filename.to_string_lossy(), std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)
        .map_err(|e| format!("cannot create temporary native asset {}: {e}", temp.display()))?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write native asset {}: {error}", temp.display()));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, &destination) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot publish native asset {}: {error}", destination.display()));
    }
    Ok(())
}

fn extract_vc145_runtime(root: &Path, archive_bytes: &[u8]) -> Result<Vec<String>, String> {
    extract_vc145_runtime_into(root, "Binaries/Win64", archive_bytes)
}

fn extract_vc145_runtime_into(
    root: &Path,
    destination_directory: &str,
    archive_bytes: &[u8],
) -> Result<Vec<String>, String> {
    let destination_directory = if destination_directory.trim().is_empty() || destination_directory == "." {
        None
    } else {
        let relative = crate::validate_relative_path(destination_directory)?;
        ensure_directory(root, &relative.to_string_lossy())?;
        Some(relative)
    };
    let mut archive = ZipArchive::new(Cursor::new(archive_bytes))
        .map_err(|e| format!("cannot open verified VC145 runtime ZIP: {e}"))?;
    if archive.len() > MAX_VC145_ENTRIES {
        return Err(format!("VC145 runtime ZIP has too many entries: {}", archive.len()));
    }
    let mut total_uncompressed = 0u64;
    let mut installed = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)
            .map_err(|e| format!("cannot read VC145 runtime ZIP entry {index}: {e}"))?;
        if entry.is_dir() { continue; }
        if entry.unix_mode().is_some_and(|mode| (mode & 0o170000) == 0o120000) {
            return Err(format!("VC145 runtime ZIP contains a symbolic link: {}", entry.name()));
        }
        let relative = entry.name().replace('\\', "/");
        let safe = crate::validate_relative_path(&relative)
            .map_err(|e| format!("unsafe VC145 runtime path {}: {e}", entry.name()))?;
        if safe.components().count() != 1 || !safe.to_string_lossy().to_ascii_lowercase().ends_with(".dll") {
            return Err(format!("unexpected VC145 runtime entry; expected a root-level DLL: {}", entry.name()));
        }
        total_uncompressed = total_uncompressed.checked_add(entry.size())
            .ok_or("VC145 runtime uncompressed size overflow")?;
        if total_uncompressed > MAX_VC145_TOTAL_UNCOMPRESSED || entry.size() > MAX_ASSET_BYTES as u64 {
            return Err("VC145 runtime ZIP exceeds the uncompressed size limit".into());
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes)
            .map_err(|e| format!("cannot extract VC145 runtime file {}: {e}", entry.name()))?;
        if bytes.len() as u64 != entry.size() {
            return Err(format!("VC145 runtime file size mismatch: {}", entry.name()));
        }
        let destination = destination_directory.as_ref()
            .map(|directory| format!("{}/{}", directory.to_string_lossy(), safe.to_string_lossy()))
            .unwrap_or_else(|| safe.to_string_lossy().into_owned());
        write_asset(root, &destination, &bytes)?;
        installed.push(destination);
    }
    if installed.is_empty() {
        return Err("VC145 runtime ZIP contains no runtime DLLs".into());
    }
    installed.sort();
    installed.dedup();
    Ok(installed)
}

const MILAN_LAUNCHER_LATEST_API: &str =
    "https://api.github.com/repos/ME3Tweaks/LExASIs/releases?per_page=100";
const MILAN_LAUNCHER_PREFIX: &str = "LELMilanLauncher-v";

struct MilanLauncherReleaseAsset {
    version: String,
    asset_name: String,
    download_url: String,
    sha256: String,
}

fn fetch_latest_milan_launcher(client: &Client) -> Result<MilanLauncherReleaseAsset, String> {
    let response = client.get(MILAN_LAUNCHER_LATEST_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("cannot query the official Milan Launcher ASI releases: {e}"))?
        .error_for_status()
        .map_err(|e| format!("official Milan Launcher release query failed: {e}"))?;
    let body = response.text()
        .map_err(|e| format!("cannot read official Milan Launcher release metadata: {e}"))?;
    let releases: Vec<serde_json::Value> = serde_json::from_str(&body)
        .map_err(|e| format!("official Milan Launcher release metadata is invalid JSON: {e}"))?;
    let mut candidates = Vec::new();
    for release in releases {
        if release.get("draft").and_then(serde_json::Value::as_bool).unwrap_or(true)
            || release.get("prerelease").and_then(serde_json::Value::as_bool).unwrap_or(true) {
            continue;
        }
        let Some(tag) = release.get("tag_name").and_then(serde_json::Value::as_str) else { continue; };
        let Some(version) = tag.strip_prefix("MilanLauncher-v") else { continue; };
        if version.is_empty() || !version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        let Some(assets) = release.get("assets").and_then(serde_json::Value::as_array) else { continue; };
        let Some(asset) = assets.iter().find(|asset| {
            asset.get("name").and_then(serde_json::Value::as_str)
                .is_some_and(|name| name == format!("{MILAN_LAUNCHER_PREFIX}{version}.asi"))
        }) else { continue; };
        let Some(asset_name) = asset.get("name").and_then(serde_json::Value::as_str) else { continue; };
        let Some(download_url) = asset.get("browser_download_url").and_then(serde_json::Value::as_str) else { continue; };
        let Some(digest) = asset.get("digest").and_then(serde_json::Value::as_str) else { continue; };
        let Some(sha256) = digest.strip_prefix("sha256:") else { continue; };
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        if !download_url.starts_with("https://github.com/ME3Tweaks/LExASIs/releases/download/") { continue; }
        candidates.push(MilanLauncherReleaseAsset {
            version: version.to_owned(),
            asset_name: asset_name.to_owned(),
            download_url: download_url.to_owned(),
            sha256: sha256.to_ascii_lowercase(),
        });
    }
    candidates.into_iter().max_by(|left, right| compare_numeric_versions(&left.version, &right.version))
        .ok_or("no stable, digest-verified Milan Launcher ASI release was found".into())
}

fn remove_old_milan_launcher_asis(asi_dir: &Path, keep_name: &str) -> Result<Vec<String>, String> {
    let metadata = fs::symlink_metadata(asi_dir)
        .map_err(|e| format!("cannot inspect Milan Launcher ASI directory: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Milan Launcher ASI directory must be a real directory, not a symlink".into());
    }
    let mut removed = Vec::new();
    for entry in fs::read_dir(asi_dir)
        .map_err(|e| format!("cannot enumerate Milan Launcher ASI directory: {e}"))? {
        let entry = entry.map_err(|e| format!("cannot read Milan Launcher ASI directory entry: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == keep_name
            || !name.starts_with(MILAN_LAUNCHER_PREFIX)
            || !name.ends_with(".asi") {
            continue;
        }
        let metadata = entry.file_type()
            .map_err(|e| format!("cannot inspect managed Milan Launcher ASI {name}: {e}"))?;
        if metadata.is_symlink() || !metadata.is_file() {
            return Err(format!("refusing to remove a non-regular managed Milan Launcher ASI: {name}"));
        }
        fs::remove_file(entry.path())
            .map_err(|e| format!("cannot remove previous Milan Launcher ASI {name}: {e}"))?;
        removed.push(name);
    }
    removed.sort();
    Ok(removed)
}

/// Install the official Project Milan launcher integration into the sibling
/// Legendary Edition Launcher target. The ASI manager installs these items
/// into Launcher/, not into the LMP game's Binaries/Win64 directory:
/// Bink proxy + original DLL, VC145 runtime, and Launcher/ASI/*.asi.
pub fn validate_milan_launcher_target(launcher_root: &Path) -> Result<PathBuf, String> {
    let root = launcher_root.canonicalize()
        .map_err(|e| format!("cannot resolve Legendary Edition Launcher directory: {e}"))?;
    let metadata = fs::symlink_metadata(&root)
        .map_err(|e| format!("cannot inspect Legendary Edition Launcher directory: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Legendary Edition Launcher path must be a real directory, not a symlink".into());
    }
    for relative in [
        "MassEffectLauncher.exe",
        "Content/EulaUI.swf",
        "Content/click.wav",
        "Content/LauncherUI.swf",
        "Content/Xbox_ControllerIcons.swf",
        "Content/Sounds/mus_gui_menu_looping_quad.wav",
    ] {
        let path = root.join(relative);
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("selected Legendary Edition Launcher is missing {relative}: {e}"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("Legendary Edition Launcher requirement is not a regular file: {relative}"));
        }
    }
    Ok(root)
}

pub fn install_milan_launcher_support(launcher_root: &Path) -> Result<Vec<String>, String> {
    let root = validate_milan_launcher_target(launcher_root)?;
    ensure_directory(&root, "ASI")?;
    let client = download_client()?;
    let launcher_asi = fetch_latest_milan_launcher(&client)?;
    let launcher_asi_bytes = download_verified(
        &client, &launcher_asi.download_url, &launcher_asi.sha256, MAX_ASSET_BYTES
    )?;
    let bink_proxy = download_verified(&client, BINK_PROXY_URL, BINK_PROXY_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&bink_proxy, BINK_PROXY_MD5, "ME3Tweaks Launcher Bink ASI loader")?;
    let bink_original = download_verified(&client, BINK_ENHANCED_URL, BINK_ENHANCED_SHA256, MAX_ASSET_BYTES)?;
    let vc145 = download_verified(&client, VC145_URL, VC145_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&vc145, VC145_MD5, "ME3Tweaks VC145 runtime archive")?;

    let mut installed = extract_vc145_runtime_into(&root, ".", &vc145)?;
    write_asset(&root, "bink2w64.dll", &bink_proxy)?;
    write_asset(&root, "bink2w64_original.dll", &bink_original)?;
    let asi_path = format!("ASI/{}", launcher_asi.asset_name);
    write_asset(&root, &asi_path, &launcher_asi_bytes)?;
    let removed_old = remove_old_milan_launcher_asis(&root.join("ASI"), &launcher_asi.asset_name)?;
    installed.extend([
        "bink2w64.dll".to_owned(),
        "bink2w64_original.dll".to_owned(),
        asi_path,
    ]);
    installed.extend(removed_old.into_iter().map(|name| format!("ASI/{name}")));
    installed.sort();
    installed.dedup();
    Ok(installed)
}


#[derive(Debug, Clone, serde::Serialize)]
pub struct MilanLauncherUpdateCheck {
    pub status: String,
    pub installed_version: Option<String>,
    pub latest_version: String,
    pub update_available: bool,
    pub installed_sha256: Option<String>,
    pub latest_sha256: String,
    pub dependencies_valid: bool,
    pub dependency_problems: Vec<String>,
    pub asset_name: String,
    pub explanation: String,
}

fn inspect_installed_milan_launcher(root: &Path) -> Result<(Option<String>, Option<String>), String> {
    let asi_dir = root.join("ASI");
    let metadata = match fs::symlink_metadata(&asi_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(error) => return Err(format!("cannot inspect Milan Launcher ASI directory: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Milan Launcher ASI directory must be a real directory, not a symlink".into());
    }
    let mut installed: Option<(String, PathBuf)> = None;
    for entry in fs::read_dir(&asi_dir)
        .map_err(|error| format!("cannot enumerate Milan Launcher ASI directory: {error}"))? {
        let entry = entry.map_err(|error| format!("cannot read Milan Launcher ASI entry: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name.strip_prefix(MILAN_LAUNCHER_PREFIX).and_then(|value| value.strip_suffix(".asi")) else {
            continue;
        };
        if version.is_empty() || !version.split('.').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())) {
            continue;
        }
        let metadata = entry.file_type()
            .map_err(|error| format!("cannot inspect Milan Launcher ASI {name}: {error}"))?;
        if metadata.is_symlink() || !metadata.is_file() {
            return Err(format!("refusing to inspect a non-regular Milan Launcher ASI: {name}"));
        }
        if installed.as_ref().is_none_or(|(current, _)| compare_numeric_versions(version, current).is_gt()) {
            installed = Some((version.to_owned(), entry.path()));
        }
    }
    if let Some((version, path)) = installed {
        let bytes = fs::read(&path)
            .map_err(|error| format!("cannot read installed Milan Launcher ASI {}: {error}", path.display()))?;
        Ok((Some(version), Some(format!("{:x}", Sha256::digest(&bytes)))))
    } else {
        Ok((None, None))
    }
}

fn inspect_milan_launcher_dependencies(root: &Path) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    for (relative, expected_sha256) in [
        ("bink2w64.dll", BINK_PROXY_SHA256),
        ("bink2w64_original.dll", BINK_ENHANCED_SHA256),
    ] {
        let path = root.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(format!("Milan Launcher dependency is not a regular file: {relative}"));
            }
            Ok(_) => {
                let bytes = fs::read(&path)
                    .map_err(|error| format!("cannot read Milan Launcher dependency {relative}: {error}"))?;
                let actual = format!("{:x}", Sha256::digest(&bytes));
                if !actual.eq_ignore_ascii_case(expected_sha256) {
                    problems.push(format!("{relative} does not match the verified ME3Tweaks build"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                problems.push(format!("{relative} is missing"));
            }
            Err(error) => return Err(format!("cannot inspect Milan Launcher dependency {relative}: {error}")),
        }
    }
    for relative in ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll", "concrt140.dll"] {
        let path = root.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(format!("Milan Launcher runtime dependency is not a regular file: {relative}"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                problems.push(format!("{relative} is missing"));
            }
            Err(error) => return Err(format!("cannot inspect Milan Launcher runtime dependency {relative}: {error}")),
        }
    }
    Ok(problems)
}

/// Check the official Milan Launcher ASI release and the managed Bink/VC145
/// dependencies in the separate Legendary Edition Launcher directory.
pub fn check_milan_launcher_update(launcher_root: &Path) -> Result<MilanLauncherUpdateCheck, String> {
    let root = validate_milan_launcher_target(launcher_root)?;
    let (installed_version, installed_sha256) = inspect_installed_milan_launcher(&root)?;
    let dependency_problems = inspect_milan_launcher_dependencies(&root)?;
    let client = download_client()?;
    let latest = fetch_latest_milan_launcher(&client)?;
    let same_version_hash_changed = installed_version.as_deref() == Some(latest.version.as_str())
        && installed_sha256.as_deref() != Some(latest.sha256.as_str());
    let asi_update_available = installed_version.as_deref().is_none_or(|version| {
        compare_numeric_versions(version, &latest.version).is_lt()
    }) || same_version_hash_changed;
    let update_available = asi_update_available || !dependency_problems.is_empty();
    let status = if installed_version.is_none() {
        "missing"
    } else if update_available {
        "update_available"
    } else {
        "up_to_date"
    };
    let explanation = if installed_version.is_none() {
        "No managed Milan Launcher ASI was found. The latest official ASI and its verified dependencies can be installed.".to_owned()
    } else if same_version_hash_changed {
        "The installed Milan Launcher ASI version matches the latest release tag, but its SHA-256 differs. A verified replacement is available.".to_owned()
    } else if asi_update_available && !dependency_problems.is_empty() {
        format!("A newer Milan Launcher ASI is available; {} managed launcher dependency issue(s) were also found.", dependency_problems.len())
    } else if asi_update_available {
        "A newer official Milan Launcher ASI release is available.".to_owned()
    } else if !dependency_problems.is_empty() {
        format!("The Milan Launcher ASI is current, but {} managed launcher dependency issue(s) need repair.", dependency_problems.len())
    } else {
        "The installed Milan Launcher ASI and its managed Bink/VC145 dependencies match the expected release.".to_owned()
    };
    Ok(MilanLauncherUpdateCheck {
        status: status.into(),
        installed_version,
        latest_version: latest.version,
        update_available,
        installed_sha256,
        latest_sha256: latest.sha256,
        dependencies_valid: dependency_problems.is_empty(),
        dependency_problems,
        asset_name: latest.asset_name,
        explanation,
    })
}

fn snapshot_launcher_files(root: &Path, paths: &[String]) -> Result<Vec<(String, Option<Vec<u8>>)>, String> {
    let mut snapshots = Vec::with_capacity(paths.len());
    for relative in paths {
        let safe = crate::validate_relative_path(relative)
            .map_err(|error| format!("unsafe managed Milan Launcher path {relative}: {error}"))?;
        let path = root.join(safe);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(format!("refusing to replace a non-regular Milan Launcher file: {relative}"));
            }
            Ok(_) => snapshots.push((relative.clone(), Some(fs::read(&path)
                .map_err(|error| format!("cannot back up Milan Launcher file {relative}: {error}"))?))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => snapshots.push((relative.clone(), None)),
            Err(error) => return Err(format!("cannot inspect Milan Launcher file {relative}: {error}")),
        }
    }
    Ok(snapshots)
}

fn rollback_launcher_files(root: &Path, snapshots: &[(String, Option<Vec<u8>>)]) -> Vec<String> {
    let mut failures = Vec::new();
    for (relative, previous) in snapshots.iter().rev() {
        let path = root.join(relative);
        let result = match previous {
            Some(bytes) => write_asset(root, relative, bytes),
            None => match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                    Err(format!("refusing to remove non-regular rollback target {}", path.display()))
                }
                Ok(_) => fs::remove_file(&path)
                    .map_err(|error| format!("cannot remove newly installed file {}: {error}", path.display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("cannot inspect rollback target {}: {error}", path.display())),
            },
        };
        if let Err(error) = result {
            failures.push(error);
        }
    }
    failures
}

/// Installs the latest official Milan Launcher ASI and its required Bink and
/// VC145 runtime files. Every affected file is snapshotted first; a failed
/// publication restores the prior managed files and never removes unrelated ASIs.
pub fn apply_milan_launcher_update(launcher_root: &Path) -> Result<MilanLauncherUpdateCheck, String> {
    let root = validate_milan_launcher_target(launcher_root)?;
    let client = download_client()?;
    let latest = fetch_latest_milan_launcher(&client)?;
    let launcher_asi_bytes = download_verified(
        &client, &latest.download_url, &latest.sha256, MAX_ASSET_BYTES
    )?;
    let bink_proxy = download_verified(&client, BINK_PROXY_URL, BINK_PROXY_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&bink_proxy, BINK_PROXY_MD5, "ME3Tweaks Launcher Bink ASI loader")?;
    let bink_original = download_verified(&client, BINK_ENHANCED_URL, BINK_ENHANCED_SHA256, MAX_ASSET_BYTES)?;
    let vc145 = download_verified(&client, VC145_URL, VC145_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&vc145, VC145_MD5, "ME3Tweaks VC145 runtime archive")?;

    let mut stage_name = None;
    for attempt in 0..100u32 {
        let candidate = format!(".ferrum-milan-launcher-stage-{}-{attempt}", std::process::id());
        let path = root.join(&candidate);
        match fs::create_dir(&path) {
            Ok(()) => { stage_name = Some(candidate); break; }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("cannot create Milan Launcher update staging directory: {error}")),
        }
    }
    let stage_name = stage_name.ok_or("could not allocate a unique Milan Launcher update staging directory")?;
    let stage_root = root.join(&stage_name);
    let stage_result = (|| -> Result<Vec<String>, String> {
        let mut staged = extract_vc145_runtime_into(&stage_root, ".", &vc145)?;
        write_asset(&stage_root, "bink2w64.dll", &bink_proxy)?;
        write_asset(&stage_root, "bink2w64_original.dll", &bink_original)?;
        let asi_relative = format!("ASI/{}", latest.asset_name);
        write_asset(&stage_root, &asi_relative, &launcher_asi_bytes)?;
        staged.extend([
            "bink2w64.dll".to_owned(),
            "bink2w64_original.dll".to_owned(),
            asi_relative,
        ]);
        staged.sort();
        staged.dedup();
        Ok(staged)
    })();
    let staged_paths = match stage_result {
        Ok(paths) => paths,
        Err(error) => {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(error);
        }
    };

    let asi_dir = root.join("ASI");
    let mut affected_paths = staged_paths.clone();
    match fs::symlink_metadata(&asi_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                let _ = fs::remove_dir_all(&stage_root);
                return Err("Milan Launcher ASI directory must be a real directory, not a symlink".into());
            }
            let entries = match fs::read_dir(&asi_dir) {
                Ok(entries) => entries,
                Err(error) => {
                    let _ = fs::remove_dir_all(&stage_root);
                    return Err(format!("cannot enumerate Milan Launcher ASI directory: {error}"));
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        let _ = fs::remove_dir_all(&stage_root);
                        return Err(format!("cannot read Milan Launcher ASI entry: {error}"));
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(MILAN_LAUNCHER_PREFIX) && name.ends_with(".asi") && name != latest.asset_name {
                    affected_paths.push(format!("ASI/{name}"));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(format!("cannot inspect Milan Launcher ASI directory: {error}"));
        }
    }
    affected_paths.sort();
    affected_paths.dedup();
    let snapshots = match snapshot_launcher_files(&root, &affected_paths) {
        Ok(snapshots) => snapshots,
        Err(error) => {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(error);
        }
    };

    let publish_result = (|| -> Result<(), String> {
        for relative in &staged_paths {
            let staged_file = stage_root.join(relative);
            let bytes = fs::read(&staged_file)
                .map_err(|error| format!("cannot read staged Milan Launcher file {relative}: {error}"))?;
            write_asset(&root, relative, &bytes)?;
        }
        for relative in &affected_paths {
            if !relative.starts_with("ASI/") || relative == &format!("ASI/{}", latest.asset_name) {
                continue;
            }
            let path = root.join(relative);
            fs::remove_file(&path)
                .map_err(|error| format!("cannot remove previous managed Milan Launcher ASI {relative}: {error}"))?;
        }
        Ok(())
    })();
    if let Err(error) = publish_result {
        let rollback_failures = rollback_launcher_files(&root, &snapshots);
        let _ = fs::remove_dir_all(&stage_root);
        return if rollback_failures.is_empty() {
            Err(format!("Milan Launcher update failed and the prior files were restored: {error}"))
        } else {
            Err(format!("Milan Launcher update failed: {error}; rollback also reported: {}", rollback_failures.join("; ")))
        };
    }
    let cleanup_warning = fs::remove_dir_all(&stage_root).err()
        .map(|error| format!("Milan Launcher was updated, but temporary staging cleanup failed: {error}"));
    let (installed_version, installed_sha256) = inspect_installed_milan_launcher(&root)?;
    let dependency_problems = inspect_milan_launcher_dependencies(&root)?;
    Ok(MilanLauncherUpdateCheck {
        status: "updated".into(),
        installed_version,
        latest_version: latest.version,
        update_available: !dependency_problems.is_empty(),
        installed_sha256,
        latest_sha256: latest.sha256,
        dependencies_valid: dependency_problems.is_empty(),
        dependency_problems,
        asset_name: latest.asset_name,
        explanation: cleanup_warning.unwrap_or_else(|| {
            "The latest official Milan Launcher ASI and verified Bink/VC145 dependencies were installed. Unrelated ASI plugins were preserved.".into()
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_only_previous_managed_milan_launcher_asis() {
        let root = std::env::temp_dir().join(format!("ferrum-milan-launcher-asi-{}", std::process::id()));
        let asi_dir = root.join("ASI");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&asi_dir).unwrap();
        fs::write(asi_dir.join("LELMilanLauncher-v1.0.asi"), b"old").unwrap();
        fs::write(asi_dir.join("OtherPlugin.asi"), b"keep").unwrap();
        fs::write(asi_dir.join("LELMilanLauncher-v2.0.asi"), b"latest").unwrap();

        let removed = remove_old_milan_launcher_asis(&asi_dir, "LELMilanLauncher-v2.0.asi").unwrap();
        assert_eq!(removed, vec!["LELMilanLauncher-v1.0.asi"]);
        assert!(!asi_dir.join("LELMilanLauncher-v1.0.asi").exists());
        assert!(asi_dir.join("LELMilanLauncher-v2.0.asi").is_file());
        assert!(asi_dir.join("OtherPlugin.asi").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extracts_vc145_runtime_into_launcher_root() {
        let root = std::env::temp_dir().join(format!("ferrum-vc145-launcher-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let mut archive_bytes = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut archive_bytes);
            writer.start_file("vcruntime140.dll", zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut writer, b"vc-runtime").unwrap();
            writer.finish().unwrap();
        }

        let installed = extract_vc145_runtime_into(&root, ".", archive_bytes.get_ref()).unwrap();
        assert_eq!(installed, vec!["vcruntime140.dll"]);
        assert_eq!(fs::read(root.join("vcruntime140.dll")).unwrap(), b"vc-runtime");
        fs::remove_dir_all(root).unwrap();
    }


    #[test]
    fn installed_milan_launcher_detection_uses_numeric_version_order_and_hashes_asset() {
        let root = std::env::temp_dir().join(format!("ferrum-milan-launcher-detect-{}", std::process::id()));
        let asi_dir = root.join("ASI");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&asi_dir).unwrap();
        fs::write(asi_dir.join("LELMilanLauncher-v2.9.asi"), b"older").unwrap();
        fs::write(asi_dir.join("LELMilanLauncher-v2.10.asi"), b"newer").unwrap();
        fs::write(asi_dir.join("OtherPlugin.asi"), b"unmanaged").unwrap();

        let (version, digest) = inspect_installed_milan_launcher(&root).unwrap();
        assert_eq!(version.as_deref(), Some("2.10"));
        let expected_digest = format!("{:x}", Sha256::digest(b"newer"));
        assert_eq!(digest.as_deref(), Some(expected_digest.as_str()));
        assert!(asi_dir.join("OtherPlugin.asi").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_dependency_check_reports_missing_managed_files() {
        let root = std::env::temp_dir().join(format!("ferrum-milan-launcher-deps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let problems = inspect_milan_launcher_dependencies(&root).unwrap();
        assert_eq!(problems.len(), 6);
        assert!(problems.iter().any(|problem| problem.contains("bink2w64.dll")));
        assert!(problems.iter().any(|problem| problem.contains("vcruntime140.dll")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_update_rollback_restores_replaced_files_and_removes_new_files() {
        let root = std::env::temp_dir().join(format!("ferrum-milan-launcher-rollback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("ASI")).unwrap();
        fs::write(root.join("bink2w64.dll"), b"original-proxy").unwrap();
        let affected = vec!["bink2w64.dll".to_owned(), "ASI/LELMilanLauncher-v2.0.asi".to_owned()];
        let snapshots = snapshot_launcher_files(&root, &affected).unwrap();

        write_asset(&root, "bink2w64.dll", b"replacement-proxy").unwrap();
        write_asset(&root, "ASI/LELMilanLauncher-v2.0.asi", b"new-launcher").unwrap();
        assert!(root.join("ASI/LELMilanLauncher-v2.0.asi").is_file());

        let failures = rollback_launcher_files(&root, &snapshots);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(fs::read(root.join("bink2w64.dll")).unwrap(), b"original-proxy");
        assert!(!root.join("ASI/LELMilanLauncher-v2.0.asi").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn launcher_dependency_inspection_rejects_symlinked_files() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("ferrum-milan-launcher-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let outside = root.parent().unwrap().join(format!("ferrum-outside-{}.dll", std::process::id()));
        fs::write(&outside, b"outside").unwrap();
        symlink(&outside, root.join("bink2w64.dll")).unwrap();

        assert!(inspect_milan_launcher_dependencies(&root).is_err());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_file(outside).unwrap();
    }

    #[test]
    fn official_me3tweaks_native_assets_match_pinned_hashes_in_ci() {
        let Ok(proxy_path) = std::env::var("FERRUM_TEST_BINK_PROXY_PATH") else { return; };
        let enhanced_path = std::env::var("FERRUM_TEST_BINK_ENHANCED_PATH").unwrap();
        let milan_host_path = std::env::var("FERRUM_TEST_MILAN_HOST_PATH").unwrap();
        let vc145_path = std::env::var("FERRUM_TEST_VC145_PATH").unwrap();

        let proxy = fs::read(proxy_path).unwrap();
        let enhanced = fs::read(enhanced_path).unwrap();
        let milan_host = fs::read(milan_host_path).unwrap();
        let vc145 = fs::read(vc145_path).unwrap();
        verify_sha256(&proxy, BINK_PROXY_SHA256, "Bink proxy").unwrap();
        verify_md5(&proxy, BINK_PROXY_MD5, "Bink proxy").unwrap();
        verify_sha256(&enhanced, BINK_ENHANCED_SHA256, "enhanced Bink").unwrap();
        verify_sha256(&milan_host, "eb5fd3a1dd90a43e62dc6f58468f0ae01f9e2e538f08e55ccd00858810064927", "MilanHost v25.0 ASI").unwrap();
        verify_sha256(&vc145, VC145_SHA256, "VC145 runtime").unwrap();
        verify_md5(&vc145, VC145_MD5, "VC145 runtime").unwrap();

        let root = std::env::temp_dir().join(format!("ferrum-real-vc145-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let installed = extract_vc145_runtime(&root, &vc145).unwrap();
        assert!(installed.len() >= 20, "expected the full VC145 runtime set, found {}", installed.len());
        for required in ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll", "concrt140.dll"] {
            assert!(root.join("Binaries/Win64").join(required).is_file(), "missing {required}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn asset_hash_verification_rejects_modified_content() {
        let bytes = b"official asset";
        let expected = format!("{:x}", Sha256::digest(bytes));
        assert!(verify_sha256(bytes, &expected, "fixture").is_ok());
        assert!(verify_sha256(b"modified", &expected, "fixture").is_err());
    }

    #[test]
    fn asset_md5_verification_matches_upstream_hash_format() {
        let bytes = b"official asset";
        let expected = format!("{:x}", Md5::digest(bytes));
        assert!(verify_md5(bytes, &expected, "fixture").is_ok());
        assert!(verify_md5(b"modified", &expected, "fixture").is_err());
    }

    #[test]
    fn extracts_only_safe_root_level_vc_runtime_dlls() {
        use zip::write::SimpleFileOptions;
        let root = std::env::temp_dir().join(format!("ferrum-vc145-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("vcruntime140.dll", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"runtime").unwrap();
        writer.start_file("msvcp140.dll", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"cpp runtime").unwrap();
        let bytes = writer.finish().unwrap().into_inner();

        let installed = extract_vc145_runtime(&root, &bytes).unwrap();
        assert_eq!(installed.len(), 2);
        assert_eq!(fs::read(root.join("Binaries/Win64/vcruntime140.dll")).unwrap(), b"runtime");
        assert_eq!(fs::read(root.join("Binaries/Win64/msvcp140.dll")).unwrap(), b"cpp runtime");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_vc_runtime_zip_path_traversal() {
        use zip::write::SimpleFileOptions;
        let root = std::env::temp_dir().join(format!("ferrum-vc145-traversal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("../outside.dll", SimpleFileOptions::default()).unwrap();
        writer.write_all(b"bad").unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        assert!(extract_vc145_runtime(&root, &bytes).is_err());
        assert!(!root.parent().unwrap().join("outside.dll").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn writes_verified_asset_only_beneath_staging_root() {
        let root = std::env::temp_dir().join(format!("ferrum-native-assets-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        write_asset(&root, "Binaries/Win64/ASI/example.asi", b"verified").unwrap();
        assert_eq!(fs::read(root.join("Binaries/Win64/ASI/example.asi")).unwrap(), b"verified");
        fs::remove_dir_all(root).unwrap();
    }
}
