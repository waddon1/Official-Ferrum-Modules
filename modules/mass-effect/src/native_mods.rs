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
const MILAN_HOST_URL: &str = "https://github.com/ME3Tweaks/MilanClientServer/releases/download/MilanHost-v25.0/LMPMilanHost-v25.0.asi";
const MILAN_HOST_SHA256: &str = "eb5fd3a1dd90a43e62dc6f58468f0ae01f9e2e538f08e55ccd00858810064927";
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

    let milan_host = download_verified(&client, MILAN_HOST_URL, MILAN_HOST_SHA256, MAX_ASSET_BYTES)?;
    let vc145 = download_verified(&client, VC145_URL, VC145_SHA256, MAX_ASSET_BYTES)?;
    verify_md5(&vc145, VC145_MD5, "ME3Tweaks VC145 runtime archive")?;

    let mut installed = extract_vc145_runtime(&root, &vc145)?;
    write_asset(&root, "Binaries/Win64/ASI/LMPMilanHost-v25.0.asi", &milan_host)?;
    installed.push("Binaries/Win64/ASI/LMPMilanHost-v25.0.asi".to_owned());
    installed.sort();
    installed.dedup();
    Ok(installed)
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
    let parent_relative = relative_path.parent()
        .ok_or_else(|| format!("native asset path has no parent: {relative}"))?;
    let parent = ensure_directory(root, &parent_relative.to_string_lossy())?;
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
        let destination = format!("Binaries/Win64/{}", safe.to_string_lossy());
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

#[cfg(test)]
mod tests {
    use super::*;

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
        verify_sha256(&milan_host, MILAN_HOST_SHA256, "MilanHost ASI").unwrap();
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
