//! Persistent record of Mass Effect component versions installed by Ferrum.
//!
//! The registry complements upstream metadata; it never claims ownership of an
//! installation that Ferrum did not install or update successfully.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const REGISTRY_SCHEMA: u32 = 1;
const MAX_TRACKED_FILES: usize = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallEvent {
    pub version: String,
    pub source: String,
    pub installed_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComponentInstallRecord {
    pub component: String,
    pub version: String,
    pub source: String,
    pub installed_at_unix: u64,
    pub last_updated_unix: u64,
    pub history: Vec<InstallEvent>,
    pub file_hashes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryDocument {
    schema_version: u32,
    installations: BTreeMap<String, BTreeMap<String, ComponentInstallRecord>>,
}

impl Default for RegistryDocument {
    fn default() -> Self {
        Self { schema_version: REGISTRY_SCHEMA, installations: BTreeMap::new() }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackingStatus {
    pub tracking: String,
    pub ferrum_installed_version: Option<String>,
    pub observed_version: Option<String>,
    pub last_updated_unix: Option<u64>,
    pub tracked_file_count: usize,
    pub changed_files: Vec<String>,
    pub missing_files: Vec<String>,
    pub added_files: Vec<String>,
    pub explanation: String,
}

fn now_unix() -> Result<u64, String> {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))
}

fn registry_path() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .ok_or("cannot resolve Ferrum data directory: HOME and XDG_DATA_HOME are unset")?;
    Ok(base.join("ferrum").join("mass-effect").join("install-registry.json"))
}

fn read_registry(path: &Path) -> Result<RegistryDocument, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let document: RegistryDocument = serde_json::from_slice(&bytes)
                .map_err(|error| format!("Mass Effect installation registry is invalid: {error}"))?;
            if document.schema_version != REGISTRY_SCHEMA {
                return Err(format!("unsupported Mass Effect installation registry schema: {}", document.schema_version));
            }
            Ok(document)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RegistryDocument::default()),
        Err(error) => Err(format!("cannot read Mass Effect installation registry: {error}")),
    }
}

fn write_registry(path: &Path, document: &RegistryDocument) -> Result<(), String> {
    let parent = path.parent().ok_or("registry path has no parent directory")?;
    fs::create_dir_all(parent).map_err(|error| format!("cannot create registry directory: {error}"))?;
    let bytes = serde_json::to_vec_pretty(document)
        .map_err(|error| format!("cannot serialize installation registry: {error}"))?;
    let temporary = parent.join(format!(".install-registry-{}.tmp", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("cannot create temporary installation registry: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot persist installation registry: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("cannot publish installation registry: {error}"));
    }
    Ok(())
}

fn snapshot_files(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(|error| format!("cannot enumerate {}: {error}", directory.display()))? {
            let entry = entry.map_err(|error| error.to_string())?;
            let kind = entry.file_type().map_err(|error| error.to_string())?;
            if kind.is_symlink() {
                return Err(format!("refusing to track a tree containing a symbolic link: {}", entry.path().display()));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                if files.len() >= MAX_TRACKED_FILES {
                    return Err(format!("installation contains more than {MAX_TRACKED_FILES} files; refusing to create an incomplete tracking snapshot"));
                }
                let path = entry.path();
                let relative = path.strip_prefix(root).map_err(|error| error.to_string())?
                    .to_string_lossy().replace('\\', "/");
                let mut file = File::open(&path).map_err(|error| format!("cannot hash {}: {error}", path.display()))?;
                let mut digest = Sha256::new();
                let mut buffer = [0u8; 1024 * 1024];
                loop {
                    let count = file.read(&mut buffer).map_err(|error| format!("cannot hash {}: {error}", path.display()))?;
                    if count == 0 { break; }
                    digest.update(&buffer[..count]);
                }
                files.insert(relative, format!("{:x}", digest.finalize()));
            }
        }
    }
    Ok(files)
}

/// Call only after the corresponding install/update transaction has succeeded.
pub fn record_successful_install(
    root: &Path,
    component: &str,
    version: &str,
    source: &str,
) -> Result<TrackingStatus, String> {
    if component.trim().is_empty() || version.trim().is_empty() {
        return Err("component and installed version must not be empty".into());
    }
    let root = root.canonicalize().map_err(|error| format!("cannot resolve installation root: {error}"))?;
    if !root.is_dir() { return Err("installation root is not a directory".into()); }
    let files = snapshot_files(&root)?;
    let path = registry_path()?;
    let mut document = read_registry(&path)?;
    let key = root.to_string_lossy().into_owned();
    let components = document.installations.entry(key).or_default();
    let now = now_unix()?;
    let previous = components.get(component);
    let installed_at = previous.map(|record| record.installed_at_unix).unwrap_or(now);
    let mut history = previous.map(|record| record.history.clone()).unwrap_or_default();
    history.push(InstallEvent { version: version.to_owned(), source: source.to_owned(), installed_at_unix: now });
    components.insert(component.to_owned(), ComponentInstallRecord {
        component: component.to_owned(),
        version: version.to_owned(),
        source: source.to_owned(),
        installed_at_unix: installed_at,
        last_updated_unix: now,
        history,
        file_hashes: files.clone(),
    });
    write_registry(&path, &document)?;
    Ok(TrackingStatus {
        tracking: "ferrum_managed_verified".into(),
        ferrum_installed_version: Some(version.to_owned()),
        observed_version: Some(version.to_owned()),
        last_updated_unix: Some(now),
        tracked_file_count: files.len(),
        changed_files: Vec::new(),
        missing_files: Vec::new(),
        added_files: Vec::new(),
        explanation: format!("Ferrum recorded {component} {version} after a successful operation and saved SHA-256 hashes for {} files.", files.len()),
    })
}

/// Compare an observed installation with Ferrum's last successful snapshot.
/// Unknown installations remain externally managed; no ownership is inferred.
pub fn inspect_tracking(root: &Path, component: &str, observed_version: Option<&str>) -> Result<TrackingStatus, String> {
    let root = root.canonicalize().map_err(|error| format!("cannot resolve installation root: {error}"))?;
    let path = registry_path()?;
    let document = read_registry(&path)?;
    let key = root.to_string_lossy().into_owned();
    let Some(record) = document.installations.get(&key).and_then(|items| items.get(component)) else {
        return Ok(TrackingStatus {
            tracking: "externally_managed_or_untracked".into(),
            ferrum_installed_version: None,
            observed_version: observed_version.map(str::to_owned),
            last_updated_unix: None,
            tracked_file_count: 0,
            changed_files: Vec::new(),
            missing_files: Vec::new(),
            added_files: Vec::new(),
            explanation: "Ferrum has no successful-install record for this component. The observed version comes from the installation's own metadata; Ferrum does not claim to have installed it.".into(),
        });
    };
    let current = snapshot_files(&root)?;
    let mut changed = Vec::new();
    let mut missing = Vec::new();
    for (file, expected) in &record.file_hashes {
        match current.get(file) {
            Some(actual) if actual != expected => changed.push(file.clone()),
            None => missing.push(file.clone()),
            _ => {}
        }
    }
    let version_changed = observed_version.is_some_and(|version| version != record.version);
    let added = current.keys().filter(|file| !record.file_hashes.contains_key(*file)).cloned().collect::<Vec<_>>();
    let tracking = if version_changed { "version_changed_outside_ferrum" }
        else if !changed.is_empty() || !missing.is_empty() || !added.is_empty() { "files_modified_outside_ferrum" }
        else { "ferrum_managed_verified" };
    let explanation = match tracking {
        "version_changed_outside_ferrum" => "The observed installation version differs from Ferrum's last recorded successful version. The registry was not silently rewritten.".into(),
        "files_modified_outside_ferrum" => format!("{} tracked file(s) changed, {} are missing, and {} untracked file(s) appeared since Ferrum's last successful operation.", changed.len(), missing.len(), added.len()),
        _ => "The observed version and all tracked file hashes match Ferrum's last successful operation.".into(),
    };
    Ok(TrackingStatus {
        tracking: tracking.into(),
        ferrum_installed_version: Some(record.version.clone()),
        observed_version: observed_version.map(str::to_owned),
        last_updated_unix: Some(record.last_updated_unix),
        tracked_file_count: record.file_hashes.len(),
        changed_files: changed,
        missing_files: missing,
        added_files: added,
        explanation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_records_sha256_and_detects_modified_and_missing_files() {
        let root = std::env::temp_dir().join(format!("ferrum-registry-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/a.bin"), b"original").unwrap();
        let snapshot = snapshot_files(&root).unwrap();
        assert_eq!(snapshot.get("BioGame/a.bin").unwrap(), &format!("{:x}", Sha256::digest(b"original")));
        fs::write(root.join("BioGame/a.bin"), b"changed").unwrap();
        fs::write(root.join("BioGame/b.bin"), b"new").unwrap();
        let current = snapshot_files(&root).unwrap();
        assert_ne!(snapshot.get("BioGame/a.bin"), current.get("BioGame/a.bin"));
        assert!(!snapshot.contains_key("BioGame/b.bin"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_symlinks_in_tracked_tree() {
        #[cfg(unix)] {
            use std::os::unix::fs::symlink;
            let root = std::env::temp_dir().join(format!("ferrum-registry-symlink-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let outside = root.with_extension("outside");
            fs::write(&outside, b"outside").unwrap();
            symlink(&outside, root.join("linked")).unwrap();
            assert!(snapshot_files(&root).is_err());
            fs::remove_dir_all(&root).unwrap();
            fs::remove_file(outside).unwrap();
        }
    }
}
