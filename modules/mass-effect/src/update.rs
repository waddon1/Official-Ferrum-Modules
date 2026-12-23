//! Manifest-driven, SHA-256 verified incremental update planning and application.
//!
//! Release metadata and payload transport are supplied by Ferrum Core. This module
//! deliberately does not fetch remote manifests or apply updates during detection.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub product: String,
    pub from_version: String,
    pub to_version: String,
    pub files: Vec<UpdateFile>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct UpdateFile {
    pub path: String,
    pub source_sha256: Option<String>,
    pub target_sha256: String,
    pub payload_path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UpdateFileStatus {
    pub path: String,
    pub state: String,
    pub installed_sha256: Option<String>,
    pub expected_sha256: Option<String>,
    pub download_size: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UpdateCheck {
    pub status: String,
    pub installed_version: String,
    pub target_version: String,
    pub changed_files: usize,
    pub download_size: u64,
    pub files: Vec<UpdateFileStatus>,
    pub explanation: String,
}

fn rollback_files(committed: &[(PathBuf, Option<PathBuf>)]) {
    for (target, backup) in committed.iter().rev() {
        if let Some(backup) = backup {
            let _ = fs::copy(backup, target);
        } else {
            let _ = fs::remove_file(target);
        }
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn digest(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("hash target must be a regular non-symlink file".into());
    }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn checked_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let rel = crate::validate_relative_path(relative)?;
    let root = root.canonicalize().map_err(|e| format!("cannot resolve root: {e}"))?;
    let mut current = root.clone();
    for component in rel.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("symbolic link in update path: {}", current.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect {}: {e}", current.display())),
        }
    }
    if !current.starts_with(&root) {
        return Err("update path escapes installation root".into());
    }
    Ok(current)
}

pub fn parse_manifest(json_text: &str) -> Result<UpdateManifest, String> {
    let manifest: UpdateManifest = serde_json::from_str(json_text)
        .map_err(|e| format!("invalid update manifest: {e}"))?;
    if manifest.schema_version != 1 || manifest.product != "mass-effect-legendary-edition-multiplayer" {
        return Err("unsupported update manifest schema or product".into());
    }
    if manifest.from_version.trim().is_empty() || manifest.to_version.trim().is_empty()
        || manifest.from_version == manifest.to_version || manifest.files.is_empty()
    {
        return Err("manifest must describe a non-empty version transition and file list".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for file in &manifest.files {
        crate::validate_relative_path(&file.path)?;
        crate::validate_relative_path(&file.payload_path)?;
        if !seen.insert(file.path.clone()) {
            return Err(format!("duplicate update target: {}", file.path));
        }
        if file.path == ".ferrum-lmp-version" {
            return Err("the Ferrum-managed version marker is reserved".into());
        }
        if !valid_sha256(&file.target_sha256)
            || file.source_sha256.as_deref().is_some_and(|h| !valid_sha256(h))
        {
            return Err(format!("invalid SHA-256 in update entry: {}", file.path));
        }
    }
    Ok(manifest)
}

/// Read-only check. The caller supplies the installed version obtained from
/// trusted LMP installation metadata; this function never guesses it.
pub fn detect_update(root: &Path, installed_version: &str, manifest_json: &str) -> Result<UpdateCheck, String> {
    let manifest = parse_manifest(manifest_json)?;
    if installed_version != manifest.from_version && installed_version != manifest.to_version {
        return Ok(UpdateCheck {
            status: "unsupported_update_path".into(),
            installed_version: installed_version.into(),
            target_version: manifest.to_version,
            changed_files: manifest.files.len(),
            download_size: manifest.files.iter().fold(0u64, |total, file| total.saturating_add(file.size)),
            files: Vec::new(),
            explanation: "This release does not provide a direct update path from the installed version. No files were changed.".into(),
        });
    }
    if installed_version == manifest.to_version {
        return Ok(UpdateCheck {
            status: "up_to_date".into(),
            installed_version: installed_version.into(),
            target_version: manifest.to_version,
            changed_files: 0,
            download_size: 0,
            files: Vec::new(),
            explanation: "The installation already reports the target release version.".into(),
        });
    }

    let mut statuses = Vec::with_capacity(manifest.files.len());
    let mut needs_repair = false;
    for entry in &manifest.files {
        let target = checked_path(root, &entry.path)?;
        let target_exists = target.exists();
        let actual = if target_exists { digest(&target).ok() } else { None };
        let state = match (&entry.source_sha256, target_exists, &actual) {
            (Some(expected), true, Some(found)) if expected.eq_ignore_ascii_case(found) => "replace",
            (None, false, None) => "add",
            (Some(_), false, None) => { needs_repair = true; "missing_source" },
            (Some(_), true, _) => { needs_repair = true; "modified_source" },
            (None, true, _) => { needs_repair = true; "unexpected_existing_file" },
            _ => { needs_repair = true; "modified_source" },
        };
        statuses.push(UpdateFileStatus {
            path: entry.path.clone(),
            state: state.into(),
            installed_sha256: actual,
            expected_sha256: entry.source_sha256.clone(),
            download_size: entry.size,
        });
    }
    let size = manifest.files.iter().map(|f| f.size).sum();
    Ok(UpdateCheck {
        status: if needs_repair { "needs_repair".into() } else { "update_available".into() },
        installed_version: installed_version.into(),
        target_version: manifest.to_version,
        changed_files: manifest.files.len(),
        download_size: size,
        files: statuses,
        explanation: if needs_repair {
            "The installed files do not match the expected source release. A normal incremental update is unsafe; repair or a full reinstall is required. No files were changed.".into()
        } else {
            "A verified incremental update is available. Detection is read-only; applying it requires explicit user approval.".into()
        },
    })
}

/// Applies a previously reviewed update only when approved is true.
/// Payload files must already be downloaded into payload_root.
pub fn apply_update(
    root: &Path,
    payload_root: &Path,
    installed_version: &str,
    manifest_json: &str,
    approved: bool,
) -> Result<UpdateCheck, String> {
    if !approved {
        return Err("update application requires explicit user approval".into());
    }
    let manifest = parse_manifest(manifest_json)?;
    if installed_version != manifest.from_version {
        return Err("installed version no longer matches the update manifest; recheck before applying".into());
    }
    let check = detect_update(root, installed_version, manifest_json)?;
    if check.status != "update_available" {
        return Err(format!("update cannot be applied: {}", check.status));
    }

    let root = root.canonicalize().map_err(|e| format!("cannot resolve installation root: {e}"))?;
    let payload_root = payload_root.canonicalize().map_err(|e| format!("cannot resolve payload directory: {e}"))?;
    if !payload_root.is_dir() { return Err("payload root must be a directory".into()); }

    // Verify every payload and prepare replacement files before touching the install.
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let transaction = std::env::temp_dir().join(format!("ferrum-lmp-update-{nonce}"));
    fs::create_dir(&transaction).map_err(|e| format!("cannot create update transaction: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&transaction, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot secure update transaction directory: {e}"))?;
    }
    let mut staged_paths: Vec<PathBuf> = Vec::new();
    let marker_tmp = root.join(format!(".ferrum-lmp-version-{nonce}.new"));
    let result = (|| -> Result<(), String> {
        let mut prepared = Vec::new();
        for (index, entry) in manifest.files.iter().enumerate() {
            let payload = checked_path(&payload_root, &entry.payload_path)?;
            let payload_hash = digest(&payload)?;
            let payload_size = fs::metadata(&payload).map_err(|e| e.to_string())?.len();
            if payload_size != entry.size {
                return Err(format!("payload size mismatch for {}", entry.path));
            }
            if !payload_hash.eq_ignore_ascii_case(&entry.target_sha256) {
                return Err(format!("payload hash mismatch for {}", entry.path));
            }
            let target = checked_path(&root, &entry.path)?;
            let parent = target.parent().ok_or("update target has no parent directory")?;
            if !parent.is_dir() { return Err(format!("target directory does not exist: {}", parent.display())); }
            let staged = parent.join(format!(".ferrum-update-{nonce}-{index}.new"));
            let mut input = File::open(&payload).map_err(|e| e.to_string())?;
            let mut output = OpenOptions::new().write(true).create_new(true).open(&staged).map_err(|e| e.to_string())?;
            staged_paths.push(staged.clone());
            std::io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
            if let Ok(metadata) = fs::metadata(&target) {
                fs::set_permissions(&staged, metadata.permissions()).map_err(|e| e.to_string())?;
            }
            output.sync_all().map_err(|e| e.to_string())?;
            if digest(&staged)?.to_ascii_lowercase() != entry.target_sha256.to_ascii_lowercase() {
                return Err(format!("staged payload verification failed for {}", entry.path));
            }
            prepared.push((target, staged, transaction.join(format!("{index}.bak"))));
        }

        let mut committed: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        for ((target, staged, backup), entry) in prepared.iter().zip(&manifest.files) {
            let had_original = target.exists();
            match (&entry.source_sha256, had_original) {
                (Some(expected), true) => {
                    let current = match digest(target) {
                        Ok(hash) => hash,
                        Err(error) => {
                            rollback_files(&committed);
                            return Err(format!("cannot revalidate {}: {error}", target.display()));
                        }
                    };
                    if !current.eq_ignore_ascii_case(expected) {
                        rollback_files(&committed);
                        return Err(format!("installed file changed during update preparation: {}", target.display()));
                    }
                }
                (None, false) => {}
                _ => {
                    rollback_files(&committed);
                    return Err(format!("installed file state changed during update preparation: {}", target.display()));
                }
            }
            if had_original {
                if let Err(error) = fs::copy(target, backup) {
                    rollback_files(&committed);
                    return Err(format!("cannot back up {}: {error}; previous files were rolled back", target.display()));
                }
            }
            if let Err(error) = fs::rename(staged, target) {
                if had_original { let _ = fs::copy(backup, target); }
                rollback_files(&committed);
                return Err(format!("cannot install {}: {error}; previous files were rolled back where possible", target.display()));
            }
            committed.push((target.clone(), if had_original { Some(backup.clone()) } else { None }));
        }

        // Persist the release marker only after all payload files are installed.
        let marker = root.join(".ferrum-lmp-version");
        if fs::symlink_metadata(&marker).is_ok_and(|m| m.file_type().is_symlink()) {
            rollback_files(&committed);
            return Err("Ferrum version marker must not be a symbolic link".into());
        }
        let marker_write = (|| -> Result<(), String> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&marker_tmp)
                .map_err(|e| format!("cannot create release marker staging file: {e}"))?;
            use std::io::Write;
            file.write_all(format!("{}\n", manifest.to_version).as_bytes()).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())
        })();
        if let Err(error) = marker_write {
            rollback_files(&committed);
            return Err(format!("cannot stage release marker: {error}"));
        }
        let marker_backup = transaction.join("version.bak");
        let had_marker = marker.exists();
        if had_marker {
            if let Err(error) = fs::copy(&marker, &marker_backup) {
                rollback_files(&committed);
                return Err(format!("cannot back up release marker: {error}"));
            }
        }
        if let Err(error) = fs::rename(&marker_tmp, &marker) {
            if had_marker { let _ = fs::copy(&marker_backup, &marker); }
            rollback_files(&committed);
            return Err(format!("cannot write release marker: {error}; updated files were rolled back"));
        }
        Ok(())
    })();
    for staged in staged_paths { let _ = fs::remove_file(staged); }
    let _ = fs::remove_file(marker_tmp);
    let _ = fs::remove_dir_all(&transaction);
    result?;
    detect_update(&root, &manifest.to_version, &serde_json::to_string(&manifest).map_err(|e| e.to_string())?)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("ferrum-update-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn manifest(old: &[u8], new: &[u8]) -> String {
        serde_json::json!({
            "schema_version": 1,
            "product": "mass-effect-legendary-edition-multiplayer",
            "from_version": "1.0",
            "to_version": "1.1",
            "files": [{
                "path": "BioGame/test.bin",
                "source_sha256": sha(old),
                "target_sha256": sha(new),
                "payload_path": "files/test.bin",
                "size": new.len()
            }]
        }).to_string()
    }

    #[test]
    fn detects_incremental_update_without_modifying_install() {
        let root = temp_dir("detect");
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/test.bin"), b"old").unwrap();
        let result = detect_update(&root, "1.0", &manifest(b"old", b"new")).unwrap();
        assert_eq!(result.status, "update_available");
        assert_eq!(result.changed_files, 1);
        assert_eq!(fs::read(root.join("BioGame/test.bin")).unwrap(), b"old");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn modified_source_requires_repair_instead_of_incremental_update() {
        let root = temp_dir("repair");
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/test.bin"), b"user-modified").unwrap();
        let result = detect_update(&root, "1.0", &manifest(b"old", b"new")).unwrap();
        assert_eq!(result.status, "needs_repair");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn applies_only_approved_hash_verified_payloads() {
        let root = temp_dir("apply");
        let payload = temp_dir("payload");
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::create_dir_all(payload.join("files")).unwrap();
        fs::write(root.join("BioGame/test.bin"), b"old").unwrap();
        fs::write(payload.join("files/test.bin"), b"new").unwrap();
        let json = manifest(b"old", b"new");
        assert!(apply_update(&root, &payload, "1.0", &json, false).is_err());
        assert_eq!(fs::read(root.join("BioGame/test.bin")).unwrap(), b"old");
        let result = apply_update(&root, &payload, "1.0", &json, true).unwrap();
        assert_eq!(result.status, "up_to_date");
        assert_eq!(fs::read(root.join("BioGame/test.bin")).unwrap(), b"new");
        assert_eq!(fs::read_to_string(root.join(".ferrum-lmp-version")).unwrap().trim(), "1.1");
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(payload).unwrap();
    }


    #[test]
    fn refuses_update_without_a_direct_version_path() {
        let root = temp_dir("unsupported-path");
        let result = detect_update(&root, "0.8", &manifest(b"old", b"new")).unwrap();
        assert_eq!(result.status, "unsupported_update_path");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_traversal_and_invalid_manifest_hashes() {
        let json = serde_json::json!({
            "schema_version": 1,
            "product": "mass-effect-legendary-edition-multiplayer",
            "from_version": "1.0",
            "to_version": "1.1",
            "files": [{
                "path": "../outside",
                "source_sha256": null,
                "target_sha256": "bad",
                "payload_path": "payload.bin",
                "size": 1
            }]
        }).to_string();
        assert!(parse_manifest(&json).is_err());
    }
}
