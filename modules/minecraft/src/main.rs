//! Ferrum Minecraft RPC adapter: Ferrum's native Rust engine owns Minecraft instances, installation and launching.
#![recursion_limit = "512"]

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

use ferrum_minecraft_module::{fme, fme_archive, fme_resolver, mrpack, packwiz_fme};

mod auth;
mod fme_server;
mod skin;
mod ui;
mod installer;
mod instance;
mod content;
mod loaders;
mod launch;
mod modpack_updates;
mod server;
mod packwiz;
mod theseus_bridge;

const ID: &str = "io.github.waddon1.minecraft";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOL: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };
const MAX_LINE: usize = 1024 * 1024;
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct MinecraftPreferences { memory_gb: u32, offline: bool, offline_name: String, sandbox: bool, migration_complete: bool, #[serde(default)] instance_directory: Option<String> }
impl Default for MinecraftPreferences {
    fn default() -> Self { Self { memory_gb: 4, offline: false, offline_name: "Player".into(), sandbox: false, migration_complete: false, instance_directory: None } }
}
fn preferences_path(root: &Path) -> PathBuf { root.join("modules").join(ID).join("preferences.json") }
fn read_preferences(root: &Path) -> Result<Value, String> {
    let path = preferences_path(root);
    let prefs = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => return Err("Minecraft preferences path must be a regular file".into()),
        Ok(meta) if meta.len() > 65536 => return Err("Minecraft preferences file is too large".into()),
        Ok(_) => serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?).map_err(|e| format!("Invalid Minecraft preferences: {e}"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => MinecraftPreferences::default(),
        Err(e) => return Err(e.to_string()),
    };
    validate_preferences(&prefs)?;
    serde_json::to_value(prefs).map_err(|e| e.to_string())
}
fn validate_preferences(p: &MinecraftPreferences) -> Result<(), String> {
    if !(1..=32).contains(&p.memory_gb) { return Err("Default memory must be between 1 and 32 GB".into()); }
    if p.offline_name.is_empty() || p.offline_name.len() > 16 || !p.offline_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("Offline player name must be 1-16 letters, numbers or underscores".into());
    }

    Ok(())
}
pub(crate) fn instances_directory(root: &Path) -> Result<PathBuf, String> {
    let preferences = read_preferences(root)?;
    let directory = preferences.get("instance_directory").and_then(Value::as_str)
        .map(PathBuf::from).unwrap_or_else(|| root.join("instances"));
    if !directory.is_absolute() {
        return Err("Instance installation directory must be an absolute path".into());
    }
    fs::create_dir_all(&directory).map_err(|error| format!("could not create instance installation directory: {error}"))?;
    let metadata = fs::symlink_metadata(&directory).map_err(|error| format!("could not inspect instance installation directory: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Instance installation directory must be a real directory, not a symbolic link".into());
    }
    directory.canonicalize().map_err(|error| format!("could not resolve instance installation directory: {error}"))
}
fn update_preferences(root: &Path, params: &Value) -> Result<Value, String> {
    let saved = read_preferences(root)?;
    let mut params = params.clone();
    if let Some(object) = params.as_object_mut() {
        for key in ["memory_gb", "offline", "offline_name", "sandbox"] {
            if object.get(key).and_then(Value::as_str).is_some_and(|text| matches!(text.trim(), "" | "keep current")) {
                let current = &saved[key];
                let text = current.as_str().map(str::to_owned).unwrap_or_else(|| current.to_string());
                object.insert(key.into(), json!(text));
            }
        }
    }
    let params = &params;
    let memory_gb = params.get("memory_gb").and_then(Value::as_str).ok_or("memory_gb must be a number")?.parse::<u32>().map_err(|_| "memory_gb must be a whole number")?;
    let parse_bool = |key: &str| -> Result<bool, String> { match params.get(key).and_then(Value::as_str) {
        Some("true") => Ok(true), Some("false") => Ok(false), _ => Err(format!("{key} must be true or false"))
    }};
    let mut instance_directory = params.get("instance_directory").and_then(Value::as_str)
        .map(str::trim).filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| saved.get("instance_directory").and_then(Value::as_str).map(str::to_owned));
    if let Some(directory) = instance_directory.as_mut() {
        let path = PathBuf::from(&*directory);
        if !path.is_absolute() { return Err("Instance installation directory must be an absolute path".into()); }
        fs::create_dir_all(&path).map_err(|error| format!("could not create instance installation directory: {error}"))?;
        let metadata = fs::symlink_metadata(&path).map_err(|error| format!("could not inspect instance installation directory: {error}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("Instance installation directory must be a real directory, not a symbolic link".into());
        }
        *directory = path.canonicalize().map_err(|error| format!("could not resolve instance installation directory: {error}"))?
            .to_string_lossy().into_owned();
    }
    let prefs = MinecraftPreferences {
        memory_gb, offline: parse_bool("offline")?,
        offline_name: params.get("offline_name").and_then(Value::as_str).ok_or("offline_name is required")?.trim().to_string(),
        sandbox: parse_bool("sandbox")?, migration_complete: true, instance_directory,
    };
    validate_preferences(&prefs)?;
    let path = preferences_path(root);
    let dir = path.parent().ok_or("Invalid preferences path")?;
    fs::create_dir_all(dir).map_err(|e| format!("Could not create settings directory: {e}"))?;
    let tmp = dir.join(format!(".preferences-{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        serde_json::to_writer_pretty(&mut file, &prefs).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|e| e.to_string())
    })();
    if result.is_err() { let _ = fs::remove_file(&tmp); }
    result?;
    serde_json::to_value(prefs).map_err(|e| e.to_string())
}


#[derive(Deserialize)]
struct InitializeRequest {
    module_id: String,
    module_version: String,
    supported_protocols: Vec<ProtocolRange>,
}

#[derive(Clone, Copy, Deserialize)]
struct ProtocolRange {
    major: u16,
    min_minor: u16,
    max_minor: u16,
}

#[derive(Serialize)]
struct InitializeResponse {
    module_id: String,
    module_version: String,
    protocol: ProtocolVersion,
    capabilities: Vec<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct ProtocolVersion {
    major: u16,
    minor: u16,
}

#[derive(Deserialize)]
struct Request {
    protocol: ProtocolVersion,
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct Response {
    protocol: ProtocolVersion,
    id: u64,
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
enum Outcome {
    Success(Value),
    Error(ProtocolError),
}

#[derive(Serialize)]
struct ProtocolError {
    code: String,
    message: String,
}

#[derive(Deserialize)]
struct InstanceMetadata {
    name: String,
    #[serde(default)]
    pack_name: String,
    #[serde(default)]
    pack_version: String,
    #[serde(default)]
    mc_version: String,
    version_id: String,
    #[serde(default)]
    loader: String,
    #[serde(default)]
    loader_version: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    source_version: Option<String>,
    #[serde(default)]
    source_provider: Option<String>,
    #[serde(default)]
    icon_url: Option<String>,
}

fn write_fme_manifest_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("could not inspect FME manifest: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("FME manifest must be a regular file".into());
    }
    let parent = path.parent().ok_or("FME manifest has no parent directory")?;
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?.as_nanos();
    let temporary = parent.join(format!(".fme-manifest-{}-{nonce}.tmp", std::process::id()));
    let backup = parent.join(format!(".fme-manifest-{}-{nonce}.bak", std::process::id()));
    let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|e| format!("could not create temporary FME manifest: {e}"))?;
    if let Err(error) = output.write_all(bytes).and_then(|_| output.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write temporary FME manifest: {error}"));
    }
    drop(output);
    fs::rename(path, &backup).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("could not stage previous FME manifest: {e}")
    })?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::rename(&backup, path);
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not publish updated FME manifest: {error}"));
    }
    let _ = fs::remove_file(backup);
    Ok(())
}

fn publish_fme_reconciliation(
    project_path: &Path,
    staging_path: &Path,
    previous_lock: &fme::Lockfile,
    next_lock: &fme::Lockfile,
) -> Result<(), String> {
    use std::path::Component;
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?.as_nanos();
    let backup = project_path.join(format!(".fme-update-backup-{}-{nonce}", std::process::id()));
    fs::create_dir(&backup).map_err(|error| format!("could not create FME update backup: {error}"))?;
    let old_paths = previous_lock.entries.iter().map(|entry| entry.path.clone()).collect::<std::collections::BTreeSet<_>>();
    let new_paths = next_lock.entries.iter().map(|entry| entry.path.clone()).collect::<std::collections::BTreeSet<_>>();
    let mut backed_up = Vec::<(PathBuf, PathBuf)>::new();
    let mut published = Vec::<PathBuf>::new();

    let operation = (|| -> Result<(), String> {
        for entry in &next_lock.entries {
            let relative = Path::new(&entry.path);
            if relative.is_absolute() || relative.components().any(|part| !matches!(part, Component::Normal(_))) || entry.path.contains('\\') {
                return Err(format!("unsafe FME update destination: {}", entry.path));
            }
            let source = staging_path.join(relative);
            let source_meta = fs::symlink_metadata(&source)
                .map_err(|error| format!("staged artifact {} is missing: {error}", entry.path))?;
            if source_meta.file_type().is_symlink() || !source_meta.is_file() {
                return Err(format!("staged artifact {} is not a regular file", entry.path));
            }
            let destination = project_path.join(relative);
            let mut parent = project_path.to_path_buf();
            let components = relative.components().collect::<Vec<_>>();
            for component in &components[..components.len().saturating_sub(1)] {
                if let Component::Normal(name) = component {
                    parent.push(name);
                    match fs::symlink_metadata(&parent) {
                        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() =>
                            return Err(format!("unsafe FME destination directory: {}", parent.display())),
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound =>
                            fs::create_dir(&parent).map_err(|error| format!("could not create FME destination directory: {error}"))?,
                        Err(error) => return Err(format!("could not inspect FME destination directory: {error}")),
                    }
                }
            }
            match fs::symlink_metadata(&destination) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(format!("FME destination is not a regular file: {}", entry.path));
                    }
                    if !old_paths.contains(&entry.path) {
                        return Err(format!("refusing to overwrite an unmanaged file: {}", entry.path));
                    }
                    let backup_file = backup.join(relative);
                    if let Some(parent) = backup_file.parent() {
                        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                    }
                    fs::rename(&destination, &backup_file)
                        .map_err(|error| format!("could not back up previous managed file {}: {error}", entry.path))?;
                    backed_up.push((backup_file, destination.clone()));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not inspect FME destination {}: {error}", entry.path)),
            }
            fs::rename(&source, &destination)
                .map_err(|error| format!("could not publish updated artifact {}: {error}", entry.path))?;
            published.push(destination);
        }

        // Remove only obsolete paths recorded in the previous lock, and only after
        // their old hashes were verified by the caller.
        for entry in &previous_lock.entries {
            if new_paths.contains(&entry.path) { continue; }
            let relative = Path::new(&entry.path);
            let destination = project_path.join(relative);
            match fs::symlink_metadata(&destination) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() =>
                    return Err(format!("obsolete managed path is no longer a regular file: {}", entry.path)),
                Ok(_) => {
                    let backup_file = backup.join(relative);
                    if let Some(parent) = backup_file.parent() {
                        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                    }
                    fs::rename(&destination, &backup_file)
                        .map_err(|error| format!("could not stage obsolete managed file {}: {error}", entry.path))?;
                    backed_up.push((backup_file, destination));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(format!("previously managed file disappeared before update: {}", entry.path));
                }
                Err(error) => return Err(format!("could not inspect obsolete managed file {}: {error}", entry.path)),
            }
        }

        let lock_path = project_path.join(fme::LOCK_FILE);
        let staged_lock = staging_path.join(fme::LOCK_FILE);
        let lock_meta = fs::symlink_metadata(&lock_path)
            .map_err(|error| format!("could not inspect previous FME lockfile: {error}"))?;
        if lock_meta.file_type().is_symlink() || !lock_meta.is_file() {
            return Err("previous FME lockfile is not a regular file".into());
        }
        let lock_backup = backup.join(fme::LOCK_FILE);
        fs::rename(&lock_path, &lock_backup)
            .map_err(|error| format!("could not back up previous FME lockfile: {error}"))?;
        backed_up.push((lock_backup, lock_path.clone()));
        fs::rename(&staged_lock, &lock_path)
            .map_err(|error| format!("could not publish updated FME lockfile: {error}"))?;
        published.push(lock_path);
        Ok(())
    })();

    if let Err(error) = operation {
        for path in published.iter().rev() { let _ = fs::remove_file(path); }
        for (saved, original) in backed_up.iter().rev() {
            if let Some(parent) = original.parent() { let _ = fs::create_dir_all(parent); }
            let _ = fs::rename(saved, original);
        }
        let _ = fs::remove_dir_all(&backup);
        return Err(error);
    }
    fs::remove_file(project_path.join(".ferrum-modpack.previous.toml"))
        .map_err(|error| format!("update installed but previous manifest snapshot could not be removed: {error}"))?;
    fs::remove_dir_all(&backup).map_err(|error| format!("update installed but backup cleanup failed: {error}"))?;
    Ok(())
}

fn mutate_fme_project<F>(project_path: &Path, mutate: F) -> Result<fme::Manifest, String>
where
    F: FnOnce(&mut fme::Manifest) -> Result<(), String>,
{
    let metadata = fs::symlink_metadata(project_path)
        .map_err(|error| format!("could not inspect FME project directory: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("FME project path must be a real directory".into());
    }
    let manifest_path = project_path.join(fme::MANIFEST_FILE);
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|error| format!("could not inspect FME manifest: {error}"))?;
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() || manifest_meta.len() > 1024 * 1024 {
        return Err("FME manifest must be a regular file no larger than 1 MiB".into());
    }
    let bytes = fs::read(&manifest_path).map_err(|error| error.to_string())?;
    let contents = std::str::from_utf8(&bytes).map_err(|_| "FME manifest is not UTF-8".to_owned())?;
    let mut manifest = fme::Manifest::parse(contents).map_err(|issues| issues.into_iter()
        .map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; "))?;
    mutate(&mut manifest)?;
    let issues = manifest.validate();
    if !issues.is_empty() {
        return Err(issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; "));
    }
    // Preflight the lockfile before changing the manifest so an unsafe lock path
    // cannot leave a half-applied edit.
    let lock_path = project_path.join(fme::LOCK_FILE);
    let lock_exists = match fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err("FME lockfile must be a regular file before the manifest can be edited".into());
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("could not inspect FME lockfile: {error}")),
    };
    let updated = toml::to_string_pretty(&manifest)
        .map_err(|error| format!("could not serialize FME manifest: {error}"))?;

    // Preserve the exact manifest that produced the current lock. This snapshot
    // lets FME verify ownership of old artifacts before an update removes/replaces them.
    if lock_exists {
        let previous_path = project_path.join(".ferrum-modpack.previous.toml");
        match fs::symlink_metadata(&previous_path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 1024 * 1024 => {
                return Err("previous FME manifest snapshot is not a safe regular file".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut snapshot = fs::OpenOptions::new().write(true).create_new(true).open(&previous_path)
                    .map_err(|error| format!("could not preserve previous FME manifest: {error}"))?;
                if let Err(error) = snapshot.write_all(&bytes).and_then(|_| snapshot.sync_all()) {
                    let _ = fs::remove_file(&previous_path);
                    return Err(format!("could not write previous FME manifest snapshot: {error}"));
                }
            }
            Err(error) => return Err(format!("could not inspect previous FME manifest snapshot: {error}")),
        }
    }
    write_fme_manifest_atomic(&manifest_path, updated.as_bytes())?;
    // Keep the previous lock alongside its exact manifest snapshot. It remains
    // authoritative only for files that still pass hash verification.
    Ok(manifest)
}

fn create_fme_project(
    project_path: &Path,
    name: &str,
    minecraft_version: &str,
    loader_name: &str,
    loader_version: Option<&str>,
    author: Option<&str>,
) -> Result<fme::Manifest, String> {
    if name.trim().is_empty() || minecraft_version.trim().is_empty() {
        return Err("project name and Minecraft version are required".into());
    }
    fs::create_dir_all(project_path).map_err(|error| format!("could not create FME project directory: {error}"))?;
    let metadata = fs::symlink_metadata(project_path).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("FME project path must be a real directory".into());
    }
    let loader = match loader_name.to_ascii_lowercase().as_str() {
        "vanilla" => fme::Loader::Vanilla,
        "neoforge" => fme::Loader::NeoForge,
        "fabric" => fme::Loader::Fabric,
        "forge" => fme::Loader::Forge,
        "quilt" => fme::Loader::Quilt,
        _ => return Err(format!("unsupported FME loader: {loader_name}")),
    };
    let mut id = String::new();
    let mut separator = false;
    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            id.push(character);
            separator = false;
        } else if !separator && !id.is_empty() {
            id.push('-');
            separator = true;
        }
        if id.len() >= 96 { break; }
    }
    while id.ends_with('-') { id.pop(); }
    if id.is_empty() { id = "ferrum-pack".into(); }
    let manifest = fme::Manifest {
        schema: fme::MANIFEST_SCHEMA,
        pack: fme::PackMetadata {
            id,
            name: name.trim().to_owned(),
            version: "1.0.0".into(),
            summary: None,
            authors: author.filter(|value| !value.trim().is_empty()).map(|value| vec![value.trim().to_owned()]).unwrap_or_default(),
        },
        minecraft: fme::MinecraftTarget {
            version: minecraft_version.trim().to_owned(),
            loader,
            loader_version: loader_version.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned),
        },
        mods: Vec::new(),
    };
    let issues = manifest.validate();
    if !issues.is_empty() {
        return Err(issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; "));
    }
    let mut entries = fs::read_dir(project_path).map_err(|error| error.to_string())?;
    if entries.next().is_some() {
        return Err("new FME project destination must be empty".into());
    }
    let path = project_path.join(fme::MANIFEST_FILE);
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path)
        .map_err(|error| format!("could not create FME manifest (destination may already be a project): {error}"))?;
    let contents = toml::to_string_pretty(&manifest).map_err(|error| error.to_string())?;
    file.write_all(contents.as_bytes()).and_then(|_| file.sync_all())
        .map_err(|error| format!("could not write FME manifest: {error}"))?;
    Ok(manifest)
}

fn default_root() -> Result<PathBuf, String> {
    if let Some(path) = env::var_os("WADDON1_LAUNCHER_DIR")
        .filter(|value| !value.is_empty())
        .or_else(|| env::var_os("RUSTLAUNCH_DIR").filter(|value| !value.is_empty()))
    {
        return Ok(path.into());
    }

    #[cfg(target_os = "windows")]
    {
        let base = env::var_os("LOCALAPPDATA")
            .or_else(|| env::var_os("APPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(base.join("Waddon1Launcher"))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let base = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("."));
        let current = base.join("waddon1-launcher");
        let legacy = base.join("rustlaunch");
        if !current.exists() && legacy.exists() {
            let _ = fs::rename(&legacy, &current);
        }
        Ok(current)
    }
}

fn data_root() -> Result<PathBuf, String> {
    let mut args = env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => default_root(),
        (Some(flag), Some(path), None) if flag == "--data-root" => Ok(path.into()),
        _ => Err("usage: ferrum-minecraft-module [--data-root PATH]".into()),
    }
}


/// Resolve the module data root for module-owned account and skin storage.
pub(crate) fn module_root() -> PathBuf {
    data_root().unwrap_or_else(|_| PathBuf::from("."))
}

fn scan_resource_packs(game_dir: &Path, manifest: &fme::Manifest) -> Result<Vec<Value>, String> {
    use std::collections::HashSet;
    let mut packs = Vec::new();
    let mut seen = HashSet::new();

    // Include declared FME resource packs even if not installed yet, so the
    // manager can show missing managed assets and their expected destinations.
    for dependency in manifest.mods.iter().filter(|item|
        fme::asset_type_for_path(&item.path) == "resource_pack") {
        seen.insert(dependency.path.to_ascii_lowercase());
        packs.push(json!({
            "name": dependency.path.rsplit('/').next().unwrap_or(&dependency.path),
            "path": dependency.path,
            "provider": match &dependency.provider {
                fme::Provider::Modrinth => "modrinth",
                fme::Provider::CurseForge => "curseforge",
                fme::Provider::Direct => "direct"
            },
            "project_id": dependency.project_id,
            "version_id": dependency.version_id,
            "managed": true,
            "enabled": dependency.enabled,
            "installed": fs::symlink_metadata(game_dir.join(&dependency.path))
                .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
        }));
    }

    let root = game_dir.join("resourcepacks");
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(packs),
        Err(error) => return Err(format!("could not inspect resource packs directory: {error}")),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() =>
            return Err("resourcepacks path must be a real directory, not a symbolic link".into()),
        Ok(_) => {}
    }
    for entry in fs::read_dir(&root).map_err(|error| format!("could not read resource packs directory: {error}"))? {
        let entry = entry.map_err(|error| error.to_string())?;
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if file_type.is_symlink() { continue; }
        let path = entry.path();
        let relative = format!("resourcepacks/{}", entry.file_name().to_string_lossy());
        let is_pack = if file_type.is_file() {
            path.extension().and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("zip"))
        } else if file_type.is_dir() {
            let metadata = path.join("pack.mcmeta");
            fs::symlink_metadata(&metadata).is_ok_and(|meta|
                meta.is_file() && !meta.file_type().is_symlink())
        } else {
            false
        };
        if !is_pack || !seen.insert(relative.to_ascii_lowercase()) { continue; }
        packs.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": relative,
            "provider": "local",
            "managed": false,
            "enabled": null,
            "installed": true
        }));
    }
    packs.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    Ok(packs)
}

fn managed_asset_value(dependency: &fme::ModDependency, instance_id: Option<&str>) -> Value {
    let mut value = serde_json::to_value(dependency).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("asset_type".into(), json!(fme::asset_type_for_path(&dependency.path)));
        object.insert("name".into(), json!(dependency.path.rsplit('/').next().unwrap_or(&dependency.path)));
        if let Some(instance_id) = instance_id {
            object.insert("instance_id".into(), json!(instance_id));
        }
        object.insert("provider".into(), json!(match &dependency.provider {
            fme::Provider::Modrinth => "modrinth",
            fme::Provider::CurseForge => "curseforge",
            fme::Provider::Direct => "direct",
        }));
        object.insert("side".into(), json!(match &dependency.side {
            fme::ModSide::Both => "both",
            fme::ModSide::Client => "client",
            fme::ModSide::Server => "server",
        }));
    }
    value
}

fn read_bounded_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            break;
        }
        let count = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if bytes.len().saturating_add(count) > MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol line exceeds 1 MiB",
            ));
        }
        let has_newline = available[count - 1] == b'\n';
        bytes.extend_from_slice(&available[..count]);
        reader.consume(count);
        if has_newline {
            break;
        }
    }

    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_line(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let root = data_root().map_err(io::Error::other)?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let first_line = read_bounded_line(&mut input)?.ok_or("host closed stdin before handshake")?;
    let initialize: InitializeRequest = serde_json::from_str(&first_line)?;

    if initialize.module_id != ID || initialize.module_version != VERSION {
        return Err("host requested a different module identity or version".into());
    }
    let compatible = initialize.supported_protocols.iter().any(|range| {
        range.major == PROTOCOL.major
            && range.min_minor <= PROTOCOL.minor
            && range.max_minor >= PROTOCOL.minor
    });
    if !compatible {
        return Err("host does not support protocol 1.0".into());
    }

    let stdout = io::stdout();
    let mut output = stdout.lock();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    write_line(
        &mut output,
        &InitializeResponse {
            module_id: ID.into(),
            module_version: VERSION.into(),
            protocol: PROTOCOL,
            capabilities: vec![
                "module.describe".into(),
                "fme.project.create".into(),
                "fme.provider.search".into(),
                "fme.provider.versions".into(),
                "fme.project.inspect".into(),
                "fme.server.install".into(),
                "fme.mods.add".into(),
                "fme.mods.remove".into(),
                "fme.mods.set_policy".into(),
                "fme.manifest.validate".into(),
                "fme.resolve.modrinth".into(),
                "fme.install.modrinth".into(),
                "fme.install.project".into(),
                "fme.import.mrpack".into(),
                "fme.import.packwiz".into(),
                "fme.import.curseforge".into(),
                "fme.export.mrpack".into(),
                "fme.export.curseforge".into(),
                "fme.lock.validate".into(),
                "fme.lock.verify_files".into(),
                "module.ui.describe".into(),
                "minecraft.account.status".into(),
                "minecraft.account.launch_session".into(),
                "minecraft.account.begin_login".into(),
                "minecraft.account.complete_login".into(),
                "minecraft.account.logout".into(),
                "minecraft.instances.native.list".into(),
                "minecraft.instances.native.inspect".into(),
                "minecraft.instances.native.settings.get".into(),
                "minecraft.instances.native.settings.update".into(),
                "minecraft.instances.native.rename".into(),
                "minecraft.instances.native.duplicate".into(),
                "minecraft.instances.native.delete".into(),
                "minecraft.instances.install.modrinth".into(),
                "minecraft.instances.install.curseforge".into(),
                "minecraft.instances.install.vanilla".into(),
                "minecraft.instances.install.mrpack".into(),
                "minecraft.instances.install.curseforge_archive".into(),
                "minecraft.instances.native.launch".into(),
                "minecraft.instances.native.stop".into(),
                "minecraft.instances.native.status".into(),
                "minecraft.instances.native.content.list".into(),
                "minecraft.instances.native.content.toggle".into(),
                "minecraft.instances.native.content.remove".into(),
                "minecraft.instances.native.content.search".into(),
                "minecraft.instances.native.content.install".into(),
                "minecraft.instances.native.content.updates.check".into(),
                "minecraft.instances.native.content.update".into(),
                "minecraft.instances.native.content.pin".into(),
                "minecraft.instances.native.modpack.update.check".into(),
                "minecraft.instances.native.modpack.update.apply".into(),
                "minecraft.skin.profile".into(),
                "minecraft.skin.library.list".into(),
                "minecraft.skin.library.import_url".into(),
                "minecraft.skin.library.import_username".into(),
                "minecraft.skin.library.upload".into(),
                "minecraft.skin.upload".into(),
                "minecraft.skin.reset".into(),
                "minecraft.skin.preview_assets".into(),
                "minecraft.skin.remove_cape".into(),
                "minecraft.skin.set_cape".into(),
                "minecraft.skin.set_cape".into(),
                "minecraft.skin.remove_cape".into(),
                "minecraft.skin.preview_assets".into(),
                "minecraft.theseus.health".into(),
                "minecraft.theseus.instances.list".into(),
                "minecraft.theseus.instances.settings.get".into(),
                "minecraft.theseus.instances.rename".into(),
                "minecraft.theseus.instances.settings.update".into(),
                "minecraft.theseus.instances.remove".into(),
                "minecraft.theseus.instances.duplicate".into(),
                "minecraft.theseus.instances.path".into(),
                "minecraft.theseus.instances.launch".into(),
                "minecraft.theseus.instances.stop".into(),
                "minecraft.theseus.processes.list".into(),
                "minecraft.theseus.processes.kill".into(),
                "minecraft.theseus.account.begin_login".into(),
                "minecraft.theseus.account.finish_login".into(),
                "minecraft.theseus.account.users".into(),
                "minecraft.theseus.account.default_user".into(),
                "minecraft.theseus.account.set_default_user".into(),
                "minecraft.theseus.account.remove_user".into(),
                "minecraft.theseus.instances.content.search".into(),
                "minecraft.theseus.instances.content.list".into(),
                "minecraft.theseus.instances.content.toggle".into(),
                "minecraft.theseus.instances.content.remove".into(),
                "minecraft.theseus.instances.content.preview_install".into(),
                "minecraft.theseus.instances.content.install".into(),
                "minecraft.theseus.instances.modpack.info".into(),
                "minecraft.theseus.instances.modpack.preview_update".into(),
                "minecraft.theseus.instances.modpack.apply_update".into(),
                "minecraft.theseus.modpacks.preview".into(),
                "minecraft.theseus.modpacks.install".into(),
                "minecraft.theseus.jobs.list".into(),
                "minecraft.theseus.jobs.get".into(),
                "minecraft.theseus.jobs.cancel".into(),
                "minecraft.theseus.jobs.pause".into(),
                "minecraft.theseus.jobs.resume".into(),
                "minecraft.theseus.jobs.retry".into(),
                "minecraft.modpacks.search_modrinth".into(),
                "minecraft.modpacks.search_curseforge".into(),
                "minecraft.versions.available".into(),
                "minecraft.loaders.available_versions".into(),
                "minecraft.studio.ui.describe".into(),
                "minecraft.studio.project.open".into(),
                "minecraft.studio.project.create".into(),
                "minecraft.studio.project.validate".into(),
                "minecraft.studio.server.inspect".into(),
                "minecraft.studio.server.export".into(),
                "minecraft.studio.project.refresh".into(),
                "minecraft.studio.project.update_metadata".into(),
                "minecraft.studio.mods.list".into(),
                "minecraft.studio.modrinth.search".into(),
                "minecraft.studio.modrinth.versions".into(),
                "minecraft.studio.modrinth.check_updates".into(),
                "minecraft.studio.modrinth.apply_update".into(),
                "minecraft.studio.modrinth.set_pin".into(),
                "minecraft.studio.modrinth.add".into(),
                "minecraft.studio.curseforge.search".into(),
                "minecraft.studio.curseforge.versions".into(),
                "minecraft.studio.curseforge.add".into(),
                "minecraft.studio.curseforge.check_updates".into(),
                "minecraft.studio.curseforge.apply_update".into(),
                "minecraft.studio.curseforge.set_pin".into(),
                "minecraft.studio.direct_url.apply_update".into(),
                "minecraft.studio.export.packwiz_archive".into(),
            ],
        },
    )?;

    while let Some(line) = read_bounded_line(&mut input)? {
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = serde_json::from_str(&line)?;
        if request.protocol.major != PROTOCOL.major || request.protocol.minor != PROTOCOL.minor {
            return Err("request protocol changed after handshake".into());
        }

        let outcome = match request.method.as_str() {
            "minecraft.account.status" => match auth::status() {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "minecraft_account_status_failed".into(), message }),
            },
            "minecraft.account.begin_login" => match runtime.block_on(auth::begin_login()) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "minecraft_login_begin_failed".into(), message }),
            },
            "minecraft.account.complete_login" => match runtime.block_on(auth::complete_login()) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "minecraft_login_finish_failed".into(), message }),
            },
            "minecraft.account.logout" => match auth::logout() {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "minecraft_logout_failed".into(), message }),
            },
            "minecraft.account.launch_session" => match runtime.block_on(auth::launch_session()) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "minecraft_auth_required".into(), message }),
            },


            "minecraft.instances.install.modrinth" => {
                let project = request.params.get("project_slug").and_then(Value::as_str).unwrap_or("");
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let selected = request.params.get("selected_version").and_then(Value::as_str);
                let mut progress = |_event: Value| {};
                match runtime.block_on(installer::install_modrinth_project(&root, project, name, selected, &mut progress)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_modrinth_install_failed".into(), message }),
                }
            },
            "minecraft.instances.install.curseforge_archive" => {
                let archive = request.params.get("archive_path").and_then(Value::as_str).unwrap_or("");
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let mut progress = |_event: Value| {};
                match runtime.block_on(installer::install_curseforge_archive(
                    &root, Path::new(archive), name, &mut progress
                )) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_curseforge_archive_install_failed".into(), message }),
                }
            },
            "minecraft.instances.install.mrpack" => {
                let archive = request.params.get("archive_path").and_then(Value::as_str).unwrap_or("");
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let mut progress = |_event: Value| {};
                match runtime.block_on(installer::install_modrinth_pack(
                    &root, Path::new(archive), name, &mut progress, None
                )) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_mrpack_install_failed".into(), message }),
                }
            },
            "minecraft.instances.install.vanilla" => {
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let version = request.params.get("minecraft_version").and_then(Value::as_str).unwrap_or("");
                let mut progress = |_event: Value| {};
                match runtime.block_on(installer::install_vanilla_instance(&root, name, version, &mut progress)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_vanilla_install_failed".into(), message }),
                }
            },
            "minecraft.instances.install.curseforge" => {
                let project = request.params.get("project_id").and_then(Value::as_str).unwrap_or("");
                let file = request.params.get("file_id").and_then(Value::as_str).unwrap_or("");
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let mut progress = |_event: Value| {};
                match runtime.block_on(installer::install_curseforge_project(&root, project, file, name, &mut progress)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_curseforge_install_failed".into(), message }),
                }
            },
            "minecraft.instances.native.list" => match instance::list(&root) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_list_failed".into(), message }),
            },
                        "minecraft.instances.native.settings.get" => {
                let name = request.params.get("name").and_then(Value::as_str).unwrap_or("");
                match instance::settings(&root, name) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_settings_get_failed".into(), message }),
                }
            },
            "minecraft.instances.native.settings.update" => {
                let name = request.params.get("name").and_then(Value::as_str).unwrap_or("");
                match instance::update_settings(&root, name, &request.params) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_settings_update_failed".into(), message }),
                }
            },
"minecraft.instances.native.inspect" => {
                let name = request.params.get("name").and_then(Value::as_str).unwrap_or("");
                match instance::inspect(&root, name) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_inspect_failed".into(), message }),
                }
            },
            "minecraft.instances.native.rename" => {
                let old_name = request.params.get("old_name").and_then(Value::as_str).unwrap_or("");
                let new_name = request.params.get("new_name").and_then(Value::as_str).unwrap_or("");
                match instance::rename(&root, old_name, new_name) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_rename_failed".into(), message }),
                }
            },
            "minecraft.instances.native.duplicate" => {
                let source_name = request.params.get("source_name").and_then(Value::as_str).unwrap_or("");
                let new_name = request.params.get("new_name").and_then(Value::as_str).unwrap_or("");
                match instance::duplicate(&root, source_name, new_name) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_duplicate_failed".into(), message }),
                }
            },
            "minecraft.instances.native.delete" => {
                let name = request.params.get("name").and_then(Value::as_str).unwrap_or("");
                match instance::delete(&root, name) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_instance_delete_failed".into(), message }),
                }
            },
            "minecraft.instances.native.launch" => {
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(launch::launch(&root, name)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_native_launch_failed".into(), message }),
                }
            },
            "minecraft.instances.native.stop" => {
                let name = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(launch::stop(name)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_native_stop_failed".into(), message }),
                }
            },
            "minecraft.instances.native.status" => {
                let name = request.params.get("instance_name").and_then(Value::as_str);
                match launch::status(name) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_native_status_failed".into(), message }),
                }
            },
            "minecraft.instances.native.content.list" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let kind = request.params.get("content_type").and_then(Value::as_str).unwrap_or("");
                match content::list(&root, instance, kind) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_list_failed".into(), message }),
                }
            },
            "minecraft.instances.native.modpack.update.check" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(modpack_updates::check(&root, instance)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_native_modpack_update_check_failed".into(), message }),
                }
            },
            "minecraft.instances.native.modpack.update.apply" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let version = request.params.get("version_id").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(modpack_updates::apply(&root, instance, version)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_native_modpack_update_apply_failed".into(), message }),
                }
            },
            "minecraft.instances.native.content.pin" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let provider = request.params.get("provider").and_then(Value::as_str).unwrap_or("");
                let project = request.params.get("project_id").and_then(Value::as_str).unwrap_or("");
                let pinned = request.params.get("pinned").and_then(Value::as_bool);
                match pinned {
                    Some(pinned) => match content::set_pinned(&root, instance, provider, project, pinned) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_pin_failed".into(), message }),
                    },
                    None => Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "pinned must be true or false".into() }),
                }
            },
            "minecraft.instances.native.content.update" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let provider = request.params.get("provider").and_then(Value::as_str).unwrap_or("");
                let project = request.params.get("project_id").and_then(Value::as_str).unwrap_or("");
                let version = request.params.get("version_id").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(content::apply_update(&root, instance, provider, project, version)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_update_failed".into(), message }),
                }
            },
            "minecraft.instances.native.content.updates.check" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(content::check_updates(&root, instance)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_update_check_failed".into(), message }),
                }
            },
            "minecraft.instances.native.content.search" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let provider = request.params.get("provider").and_then(Value::as_str).unwrap_or("");
                let query = request.params.get("query").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(content::search(&root, instance, provider, query)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_search_failed".into(), message }),
                }
            },
            "minecraft.instances.native.content.install" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let provider = request.params.get("provider").and_then(Value::as_str).unwrap_or("");
                let project = request.params.get("project_id").and_then(Value::as_str).unwrap_or("");
                let version = request.params.get("version_id").and_then(Value::as_str).unwrap_or("");
                match runtime.block_on(content::install(&root, instance, provider, project, version)) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_install_failed".into(), message }),
                }
            },
            "minecraft.instances.native.content.toggle" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let kind = request.params.get("content_type").and_then(Value::as_str).unwrap_or("");
                let path = request.params.get("file_path").and_then(Value::as_str).unwrap_or("");
                let enabled = request.params.get("enabled").and_then(Value::as_bool);
                match enabled {
                    Some(enabled) => match content::toggle(&root, instance, kind, path, enabled) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_toggle_failed".into(), message }),
                    },
                    None => Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "enabled must be true or false".into() }),
                }
            },
            "minecraft.instances.native.content.remove" => {
                let instance = request.params.get("instance_name").and_then(Value::as_str).unwrap_or("");
                let kind = request.params.get("content_type").and_then(Value::as_str).unwrap_or("");
                let path = request.params.get("file_path").and_then(Value::as_str).unwrap_or("");
                match content::remove(&root, instance, kind, path) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "minecraft_content_remove_failed".into(), message }),
                }
            },
            "minecraft.theseus.health" => match runtime.block_on(theseus_bridge::request(&root, "runtime.health", json!({}))) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_runtime_unavailable".into(), message }),
            },
            "minecraft.theseus.instances.launch" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                if instance_id.is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id is required".into() })
                } else {
                    match runtime.block_on(auth::require_theseus_signed_in(&root)) {
                        Err(message) => Outcome::Error(ProtocolError { code: "minecraft_auth_required".into(), message }),
                        Ok(()) => match runtime.block_on(theseus_bridge::request(&root, "instances.launch", json!({"instance_id": instance_id}))) {
                            Ok(value) => Outcome::Success(value),
                            Err(message) => Outcome::Error(ProtocolError { code: "theseus_launch_failed".into(), message }),
                        }
                    }
                }
            },
            "minecraft.theseus.instances.stop" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                if instance_id.is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id is required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.stop", json!({"instance_id": instance_id}))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_stop_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.processes.list" => match runtime.block_on(theseus_bridge::request(&root, "processes.list", json!({}))) {
                Ok(value) => Outcome::Success(json!({"processes": value})),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_process_list_failed".into(), message }),
            },
            "minecraft.theseus.processes.kill" => match runtime.block_on(theseus_bridge::request(&root, "processes.kill", request.params.clone())) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_process_kill_failed".into(), message }),
            },
            "minecraft.theseus.account.begin_login" => match runtime.block_on(theseus_bridge::request(&root, "auth.begin_login", json!({}))) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_login_begin_failed".into(), message }),
            },
            "minecraft.theseus.account.finish_login" => match runtime.block_on(theseus_bridge::request(&root, "auth.finish_login", request.params.clone())) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_login_finish_failed".into(), message }),
            },
            "minecraft.theseus.account.users" => match runtime.block_on(theseus_bridge::request(&root, "auth.users", json!({}))) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_account_list_failed".into(), message }),
            },
            "minecraft.theseus.account.default_user" => match runtime.block_on(theseus_bridge::request(&root, "auth.default_user", json!({}))) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_default_account_failed".into(), message }),
            },
            "minecraft.theseus.account.set_default_user" => match runtime.block_on(theseus_bridge::request(&root, "auth.set_default_user", request.params.clone())) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_set_default_account_failed".into(), message }),
            },
            "minecraft.theseus.account.remove_user" => match runtime.block_on(theseus_bridge::request(&root, "auth.remove_user", request.params.clone())) {
                Ok(value) => Outcome::Success(value),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_remove_account_failed".into(), message }),
            },
            "minecraft.theseus.instances.rename" | "minecraft.theseus.instances.settings.get" | "minecraft.theseus.instances.settings.update"
            | "minecraft.theseus.instances.remove" | "minecraft.theseus.instances.duplicate"
            | "minecraft.theseus.instances.path" => {
                let method = match request.method.as_str() {
                    "minecraft.theseus.instances.rename" => "instances.rename",
                    "minecraft.theseus.instances.settings.get" => "instances.settings.get",
                    "minecraft.theseus.instances.settings.update" => "instances.settings.update",
                    "minecraft.theseus.instances.remove" => "instances.remove",
                    "minecraft.theseus.instances.duplicate" => "instances.duplicate",
                    _ => "instances.path",
                };
                match runtime.block_on(theseus_bridge::request(&root, method, request.params.clone())) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "theseus_instance_operation_failed".into(), message }),
                }
            },
            "minecraft.theseus.instances.list" => match runtime.block_on(theseus_bridge::request(&root, "instances.list", json!({}))) {
                Ok(value) => {
                    let all = value.as_array().cloned().unwrap_or_default();
                    let modpacks = all.into_iter().filter_map(|metadata| {
                        let link = metadata.get("link")?;
                        let is_modpack = link.get("modrinth_modpack").is_some()
                            || link.get("server_project_modpack").is_some()
                            || link.get("imported_modpack").is_some();
                        if !is_modpack { return None; }
                        let instance = metadata.get("instance")?;
                        let content = metadata.get("applied_content_set")?;
                        let id = instance.get("id")?.as_str()?;
                        let name = instance.get("name")?.as_str()?;
                        let game_version = content.get("game_version").and_then(Value::as_str).unwrap_or("Unknown");
                        let loader = content.get("loader").and_then(Value::as_str).unwrap_or("vanilla");
                        let loader_version = content.get("loader_version").and_then(Value::as_str).unwrap_or("");
                        let install_stage = instance.get("install_stage").cloned().unwrap_or(Value::Null);
                        Some(json!({
                            "id": id, "name": name,
                            "minecraft_version": game_version,
                            "loader": loader,
                            "loader_version": loader_version,
                            "pack_summary": format!("{game_version} · {loader} {loader_version}").trim(),
                            "install_stage": install_stage,
                            "link": link,
                            "launch_blocked": metadata.get("launch_blocked").and_then(Value::as_bool).unwrap_or(false)
                        }))
                    }).collect::<Vec<_>>();
                    let modpack_ids = modpacks.iter().filter_map(|item| item.get("id").cloned()).collect::<Vec<_>>();
                    Outcome::Success(json!({"instances": modpacks, "modpacks": modpacks, "modpack_ids": modpack_ids, "backend": "theseus"}))
                },
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_instance_list_failed".into(), message }),
            },
            "minecraft.theseus.instances.modpack.info" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                if instance_id.is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id is required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.linked_modpack_info", json!({"instance_id": instance_id}))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_modpack_update_info_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.instances.modpack.preview_update"
            | "minecraft.theseus.instances.modpack.apply_update" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                let method = if request.method.ends_with("preview_update") {
                    "packs.preview_update"
                } else {
                    "packs.apply_update"
                };
                if instance_id.is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id is required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, method, json!({"instance_id": instance_id}))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_modpack_update_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.instances.content.toggle" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                let project_path = request.params.get("project_path").and_then(Value::as_str).unwrap_or("");
                let enabled = request.params.get("enabled").and_then(Value::as_bool);
                if instance_id.is_empty() || project_path.is_empty() || enabled.is_none() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id, project_path and enabled are required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.content.toggle", json!({
                        "instance_id": instance_id, "project_path": project_path, "enabled": enabled
                    }))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_content_toggle_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.instances.content.remove" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                let project_path = request.params.get("project_path").and_then(Value::as_str).unwrap_or("");
                if instance_id.is_empty() || project_path.is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id and project_path are required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.content.remove", json!({
                        "instance_id": instance_id, "project_path": project_path
                    }))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_content_remove_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.instances.content.preview_install" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                let mut install_request = request.params.get("install_request").cloned().unwrap_or(Value::Null);
                if let Some(fields) = install_request.as_object_mut() {
                    if fields.get("version_id").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty() {
                        fields.remove("version_id");
                    }
                }
                if instance_id.is_empty() || install_request.is_null()
                    || install_request.get("project_id").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id and a valid install_request with project_id are required".into() })
                } else if install_request.get("content_type").and_then(Value::as_str) != Some("mod") {
                    Outcome::Error(ProtocolError { code: "unsupported_content_type".into(), message: "Only Modrinth mods can be previewed for an instance through this operation".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.content.preview_install", json!({
                        "instance_id": instance_id, "install_request": install_request
                    }))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_content_preview_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.instances.content.install" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                let mut install_request = request.params.get("install_request").cloned().unwrap_or(Value::Null);
                // Match the preview, which drops a blank version: approval compares the exact request.
                if let Some(fields) = install_request.as_object_mut() {
                    if fields.get("version_id").and_then(Value::as_str).is_some_and(|id| id.trim().is_empty()) {
                        fields.remove("version_id");
                    }
                }
                if instance_id.is_empty() || install_request.is_null() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id and a valid install_request with project_id are required".into() })
                } else if install_request.get("content_type").and_then(Value::as_str) != Some("mod") {
                    Outcome::Error(ProtocolError { code: "unsupported_content_type".into(), message: "Only Modrinth mods can be added to an instance through this operation".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.content.install", json!({
                        "instance_id": instance_id, "install_request": install_request
                    }))) {
                        Ok(value) => Outcome::Success(value),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_content_install_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.instances.content.search" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                let query = request.params.get("query").and_then(Value::as_str).unwrap_or("").trim();
                if instance_id.is_empty() || query.is_empty() || query.len() > 200 || query.chars().any(char::is_control) {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id and a valid search query are required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.list", json!({}))) {
                        Ok(instances) => {
                            let selected = normalize_theseus_instances(instances).and_then(|items| items.into_iter().find(|item|
                                item.get("instance").and_then(|instance| instance.get("id")).and_then(Value::as_str) == Some(instance_id)
                            ));
                            match selected.as_ref() {
                                Some(metadata) => {
                                    let content = metadata.get("applied_content_set");
                                    let game_version = content.and_then(|value| value.get("game_version")).and_then(Value::as_str).unwrap_or("");
                                    let loader = content.and_then(|value| value.get("loader")).and_then(Value::as_str).unwrap_or("vanilla");
                                    if game_version.is_empty() {
                                        Outcome::Error(ProtocolError { code: "instance_version_missing".into(), message: "The selected instance has no resolved Minecraft version yet".into() })
                                    } else {
                                        let mut facets = vec![vec!["project_type:mod".to_owned()], vec![format!("versions:{game_version}")]];
                                        if matches!(loader, "fabric" | "forge" | "neoforge" | "quilt") {
                                            facets.push(vec![format!("categories:{loader}")]);
                                        }
                                        let facets = serde_json::to_string(&facets).unwrap_or_else(|_| "[]".into());
                                        let result = runtime.block_on(async {
                                            reqwest::Client::builder().user_agent("Ferrum-Launcher/1.0")
                                                .timeout(std::time::Duration::from_secs(12)).build()
                                                .map_err(|error| error.to_string())?
                                                .get("https://api.modrinth.com/v2/search")
                                                .query(&[("query", query), ("facets", facets.as_str()), ("limit", "30")])
                                                .send().await.map_err(|error| format!("Could not contact Modrinth: {error}"))?
                                                .error_for_status().map_err(|error| format!("Modrinth search failed: {error}"))?
                                                .json::<Value>().await.map_err(|error| format!("Invalid Modrinth response: {error}"))
                                        });
                                        match result {
                                            Ok(body) => {
                                                let results = body.get("hits").and_then(Value::as_array).into_iter().flatten().filter_map(|hit| {
                                                    let project_id = hit.get("project_id").and_then(Value::as_str)?;
                                                    let slug = hit.get("slug").and_then(Value::as_str)?;
                                                    let title = hit.get("title").and_then(Value::as_str)?;
                                                    let latest_version = hit.get("latest_version").and_then(Value::as_str).unwrap_or("");
                                                    let versions = if latest_version.is_empty() { Vec::<String>::new() } else {
                                                        vec![latest_version.to_owned()]
                                                    };
                                                    Some(json!({
                                                        "project_id": project_id, "slug": slug, "title": title,
                                                        "description": hit.get("description").and_then(Value::as_str).unwrap_or(""),
                                                        "downloads": hit.get("downloads").and_then(Value::as_u64).unwrap_or(0),
                                                        "icon_url": hit.get("icon_url").cloned().unwrap_or(Value::Null),
                                                        "project_url": format!("https://modrinth.com/mod/{slug}"),
                                                        "versions": versions,
                                                        "default_version": latest_version
                                                    }))
                                                }).collect::<Vec<_>>();
                                                let count = results.len();
                                                Outcome::Success(json!({"results": results, "count": count, "minecraft_version": game_version, "loader": loader}))
                                            }
                                            Err(message) => Outcome::Error(ProtocolError { code: "theseus_mod_search_failed".into(), message }),
                                        }
                                    }
                                }
                                None => Outcome::Error(ProtocolError { code: "instance_not_found".into(), message: "The selected Theseus instance was not found".into() })
                            }
                        }
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_instance_list_failed".into(), message })
                    }
                }
            },
            "minecraft.theseus.instances.content.list" => {
                let instance_id = request.params.get("instance_id").and_then(Value::as_str).unwrap_or("");
                if instance_id.is_empty() {
                    Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "instance_id is required".into() })
                } else {
                    match runtime.block_on(theseus_bridge::request(&root, "instances.content.list", json!({"instance_id": instance_id}))) {
                        Ok(value) => Outcome::Success(json!({"items": value, "backend": "theseus"})),
                        Err(message) => Outcome::Error(ProtocolError { code: "theseus_content_list_failed".into(), message }),
                    }
                }
            },
            "minecraft.theseus.modpacks.preview" => {
                let location = request.params.get("location").cloned().unwrap_or(Value::Null);
                match runtime.block_on(theseus_bridge::request(&root, "packs.preview", json!({"location": location}))) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "theseus_modpack_preview_failed".into(), message }),
                }
            },
            "minecraft.theseus.modpacks.install" => {
                let location = request.params.get("location").cloned().unwrap_or(Value::Null);
                let post_install_edit = request.params.get("post_install_edit").cloned().unwrap_or(Value::Null);
                match runtime.block_on(theseus_bridge::request(&root, "packs.install_modrinth", json!({
                    "location": location,
                    "post_install_edit": post_install_edit
                }))) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "theseus_modpack_install_failed".into(), message }),
                }
            },
            "minecraft.theseus.jobs.list" => match runtime.block_on(theseus_bridge::request(&root, "jobs.list", request.params.clone())) {
                Ok(value) => Outcome::Success(json!({"jobs": value})),
                Err(message) => Outcome::Error(ProtocolError { code: "theseus_jobs_list_failed".into(), message }),
            },
            "minecraft.theseus.jobs.get" | "minecraft.theseus.jobs.cancel"
            | "minecraft.theseus.jobs.pause" | "minecraft.theseus.jobs.resume"
            | "minecraft.theseus.jobs.retry" => {
                let method = match request.method.as_str() {
                    "minecraft.theseus.jobs.get" => "jobs.get",
                    "minecraft.theseus.jobs.cancel" => "jobs.cancel",
                    "minecraft.theseus.jobs.pause" => "jobs.pause",
                    "minecraft.theseus.jobs.resume" => "jobs.resume",
                    _ => "jobs.retry",
                };
                match runtime.block_on(theseus_bridge::request(&root, method, request.params.clone())) {
                    Ok(value) => Outcome::Success(value),
                    Err(message) => Outcome::Error(ProtocolError { code: "theseus_job_operation_failed".into(), message }),
                }
            },
            
            "fme.project.create" => {
                let path = request.params.get("project_path").and_then(Value::as_str);
                let name = request.params.get("name").and_then(Value::as_str);
                let minecraft = request.params.get("minecraft_version").and_then(Value::as_str);
                let loader = request.params.get("loader").and_then(Value::as_str).unwrap_or("neoforge");
                let loader_version = request.params.get("loader_version").and_then(Value::as_str);
                let author = request.params.get("author").and_then(Value::as_str);
                match (path, name, minecraft) {
                    (Some(path), Some(name), Some(minecraft)) => match create_fme_project(
                        Path::new(path), name, minecraft, loader, loader_version, author
                    ) {
                        Ok(manifest) => Outcome::Success(json!({"created":true,"engine":"fme","manifest":manifest,"manifest_file":fme::MANIFEST_FILE})),
                        Err(message) => Outcome::Error(ProtocolError { code:"fme_project_create_failed".into(), message }),
                    },
                    _ => Outcome::Error(ProtocolError { code:"invalid_argument".into(), message:"project_path, name and minecraft_version are required".into() }),
                }
            },
            "fme.project.inspect" => {
                match request.params.get("project_path").and_then(Value::as_str) {
                    Some(path) if path.trim().is_empty() || matches!(path.trim(), "." | "./") => {
                        Outcome::Success(json!({
                            "engine":"fme",
                            "project_selected":false,
                            "message":"Choose an FME project folder or create a new project to inspect it.",
                            "mods":[],
                            "managed_files":[],
                            "resource_packs":[],
                            "managed_resource_packs":[],
                            "resource_pack_count":0,
                            "shader_packs":[],
                            "shader_pack_count":0,
                            "mod_count":0,
                            "dependency_count":0,
                            "lock_present":false,
                            "lock_valid":false
                        }))
                    }
                    Some(path) => {
                        let root = Path::new(path);
                        let result = (|| -> Result<Value, String> {
                            let meta = fs::symlink_metadata(root).map_err(|e| {
                                if e.kind() == io::ErrorKind::NotFound {
                                    format!("FME project directory does not exist: {}. Create a project or select an existing project folder.", root.display())
                                } else {
                                    format!("could not inspect FME project directory: {e}")
                                }
                            })?;
                            if meta.file_type().is_symlink() || !meta.is_dir() { return Err("FME project path must be a real directory".into()); }
                            let manifest_path = root.join(fme::MANIFEST_FILE);
                            let bytes = fs::read(&manifest_path).map_err(|e| {
                                if e.kind() == io::ErrorKind::NotFound {
                                    format!("No FME manifest was found in {}. Select a folder containing {} or create a new FME project.", root.display(), fme::MANIFEST_FILE)
                                } else {
                                    format!("could not read FME manifest: {e}")
                                }
                            })?;
                            let contents = std::str::from_utf8(&bytes).map_err(|_| "FME manifest is not UTF-8".to_owned())?;
                            let manifest = fme::Manifest::parse(contents).map_err(|issues| issues.into_iter()
                                .map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; "))?;
                            let lock_path = root.join(fme::LOCK_FILE);
                            let lock_valid = match fs::symlink_metadata(&lock_path) {
                                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 16 * 1024 * 1024 => false,
                                Ok(_) => fs::read_to_string(&lock_path).ok().and_then(|text| fme::Lockfile::parse(&text).ok())
                                    .is_some_and(|lock| lock.validate_against(&manifest, &bytes).is_empty() && lock.verify_files(root).is_empty()),
                                Err(_) => false,
                            };
                            let dependencies = manifest.mods.iter().map(|dependency| managed_asset_value(dependency, None)).collect::<Vec<_>>();
                            let mods = manifest.mods.iter().filter(|dependency| fme::asset_type_for_path(&dependency.path) == "mod").map(|dependency| managed_asset_value(dependency, None)).collect::<Vec<_>>();
                            let mod_count = mods.len();
                            let resource_packs = scan_resource_packs(root, &manifest)?;
                            let managed_resource_packs = manifest.mods.iter().filter(|dependency|
                                fme::asset_type_for_path(&dependency.path) == "resource_pack")
                                .map(|dependency| managed_asset_value(dependency, None)).collect::<Vec<_>>();
                            let resource_pack_count = resource_packs.len();
                            let shader_packs = manifest.mods.iter().filter(|dependency| fme::asset_type_for_path(&dependency.path) == "shader_pack").map(|dependency| managed_asset_value(dependency, None)).collect::<Vec<_>>();
                            let shader_pack_count = shader_packs.len();
                            Ok(json!({"engine":"fme","manifest":contents,"pack":manifest.pack,"minecraft":manifest.minecraft,"mods":mods,"managed_files":dependencies,"mod_count":mod_count,"dependency_count":manifest.mods.len(),"resource_packs":resource_packs,"managed_resource_packs":managed_resource_packs,"resource_pack_count":resource_pack_count,"shader_packs":shader_packs,"shader_pack_count":shader_pack_count,"dependency_options":manifest.mods.iter().map(|dependency| { let provider = match &dependency.provider { fme::Provider::Modrinth => "modrinth", fme::Provider::CurseForge => "curseforge", fme::Provider::Direct => "direct" }; format!("{provider}:{}", dependency.project_id) }).collect::<Vec<_>>(),"lock_valid":lock_valid,"lock_present":lock_path.is_file()}))
                        })();
                        match result {
                            Ok(value) => Outcome::Success(value),
                            Err(message) => Outcome::Error(ProtocolError { code:"fme_project_inspect_failed".into(), message }),
                        }
                    }
                    None => Outcome::Error(ProtocolError { code:"invalid_argument".into(), message:"project_path is required".into() }),
                }
            },
            "fme.provider.search" => {
                let path = request.params.get("project_path").and_then(Value::as_str);
                let provider = request.params.get("provider").and_then(Value::as_str).unwrap_or("modrinth");
                let query = request.params.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = request.params.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 50) as u32;
                let result = (|| -> Result<Vec<Value>, String> {
                    let path = path.ok_or_else(|| "project_path is required".to_owned())?;
                    let root = Path::new(path);
                    let meta = fs::symlink_metadata(root).map_err(|e| e.to_string())?;
                    if meta.file_type().is_symlink() || !meta.is_dir() { return Err("FME project path must be a real directory".into()); }
                    let contents = fs::read_to_string(root.join(fme::MANIFEST_FILE)).map_err(|e| format!("could not read FME manifest: {e}"))?;
                    let manifest = fme::Manifest::parse(&contents).map_err(|issues| issues.into_iter().map(|issue| format!("{}: {}",issue.field,issue.message)).collect::<Vec<_>>().join("; "))?;
                    match provider {
                        "modrinth" => runtime.block_on(fme_resolver::search_modrinth_projects(query, &manifest, limit)).map_err(|e|e.to_string()),
                        "curseforge" => {
                            let key = auth::curseforge_api_key().map_err(|e| format!("CurseForge API key is required: {e}"))?;
                            runtime.block_on(fme_resolver::search_curseforge_projects(query, &manifest, &key, limit)).map_err(|e|e.to_string())
                        },
                        _ => Err("provider must be modrinth or curseforge".into())
                    }
                })();
                match result {
                    Ok(results) => Outcome::Success(json!({"provider":provider,"results":results})),
                    Err(message) => Outcome::Error(ProtocolError { code:"fme_provider_search_failed".into(), message }),
                }
            },
            "fme.provider.versions" => {
                let path = request.params.get("project_path").and_then(Value::as_str);
                let provider = request.params.get("provider").and_then(Value::as_str).unwrap_or("modrinth");
                let project_id = request.params.get("project_id").and_then(Value::as_str).unwrap_or("");
                let limit = request.params.get("limit").and_then(Value::as_u64).unwrap_or(30).clamp(1, 100) as u32;
                let result = (|| -> Result<Vec<Value>, String> {
                    let path = path.ok_or_else(|| "project_path is required".to_owned())?;
                    let root = Path::new(path);
                    let meta = fs::symlink_metadata(root).map_err(|e| e.to_string())?;
                    if meta.file_type().is_symlink() || !meta.is_dir() { return Err("FME project path must be a real directory".into()); }
                    let contents = fs::read_to_string(root.join(fme::MANIFEST_FILE)).map_err(|e| format!("could not read FME manifest: {e}"))?;
                    let manifest = fme::Manifest::parse(&contents).map_err(|issues| issues.into_iter().map(|issue| format!("{}: {}",issue.field,issue.message)).collect::<Vec<_>>().join("; "))?;
                    match provider {
                        "modrinth" => runtime.block_on(fme_resolver::list_modrinth_project_versions(project_id, &manifest, limit)).map_err(|e|e.to_string()),
                        "curseforge" => {
                            let key = auth::curseforge_api_key().map_err(|e| format!("CurseForge API key is required: {e}"))?;
                            runtime.block_on(fme_resolver::list_curseforge_project_versions(project_id, &manifest, &key, limit)).map_err(|e|e.to_string())
                        },
                        _ => Err("provider must be modrinth or curseforge".into())
                    }
                })();
                match result {
                    Ok(versions) => Outcome::Success(json!({"provider":provider,"project_id":project_id,"versions":versions})),
                    Err(message) => Outcome::Error(ProtocolError { code:"fme_provider_versions_failed".into(), message }),
                }
            },
            "fme.mods.add" => {
                let path = request.params.get("project_path").and_then(Value::as_str);
                let provider = request.params.get("provider").and_then(Value::as_str);
                let project_id = request.params.get("project_id").and_then(Value::as_str);
                let version_id = request.params.get("version_id").and_then(Value::as_str);
                let destination = request.params.get("path").and_then(Value::as_str);
                let side = request.params.get("side").and_then(Value::as_str).unwrap_or("both");
                let required = request.params.get("required").and_then(Value::as_bool).unwrap_or(true);
                match (path, provider, project_id, version_id, destination) {
                    (Some(path), Some(provider), Some(project_id), Some(version_id), Some(destination)) => {
                        let result = mutate_fme_project(Path::new(path), |manifest| {
                            let provider = match provider {
                                "modrinth" => fme::Provider::Modrinth,
                                "curseforge" => fme::Provider::CurseForge,
                                "direct" => fme::Provider::Direct,
                                _ => return Err("provider must be modrinth, curseforge or direct".into()),
                            };
                            let side = match side {
                                "both" => fme::ModSide::Both,
                                "client" => fme::ModSide::Client,
                                "server" => fme::ModSide::Server,
                                _ => return Err("side must be both, client or server".into()),
                            };
                            manifest.mods.push(fme::ModDependency {
                                enabled:true, provider, project_id:project_id.trim().to_owned(), version_id:version_id.trim().to_owned(),
                                path:destination.trim().to_owned(), direct_url:None, expected_size:None, expected_hashes:Default::default(), side, required, pinned:false
                            });
                            Ok(())
                        });
                        match result {
                            Ok(manifest) => Outcome::Success(json!({"added":true,"engine":"fme","mod_count":manifest.mods.len(),"mods":manifest.mods})),
                            Err(message) => Outcome::Error(ProtocolError { code:"fme_mod_add_failed".into(), message }),
                        }
                    }
                    _ => Outcome::Error(ProtocolError { code:"invalid_argument".into(), message:"project_path, provider, project_id, version_id and path are required".into() }),
                }
            },
            "fme.mods.remove" => {
                let path = request.params.get("project_path").and_then(Value::as_str);
                let provider = request.params.get("provider").and_then(Value::as_str);
                let project_id = request.params.get("project_id").and_then(Value::as_str);
                match (path, provider, project_id) {
                    (Some(path), Some(provider), Some(project_id)) => {
                        let result = mutate_fme_project(Path::new(path), |manifest| {
                            let before = manifest.mods.len();
                            manifest.mods.retain(|dependency| {
                                let provider_matches = match (&dependency.provider, provider) {
                                    (fme::Provider::Modrinth,"modrinth") => true,
                                    (fme::Provider::CurseForge,"curseforge") => true,
                                    (fme::Provider::Direct,"direct") => true,
                                    _ => false,
                                };
                                !(provider_matches && dependency.project_id == project_id)
                            });
                            if before == manifest.mods.len() { return Err("no matching managed mod was found".into()); }
                            Ok(())
                        });
                        match result {
                            Ok(manifest) => Outcome::Success(json!({"removed":true,"mod_count":manifest.mods.len(),"mods":manifest.mods,"note":"The old artifact is now unmanaged and was left on disk. Reinstall or clean it up separately."})),
                            Err(message) => Outcome::Error(ProtocolError { code:"fme_mod_remove_failed".into(), message }),
                        }
                    }
                    _ => Outcome::Error(ProtocolError { code:"invalid_argument".into(), message:"project_path, provider and project_id are required".into() }),
                }
            },
            "fme.mods.set_policy" => {
                let path = request.params.get("project_path").and_then(Value::as_str);
                let dependency_key = request.params.get("dependency").and_then(Value::as_str);
                let (selected_provider, selected_project_id) = dependency_key
                    .and_then(|value| value.split_once(':'))
                    .map(|(provider, project_id)| (Some(provider), Some(project_id)))
                    .unwrap_or((None, None));
                let provider = request.params.get("provider").and_then(Value::as_str).or(selected_provider);
                let project_id = request.params.get("project_id").and_then(Value::as_str).or(selected_project_id);
                let pinned = request.params.get("pinned").and_then(Value::as_bool);
                let required = request.params.get("required").and_then(Value::as_bool);
                match (path, provider, project_id) {
                    (Some(path), Some(provider), Some(project_id)) if pinned.is_some() || required.is_some() => {
                        let result = mutate_fme_project(Path::new(path), |manifest| {
                            let mut found = false;
                            for dependency in &mut manifest.mods {
                                let matches = match (&dependency.provider, provider) {
                                    (fme::Provider::Modrinth,"modrinth") => true,
                                    (fme::Provider::CurseForge,"curseforge") => true,
                                    (fme::Provider::Direct,"direct") => true,
                                    _ => false,
                                } && dependency.project_id == project_id;
                                if matches {
                                    found = true;
                                    if let Some(value) = pinned { dependency.pinned = value; }
                                    if let Some(value) = required { dependency.required = value; }
                                }
                            }
                            if !found { return Err("no matching managed mod was found".into()); }
                            Ok(())
                        });
                        match result {
                            Ok(manifest) => Outcome::Success(json!({"updated":true,"mods":manifest.mods,"note":"Manifest changed; the previous lockfile was invalidated. Resolve and install the project again."})),
                            Err(message) => Outcome::Error(ProtocolError { code:"fme_mod_policy_failed".into(), message }),
                        }
                    }
                    _ => Outcome::Error(ProtocolError { code:"invalid_argument".into(), message:"project_path, a dependency selection (or provider and project_id), and at least one of pinned or required are required".into() }),
                }
            },
            "fme.manifest.validate" => {
                match request.params.get("contents").and_then(Value::as_str) {
                    Some(contents) => match fme::Manifest::parse(contents) {
                        Ok(manifest) => Outcome::Success(json!({
                            "valid": true,
                            "schema": manifest.schema,
                            "pack": manifest.pack,
                            "minecraft": manifest.minecraft,
                            "mod_count": manifest.mods.len(),
                            "manifest_file": fme::MANIFEST_FILE
                        })),
                        Err(issues) => Outcome::Success(json!({
                            "valid": false,
                            "issues": issues.into_iter().map(|issue| json!({
                                "field": issue.field,
                                "message": issue.message
                            })).collect::<Vec<_>>()
                        })),
                    },
                    None => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "contents must be a TOML string".into(),
                    }),
                }
            }
            "fme.export.mrpack" => {
                let project_path = request.params.get("project_path").and_then(Value::as_str);
                let destination_path = request.params.get("destination_path").and_then(Value::as_str);
                match (project_path, destination_path) {
                    (Some(project_path), Some(destination_path)) => match fme_archive::export_mrpack(
                        Path::new(project_path), Path::new(destination_path)
                    ) {
                        Ok(summary) => Outcome::Success(json!(summary)),
                        Err(message) => Outcome::Error(ProtocolError { code: "fme_mrpack_export_failed".into(), message }),
                    },
                    _ => Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "project_path and destination_path must be strings".into() }),
                }
            }
            "fme.export.curseforge" => {
                let project_path = request.params.get("project_path").and_then(Value::as_str);
                let destination_path = request.params.get("destination_path").and_then(Value::as_str);
                match (project_path, destination_path) {
                    (Some(project_path), Some(destination_path)) => match fme_archive::export_curseforge(
                        Path::new(project_path), Path::new(destination_path)
                    ) {
                        Ok(summary) => Outcome::Success(json!(summary)),
                        Err(message) => Outcome::Error(ProtocolError { code: "fme_curseforge_export_failed".into(), message }),
                    },
                    _ => Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "project_path and destination_path must be strings".into() }),
                }
            }
            "fme.import.packwiz" => {
                let source_path = request.params.get("source_path").and_then(Value::as_str);
                let project_path = request.params.get("project_path").and_then(Value::as_str);
                match (source_path, project_path) {
                    (Some(source), Some(project)) => match packwiz_fme::import(Path::new(source), Path::new(project)) {
                        Ok(summary) => Outcome::Success(json!(summary)),
                        Err(message) => Outcome::Error(ProtocolError { code: "fme_packwiz_import_failed".into(), message }),
                    },
                    _ => Outcome::Error(ProtocolError { code: "invalid_argument".into(), message: "source_path and project_path must be strings".into() }),
                }
            }
            "fme.import.curseforge" => {
                let archive_path = request.params.get("archive_path").and_then(Value::as_str);
                let project_path = request.params.get("project_path").and_then(Value::as_str);
                match (archive_path, project_path) {
                    (Some(archive_path), Some(project_path)) => {
                        let api_key = auth::curseforge_api_key().ok();
                        match runtime.block_on(fme_archive::import_curseforge(
                            Path::new(archive_path), Path::new(project_path), api_key.as_deref()
                        )) {
                            Ok(summary) => Outcome::Success(json!(summary)),
                            Err(message) => Outcome::Error(ProtocolError {
                                code: "fme_curseforge_import_failed".into(),
                                message,
                            }),
                        }
                    }
                    _ => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "archive_path and project_path must be strings".into(),
                    }),
                }
            }
            "fme.import.mrpack" => {
                let archive_path = request.params.get("archive_path").and_then(Value::as_str);
                let project_path = request.params.get("project_path").and_then(Value::as_str);
                match (archive_path, project_path) {
                    (Some(archive_path), Some(project_path)) => {
                        match runtime.block_on(fme_archive::import_mrpack(
                            Path::new(archive_path), Path::new(project_path)
                        )) {
                            Ok(summary) => Outcome::Success(json!(summary)),
                            Err(message) => Outcome::Error(ProtocolError {
                                code: "fme_mrpack_import_failed".into(),
                                message,
                            }),
                        }
                    }
                    _ => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "archive_path and project_path must be strings".into(),
                    }),
                }
            }
            "fme.resolve.modrinth" => {
                match request.params.get("manifest_contents").and_then(Value::as_str) {
                    Some(contents) => match fme::Manifest::parse(contents) {
                        Ok(manifest) => match runtime.block_on(fme_resolver::resolve_manifest_with_dependencies_and_key(&manifest, auth::curseforge_api_key().ok().as_deref())) {
                            Ok((expanded_manifest, resolution)) => match toml::to_string_pretty(&expanded_manifest) {
                                Ok(expanded_contents) => Outcome::Success(json!({
                                    "resolved": true,
                                    "resolution": resolution,
                                    "expanded_manifest": expanded_contents,
                                    "dependencies_added": expanded_manifest.mods.len().saturating_sub(manifest.mods.len()),
                                    "note": "Required dependencies are resolved to exact provider versions and included in the expanded native manifest."
                                })),
                                Err(error) => Outcome::Error(ProtocolError {
                                    code: "fme_manifest_serialization_failed".into(),
                                    message: error.to_string(),
                                }),
                            },
                            Err(error) => Outcome::Error(ProtocolError {
                                code: "fme_resolution_failed".into(),
                                message: error.to_string(),
                            }),
                        },
                        Err(issues) => Outcome::Error(ProtocolError {
                            code: "invalid_manifest".into(),
                            message: issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("\\n"),
                        }),
                    },
                    None => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "manifest_contents must be a TOML string".into(),
                    }),
                }
            }
            "fme.install.project" => {
                match request.params.get("project_path").and_then(Value::as_str) {
                    Some(project_path) => {
                        let root = Path::new(project_path);
                        let manifest_path = root.join(fme::MANIFEST_FILE);
                        let result = (|| -> Result<Value, String> {
                            let root_meta = fs::symlink_metadata(root).map_err(|e| format!("could not inspect FME project: {e}"))?;
                            if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
                                return Err("FME project path must be a real directory".into());
                            }
                            let original_bytes = fs::read(&manifest_path)
                                .map_err(|e| format!("could not read FME manifest: {e}"))?;
                            let original_text = std::str::from_utf8(&original_bytes)
                                .map_err(|_| "FME manifest is not valid UTF-8".to_owned())?;
                            let manifest = fme::Manifest::parse(original_text).map_err(|issues|
                                issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; ")
                            )?;
                            let lock_path = root.join(fme::LOCK_FILE);
                            match fs::symlink_metadata(&lock_path) {
                                Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 16 * 1024 * 1024 => {
                                    return Err("existing FME lockfile is not a safe regular file".into());
                                }
                                Ok(_) => {
                                    let lock_text = fs::read_to_string(&lock_path).map_err(|e| e.to_string())?;
                                    let lock = fme::Lockfile::parse(&lock_text).map_err(|issues| issues.into_iter()
                                        .map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; "))?;
                                    let mut issues = lock.validate_against(&manifest, &original_bytes);
                                    if issues.is_empty() { issues.extend(lock.verify_files(root)); }
                                    if !issues.is_empty() {
                                        return Err(format!("existing FME lockfile is invalid: {}", issues.into_iter()
                                            .map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; ")));
                                    }
                                    return Ok(json!({
                                        "installed":true,
                                        "already_installed":true,
                                        "verified_file_count":lock.entries.len(),
                                        "lockfile":lock_text,
                                        "manifest":original_text,
                                        "notices":[]
                                    }));
                                }
                                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                                Err(error) => return Err(format!("could not inspect FME lockfile: {error}")),
                            }
                            let api_key = auth::curseforge_api_key().ok();
                            let (expanded_manifest, resolution) = runtime.block_on(
                                fme_resolver::resolve_manifest_with_dependencies_and_key(&manifest, api_key.as_deref())
                            ).map_err(|e| e.to_string())?;
                            let expanded_text = toml::to_string_pretty(&expanded_manifest)
                                .map_err(|e| format!("could not serialize resolved FME manifest: {e}"))?;
                            if expanded_manifest != manifest {
                                write_fme_manifest_atomic(&manifest_path, expanded_text.as_bytes())?;
                            }
                            let manifest_bytes = fs::read(&manifest_path).map_err(|e| e.to_string())?;
                            let lock = runtime.block_on(fme_resolver::download_and_lock(
                                &expanded_manifest, &manifest_bytes, &resolution, root
                            )).map_err(|e| e.to_string())?;
                            Ok(json!({
                                "installed": true,
                                "verified_file_count": lock.entries.len(),
                                "lockfile": lock.to_toml().unwrap_or_default(),
                                "manifest": expanded_text,
                                "notices": resolution.notices
                            }))
                        })();
                        match result {
                            Ok(value) => Outcome::Success(value),
                            Err(message) => Outcome::Error(ProtocolError { code: "fme_project_install_failed".into(), message }),
                        }
                    }
                    None => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "project_path must be a string".into(),
                    }),
                }
            }
            "fme.install.modrinth" => {
                let manifest_contents = request.params.get("manifest_contents").and_then(Value::as_str);
                let instance_path = request.params.get("instance_path").and_then(Value::as_str);
                match (manifest_contents, instance_path) {
                    (Some(contents), Some(instance_path)) => match fme::Manifest::parse(contents) {
                        Ok(manifest) => {
                            let expanded = runtime.block_on(fme_resolver::resolve_manifest_with_dependencies(&manifest));
                            match expanded {
                                Ok((expanded_manifest, resolution)) => {
                                    let expanded_contents = toml::to_string_pretty(&expanded_manifest)
                                        .map_err(|error| format!("could not serialize expanded FME manifest: {error}"));
                                    match expanded_contents {
                                        Ok(expanded_contents) => match runtime.block_on(fme_resolver::download_and_lock(
                                            &expanded_manifest, expanded_contents.as_bytes(), &resolution, Path::new(instance_path)
                                        )) {
                                            Ok(lock) => Outcome::Success(json!({
                                                "installed": true,
                                                "verified_file_count": lock.entries.len(),
                                                "lockfile": lock.to_toml().unwrap_or_default(),
                                                "expanded_manifest": expanded_contents,
                                                "dependencies_added": expanded_manifest.mods.len().saturating_sub(manifest.mods.len()),
                                                "notices": resolution.notices
                                            })),
                                            Err(error) => Outcome::Error(ProtocolError {
                                                code: "fme_install_failed".into(),
                                                message: error.to_string(),
                                            }),
                                        },
                                        Err(message) => Outcome::Error(ProtocolError {
                                            code: "fme_manifest_serialization_failed".into(),
                                            message,
                                        }),
                                    }
                                }
                                Err(error) => Outcome::Error(ProtocolError {
                                    code: "fme_resolution_failed".into(),
                                    message: error.to_string(),
                                }),
                            }
                        }
                        Err(issues) => Outcome::Error(ProtocolError {
                            code: "invalid_manifest".into(),
                            message: issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("\\n"),
                        }),
                    },
                    _ => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "manifest_contents and instance_path are required".into(),
                    }),
                }
            }
            "fme.lock.validate" => {
                let manifest_contents = request.params.get("manifest_contents").and_then(Value::as_str);
                let lock_contents = request.params.get("lock_contents").and_then(Value::as_str);
                match (manifest_contents, lock_contents) {
                    (Some(manifest_contents), Some(lock_contents)) => {
                        let manifest = fme::Manifest::parse(manifest_contents);
                        let lock = fme::Lockfile::parse(lock_contents);
                        match (manifest, lock) {
                            (Ok(manifest), Ok(lock)) => {
                                let issues = lock.validate_against(&manifest, manifest_contents.as_bytes());
                                Outcome::Success(json!({
                                    "valid": issues.is_empty(),
                                    "locked_file_count": lock.entries.len(),
                                    "manifest_sha256": lock.manifest_sha256,
                                    "issues": issues.into_iter().map(|issue| json!({
                                        "field": issue.field,
                                        "message": issue.message
                                    })).collect::<Vec<_>>()
                                }))
                            }
                            (manifest, lock) => {
                                let mut issues = Vec::new();
                                if let Err(items) = manifest {
                                    issues.extend(items.into_iter().map(|issue| json!({"field":issue.field,"message":issue.message})));
                                }
                                if let Err(items) = lock {
                                    issues.extend(items.into_iter().map(|issue| json!({"field":issue.field,"message":issue.message})));
                                }
                                Outcome::Success(json!({"valid":false,"issues":issues}))
                            }
                        }
                    }
                    _ => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "manifest_contents and lock_contents must both be TOML strings".into(),
                    }),
                }
            }
            "fme.lock.verify_files" => {
                let lock_contents = request.params.get("lock_contents").and_then(Value::as_str);
                let instance_path = request.params.get("instance_path").and_then(Value::as_str);
                match (lock_contents, instance_path) {
                    (Some(lock_contents), Some(instance_path)) => match fme::Lockfile::parse(lock_contents) {
                        Ok(lock) => {
                            let issues = lock.verify_files(Path::new(instance_path));
                            Outcome::Success(json!({
                                "valid": issues.is_empty(),
                                "verified_file_count": if issues.is_empty() { lock.entries.len() } else { 0 },
                                "issues": issues.into_iter().map(|issue| json!({
                                    "field": issue.field,
                                    "message": issue.message
                                })).collect::<Vec<_>>()
                            }))
                        }
                        Err(issues) => Outcome::Success(json!({
                            "valid": false,
                            "issues": issues.into_iter().map(|issue| json!({
                                "field": issue.field,
                                "message": issue.message
                            })).collect::<Vec<_>>()
                        })),
                    },
                    _ => Outcome::Error(ProtocolError {
                        code: "invalid_argument".into(),
                        message: "lock_contents and instance_path are required".into(),
                    }),
                }
            }
            
            "minecraft.settings.preferences.get" => match read_preferences(&root) { Ok(v) => Outcome::Success(v), Err(message) => Outcome::Error(ProtocolError { code: "preferences_read_failed".into(), message }) },
            "minecraft.settings.preferences.update" => match update_preferences(&root, &request.params) { Ok(v) => Outcome::Success(v), Err(message) => Outcome::Error(ProtocolError { code: "invalid_argument".into(), message }) },
            "module.ui.describe" => match describe_module_ui(&root) {
                Ok(contribution) => Outcome::Success(contribution),
                Err(message) => Outcome::Error(ProtocolError {
                    code: "module_ui_describe_failed".into(),
                    message,
                }),
            },
            "module.describe" => Outcome::Success(json!({
                "id": ID,
                "name": "Ferrum Minecraft",
                "version": VERSION,
                "game_ids": ["minecraft"],
                "capabilities": [
                    "fme.project.create",
                    "fme.provider.search",
                    "fme.provider.versions",
                    "fme.project.inspect",
                    "fme.mods.add",
                    "fme.mods.remove",
                    "fme.mods.set_policy",
                    "fme.manifest.validate",
                    "fme.resolve.modrinth",
                    "fme.install.modrinth",
                    "fme.lock.validate",
                    "fme.lock.verify_files",
                    "fme.install.project",
                    "fme.import.mrpack",
                    "fme.import.packwiz",
                    "fme.import.curseforge",
                    "fme.export.mrpack",
                    "fme.export.curseforge",

                    "minecraft.studio.project.open",
                    "minecraft.studio.project.create",
                    "minecraft.studio.project.validate",
                    "minecraft.studio.project.refresh",
                    "minecraft.studio.project.update_metadata",
                    "minecraft.studio.mods.list",
                    "minecraft.studio.modrinth.search",
                    "minecraft.studio.modrinth.versions",
                    "minecraft.studio.modrinth.check_updates",
                    "minecraft.studio.modrinth.apply_update",
                    "minecraft.studio.modrinth.set_pin",
                    "minecraft.studio.modrinth.add",
                    "minecraft.studio.curseforge.search",
                    "minecraft.studio.curseforge.versions",
                    "minecraft.studio.curseforge.add",
                    "minecraft.studio.curseforge.check_updates",
                    "minecraft.studio.curseforge.apply_update",
                    "minecraft.studio.curseforge.set_pin",
                    "minecraft.studio.direct_url.apply_update",
                    "minecraft.account.status",
                    "minecraft.account.launch_session",
                    "minecraft.account.begin_login",
                    "minecraft.account.complete_login",
                    "minecraft.account.logout",
                    "minecraft.skin.profile",
                    "minecraft.skin.upload",
                    "minecraft.skin.reset",
                    "minecraft.skin.set_cape",
                    "minecraft.skin.remove_cape",
                    "minecraft.skin.preview_assets",
                    "minecraft.loaders.available_versions",]
            })),
            "minecraft.modpacks.search_modrinth" => {
                let query = request.params.get("query").and_then(Value::as_str).unwrap_or("").trim();
                match runtime.block_on(search_modrinth_modpacks(query)) {
                    Ok(result) => Outcome::Success(result),
                    Err(message) => Outcome::Error(ProtocolError { code: "modrinth_search_failed".into(), message }),
                }
            },
            "minecraft.modpacks.search_curseforge" => {
                let query = request.params.get("query").and_then(Value::as_str).unwrap_or("").trim();
                match auth::curseforge_api_key() {
                    Ok(api_key) => match runtime.block_on(search_curseforge_modpacks(query, &api_key)) {
                        Ok(result) => Outcome::Success(result),
                        Err(message) => Outcome::Error(ProtocolError { code:"curseforge_search_failed".into(), message }),
                    },
                    Err(message) => Outcome::Error(ProtocolError { code:"curseforge_auth_required".into(), message }),
                }
            },
            _ => Outcome::Error(ProtocolError {
                code: "unsupported_method".into(),
                message: "The Minecraft module does not implement this method yet".into(),
            }),
        };

        let mut outcome = outcome;
        if let (Outcome::Success(Value::Object(result)), Some(list)) = (&mut outcome, ui::refreshed_by(&request.method)) {
            result.insert("ui_refresh".into(), json!([list]));
        }

        write_line(
            &mut output,
            &Response {
                protocol: PROTOCOL,
                id: request.id,
                outcome,
            },
        )?;
    }
    Ok(())
}


async fn search_modrinth_modpacks(query: &str) -> Result<Value, String> {
    if query.len() > 200 || query.chars().any(char::is_control) {
        return Err("Search query is invalid or too long".into());
    }
    if query.is_empty() { return Ok(json!({"results": [], "count": 0})); }
    let client = reqwest::Client::builder()
        .user_agent("Ferrum-Launcher/1.0")
        .timeout(std::time::Duration::from_secs(12))
        .build().map_err(|error| error.to_string())?;
    let response = client.get("https://api.modrinth.com/v2/search")
        .query(&[("query", query), ("facets", r#"[["project_type:modpack"]]"#), ("limit", "20")])
        .send().await.map_err(|error| format!("Could not contact Modrinth: {error}"))?
        .error_for_status().map_err(|error| format!("Modrinth search failed: {error}"))?;
    let body: Value = response.json().await.map_err(|error| format!("Invalid Modrinth response: {error}"))?;
    let hits = body.get("hits").and_then(Value::as_array)
        .ok_or("Modrinth response did not contain search results")?;
    let results = hits.iter().filter_map(|hit| {
        let slug = hit.get("slug").and_then(Value::as_str)?;
        let title = hit.get("title").and_then(Value::as_str)?;
        let project_id = hit.get("project_id").and_then(Value::as_str)?;
        let versions = hit.get("versions").and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        let default_version = hit.get("latest_version").and_then(Value::as_str)
            .or_else(|| versions.first().copied())?;
        Some(json!({
            "project_id": project_id,
            "slug": slug,
            "title": title,
            "description": hit.get("description").and_then(Value::as_str).unwrap_or(""),
            "downloads": hit.get("downloads").and_then(Value::as_u64).unwrap_or(0),
            "icon_url": hit.get("icon_url").and_then(Value::as_str),
            "versions": versions,
            "default_version": default_version,
            "project_url": format!("https://modrinth.com/modpack/{slug}")
        }))
    }).collect::<Vec<_>>();
    let count = results.len();
    Ok(json!({"results": results, "count": count}))
}

async fn search_curseforge_modpacks(query: &str, api_key: &str) -> Result<Value, String> {
    if query.len() > 200 || query.chars().any(char::is_control) {
        return Err("Search query is invalid or too long".into());
    }
    if query.is_empty() { return Ok(json!({"results":[],"count":0})); }
    let client = reqwest::Client::builder().user_agent("Ferrum-Launcher/1.0").https_only(true)
        .build().map_err(|error| error.to_string())?;
    let response = client.get("https://api.curseforge.com/v1/mods/search")
        .header("x-api-key", api_key)
        .query(&[("gameId","432"),("classId","4471"),("searchFilter",query),("pageSize","20"),("sortField","2"),("sortOrder","desc")])
        .send().await.map_err(|error| format!("Could not contact CurseForge: {error}"))?
        .error_for_status().map_err(|error| format!("CurseForge search failed: {error}"))?;
    let body: Value = response.json().await.map_err(|error| format!("Invalid CurseForge search response: {error}"))?;
    let hits = body.get("data").and_then(Value::as_array)
        .ok_or("CurseForge response did not contain search results")?;
    let mut results = Vec::new();
    for hit in hits {
        let Some(project_id) = hit.get("id").and_then(Value::as_u64) else { continue; };
        let project_id = project_id.to_string();
        let files = hit.get("latestFilesIndexes").and_then(Value::as_array).cloned().unwrap_or_default();
        let versions = files.iter()
            .filter_map(|file| {
                let id = file.get("fileId").and_then(Value::as_u64)?;
                Some(id.to_string())
            })
            .collect::<Vec<_>>();
        if versions.is_empty() { continue; }
        let default_version = files.iter()
            .find(|file| file.get("releaseType").and_then(Value::as_u64)==Some(1))
            .or_else(||files.first())
            .and_then(|file| {
                let id = file.get("fileId").and_then(Value::as_u64)?;
                Some(id.to_string())
            });
        results.push(json!({
            "project_id":project_id,
            "title":hit.get("name").and_then(Value::as_str).unwrap_or(""),
            "slug":hit.get("slug").and_then(Value::as_str).unwrap_or(""),
            "description":hit.get("summary").and_then(Value::as_str).unwrap_or(""),
            "downloads":hit.get("downloadCount").and_then(Value::as_u64).unwrap_or(0),
            "icon_url":hit.get("logo").and_then(|logo|logo.get("url")).and_then(Value::as_str),
            "versions":versions,
            "default_version":default_version,
            "project_url":format!("https://www.curseforge.com/minecraft/modpacks/{}",hit.get("slug").and_then(Value::as_str).unwrap_or(&project_id))
        }));
    }
    let count=results.len();
    Ok(json!({"results":results,"count":count}))
}

async fn available_minecraft_versions() -> Result<Vec<String>, String> {
    let client = reqwest::Client::builder().user_agent("Ferrum-Launcher/1.0").build()
        .map_err(|e| format!("could not create Minecraft version client: {e}"))?;
    let manifest: Value = client.get("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json").send().await
        .map_err(|e| format!("could not fetch Minecraft version manifest: {e}"))?
        .error_for_status().map_err(|e| format!("Minecraft version manifest request failed: {e}"))?
        .json().await.map_err(|e| format!("invalid Minecraft version manifest: {e}"))?;
    let versions = manifest.get("versions").and_then(Value::as_array)
        .ok_or_else(|| "Minecraft version manifest contains no versions".to_owned())?;
    let releases = versions.iter()
        .filter(|version| version.get("type").and_then(Value::as_str) == Some("release"))
        .filter_map(|version| version.get("id").and_then(Value::as_str).map(str::to_owned))
        .take(100)
        .collect::<Vec<_>>();
    if releases.is_empty() { return Err("Minecraft version manifest contains no release versions".into()); }
    Ok(releases)
}

const UI_CACHE_SECONDS: u64 = 15 * 60;

/// Network data for the UI, cached because each request runs in a new process.
/// A stale copy is used when the services cannot be reached.
async fn ui_data(root: &Path) -> (Vec<Value>, Vec<String>, Vec<Value>) {
    let path = root.join("modules").join(ID).join("ui-cache.json");
    let cached: Option<(Vec<Value>, Vec<String>)> = fs::read(&path).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let fresh = fs::metadata(&path).and_then(|meta| meta.modified()).ok()
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age.as_secs() < UI_CACHE_SECONDS);
    if fresh && let Some((nodes, versions)) = cached.clone() {
        let installed = installed_modpack_nodes(root).await;
        return (nodes, versions, installed);
    }

    let (nodes, versions) = futures_util::future::join(featured_modpack_nodes(), available_minecraft_versions()).await;
    let loaded = nodes.iter().any(|node| node["type"] == "modpack_card");
    let (nodes, versions) = match versions {
        Ok(versions) if loaded => {
            if let (Some(dir), Ok(bytes)) = (path.parent(), serde_json::to_vec(&(&nodes, &versions))) {
                let _ = fs::create_dir_all(dir).and_then(|()| fs::write(&path, bytes));
            }
            (nodes, versions)
        }
        versions => cached.unwrap_or_else(|| (nodes, versions.unwrap_or_else(|_| vec!["1.21.11".to_owned()]))),
    };
    let installed = installed_modpack_nodes(root).await;
    (nodes, versions, installed)
}


// Theseus versions may expose the instance collection as a JSON array or as
// an object containing the collection. Normalize both forms at the runtime
// boundary so all module consumers receive one stable array shape.
fn normalize_theseus_instances(value: Value) -> Option<Vec<Value>> {
    match value {
        Value::Array(items) => Some(items),
        Value::Object(mut object) => {
            for key in ["instances", "items", "data"] {
                if let Some(Value::Array(items)) = object.remove(key) {
                    return Some(items);
                }
            }
            let values = object.into_values().collect::<Vec<_>>();
            if values.iter().all(|item| item.get("instance").is_some()) {
                Some(values)
            } else {
                None
            }
        }
        _ => None,
    }
}


async fn fetch_installed_modpack_icon(client: &reqwest::Client, metadata: &Value) -> Option<String> {
    let link = metadata.get("link")?;
    let source = ["modrinth_modpack", "server_project_modpack", "imported_modpack"]
        .iter()
        .find_map(|key| link.get(*key).filter(|value| !value.is_null()));

    let mut icon_url = metadata.get("icon_url")
        .and_then(Value::as_str)
        .or_else(|| source.and_then(|value| value.get("icon_url")).and_then(Value::as_str))
        .map(str::to_owned);

    if icon_url.is_none() {
        let project_id = source.and_then(|value| {
            ["project_id", "projectId", "id", "slug"]
                .iter().find_map(|key| value.get(*key).and_then(Value::as_str))
        })?;
        let url = format!("https://api.modrinth.com/v2/project/{project_id}");
        let project = client.get(url).send().await.ok()?.error_for_status().ok()?
            .json::<Value>().await.ok()?;
        icon_url = project.get("icon_url").and_then(Value::as_str).map(str::to_owned);
    }

    let url = reqwest::Url::parse(icon_url.as_deref()?).ok()?;
    if url.scheme() != "https"
        || !matches!(url.host_str(), Some("cdn.modrinth.com" | "modrinth.com"))
    {
        return None;
    }
    let response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    if response.content_length().is_some_and(|length| length > 2 * 1024 * 1024) {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    if bytes.is_empty() || bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    use base64::Engine as _;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

async fn installed_modpack_nodes(root: &Path) -> Vec<Value> {
    let instances = match theseus_bridge::request(root, "instances.list", json!({})).await {
        Ok(value) => match normalize_theseus_instances(value) {
            Some(instances) => instances,
            None => return vec![json!({"type":"text","id":"library-load-error","text":"Theseus returned an unsupported installed-instance list format."})],
        },
        Err(error) => return vec![json!({"type":"text","id":"library-load-error","text":format!("Could not load installed modpacks from Theseus: {error}")})],
    };
    let icon_client = match reqwest::Client::builder()
        .user_agent("Ferrum-Launcher/1.0")
        .timeout(std::time::Duration::from_secs(8))
        .build()
    {
        Ok(client) => client,
        Err(_) => reqwest::Client::new(),
    };
    let mut cards = Vec::new();
    for metadata in instances {
        let Some(link) = metadata.get("link") else { continue };
        let is_modpack = link.get("modrinth_modpack").is_some()
            || link.get("server_project_modpack").is_some()
            || link.get("imported_modpack").is_some();
        if !is_modpack { continue; }
        let Some(instance) = metadata.get("instance") else { continue };
        let Some(instance_id) = instance.get("id").and_then(Value::as_str) else { continue };
        let title = instance.get("name").and_then(Value::as_str).unwrap_or("Installed modpack");
        let icon_data = fetch_installed_modpack_icon(&icon_client, &metadata).await;
        let content = metadata.get("applied_content_set");
        let game_version = content.and_then(|value| value.get("game_version")).and_then(Value::as_str).unwrap_or("Unknown Minecraft version");
        let loader = content.and_then(|value| value.get("loader")).and_then(Value::as_str).unwrap_or("Unknown loader");
        let loader_version = content.and_then(|value| value.get("loader_version")).and_then(Value::as_str).unwrap_or("");
        let loader_badge = if loader_version.is_empty() { loader.to_owned() } else { format!("{loader} {loader_version}") };
        let description = format!("Minecraft {game_version} · {loader_badge}");
        let mut badges = vec![format!("Minecraft {game_version}"), loader_badge];
        if metadata.get("launch_blocked").and_then(Value::as_bool) == Some(true) {
            badges.push("Launch blocked".to_owned());
        }
        cards.push(json!({
            "type": "modpack_card",
            "id": format!("installed-{instance_id}"),
            "title": title,
            "description": description,
            "icon_data": icon_data,
            "badges": badges,
            "versions": [],
            "version_labels": [],
            "action_label": "Play",
            "action": {
                "method": "minecraft.theseus.instances.launch",
                "params": {"instance_id": instance_id}
            }
        }));
    }
    if cards.is_empty() {
        cards.push(json!({"type":"text","id":"library-empty","text":"No installed modpacks yet. Browse Modrinth or install a local .mrpack to get started."}));
    }
    cards
}

async fn featured_modpack_nodes() -> Vec<Value> {
    // Keep the same curated order as the original pre-module Featured page.
    const FEATURED: &[&str] = &[
        "technical-electrical",
        "waddon1sperformancemodpack",
        "waddon1-and-rhysmcs-cobblemon-pack",
        "quantum-freedom",
        "hellminers",
    ];
    let client = match reqwest::Client::builder()
        .user_agent("Ferrum-Launcher/1.0")
        .timeout(std::time::Duration::from_secs(15))
        .build()
    {
        Ok(client) => client,
        Err(_) => return vec![json!({"type":"text","id":"featured-load-error","text":"Could not initialise the Modrinth connection. Try again later."})],
    };
    let mut nodes = vec![
        json!({"type":"text","id":"featured-intro","text":"Hand-picked modpacks, ready to install"}),
    ];
    let packs = FEATURED.iter().map(|&slug| {
        let client = client.clone();
        async move {
        let mut cards = Vec::new();
        let project_response = match client.get(format!("https://api.modrinth.com/v2/project/{slug}")).send().await {
            Ok(response) => match response.error_for_status() { Ok(response) => response, Err(_) => return Vec::new() },
            Err(_) => return Vec::new(),
        };
        let project: Value = match project_response.json().await { Ok(project) => project, Err(_) => return Vec::new() };
        if project.get("project_type").and_then(Value::as_str) != Some("modpack") { return Vec::new(); }
        let versions_response = match client.get(format!("https://api.modrinth.com/v2/project/{slug}/version?include_changelog=false")).send().await {
            Ok(response) => match response.error_for_status() { Ok(response) => response, Err(_) => return Vec::new() },
            Err(_) => return Vec::new(),
        };
        let all_versions: Value = match versions_response.json().await { Ok(versions) => versions, Err(_) => return Vec::new() };
        let Some(all_versions) = all_versions.as_array() else { return Vec::new() };
        let usable = |version: &&Value| {
            let game_ok = version.get("game_versions").and_then(Value::as_array).is_some_and(|games| {
                games.iter().filter_map(Value::as_str).any(|game| {
                    let parts = game.split('.').map_while(|part| part.parse::<u32>().ok()).collect::<Vec<_>>();
                    !parts.is_empty() && parts.as_slice() >= &[1, 20, 1]
                })
            });
            let loader_ok = version.get("loaders").and_then(Value::as_array).is_some_and(|loaders| {
                loaders.iter().filter_map(Value::as_str).any(|loader| ["fabric","quilt","forge","neoforge"].contains(&loader))
            });
            game_ok && loader_ok
        };
        let supported_versions = all_versions.iter().filter(usable).take(60).collect::<Vec<_>>();
        if supported_versions.is_empty() { return Vec::new(); }
        let default_index = supported_versions.iter().position(|version| {
            version.get("version_type").and_then(Value::as_str) == Some("release")
                && version.get("game_versions").and_then(Value::as_array).is_some_and(|games|
                    games.iter().filter_map(Value::as_str).any(|game| game.starts_with("1.")))
        }).or_else(|| supported_versions.iter().position(|version|
            version.get("version_type").and_then(Value::as_str) == Some("release")))
            .unwrap_or(0);
        let default = supported_versions[default_index];
        let title = project.get("title").and_then(Value::as_str).unwrap_or(slug);
        let description = project.get("description").and_then(Value::as_str).unwrap_or("");
        let downloads = project.get("downloads").and_then(Value::as_u64);
        let latest_release = supported_versions.iter()
            .find(|version| version.get("version_type").and_then(Value::as_str) == Some("release"))
            .and_then(|version| version.get("version_number")).and_then(Value::as_str);
        let mut versions = Vec::new();
        let mut version_labels = Vec::new();
        for version in &supported_versions {
            let Some(number) = version.get("version_number").and_then(Value::as_str) else { continue };
            let games = version.get("game_versions").and_then(Value::as_array).map(|games| {
                games.iter().filter_map(Value::as_str)
                    .filter(|game| {
                        let parts = game.split('.').map_while(|part| part.parse::<u32>().ok()).collect::<Vec<_>>();
                        !parts.is_empty() && parts.as_slice() >= &[1, 20, 1][..]
                    }).collect::<Vec<_>>().join(", ")
            }).unwrap_or_default();
            let loaders = version.get("loaders").and_then(Value::as_array).map(|loaders| {
                loaders.iter().filter_map(Value::as_str).map(|loader| match loader {
                    "neoforge" => "NeoForge", "fabric" => "Fabric", "quilt" => "Quilt",
                    "forge" => "Forge", other => other,
                }).collect::<Vec<_>>().join(", ")
            }).unwrap_or_default();
            versions.push(version.get("id").and_then(Value::as_str).unwrap_or(number).to_owned());
            version_labels.push(format!("{number} - Minecraft {games} - {loaders}"));
        }
        if versions.is_empty() { return Vec::new(); }
        let selected_games = default.get("game_versions").and_then(Value::as_array).map(|games|
            games.iter().filter_map(Value::as_str).filter(|game| {
                let parts = game.split('.').map_while(|part| part.parse::<u32>().ok()).collect::<Vec<_>>();
                !parts.is_empty() && parts.as_slice() >= &[1, 20, 1][..]
            }).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let selected_loaders = default.get("loaders").and_then(Value::as_array).map(|loaders|
            loaders.iter().filter_map(Value::as_str).map(|loader| match loader {
                "neoforge" => "NeoForge", "fabric" => "Fabric", "quilt" => "Quilt",
                "forge" => "Forge", other => other,
            }).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let mut badges = Vec::new();
        if let Some(release) = latest_release { badges.push(format!("Latest release {release}")); }
        if !selected_games.is_empty() { badges.push(format!("Minecraft {selected_games}")); }
        if !selected_loaders.is_empty() { badges.push(selected_loaders); }
        let icon_data = if let Some(icon_url) = project.get("icon_url").and_then(Value::as_str).filter(|url| url.starts_with("https://")) {
            match client.get(icon_url).send().await {
                Ok(response) => match response.error_for_status() {
                    Ok(response) => match response.bytes().await {
                        Ok(bytes) => {
                            use base64::Engine as _;
                            Some(base64::engine::general_purpose::STANDARD.encode(bytes))
                        }
                        Err(_) => None,
                    },
                    Err(_) => None,
                },
                Err(_) => None,
            }
        } else { None };
        let default_version = versions.get(default_index).cloned();
        let install_params = json!({
            "project_slug": slug,
            "instance_name": title,
            "selected_version": {"$selected_version": true}
        });
        cards.push(json!({
            "type":"modpack_card",
            "id":format!("featured-{slug}"),
            "title":title,
            "description":description,
            "icon_data":icon_data,
            "downloads":downloads,
            "versions":versions,
            "version_labels":version_labels,
            "badges":badges,
            "default_version":default_version,
            "action":{"method":"minecraft.instances.install.modrinth","params":install_params}
        }));
        cards.push(json!({
            "type":"link",
            "id":format!("featured-link-{slug}"),
            "label":"Modrinth",
            "url":format!("https://modrinth.com/modpack/{slug}")
        }));
            cards
        }
    });
    nodes.extend(futures_util::future::join_all(packs).await.into_iter().flatten());
    if nodes.len() == 1 {
        nodes.push(json!({"type":"text","id":"featured-empty","text":"Couldn't load the featured packs. Check your connection and reload the Minecraft module page."}));
    }
    nodes
}

fn describe_module_ui(_root: &Path) -> Result<Value, String> {
    Ok(ui::describe(ID, Vec::new()))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Ferrum Minecraft module: {error}");
        std::process::exit(1);
    }
}



#[cfg(test)]
mod module_ui_rpc_tests {
    use super::*;

    #[test]
    fn normalizes_theseus_instance_collection_shapes() {
        let item = json!({"instance":{"id":"test-instance"}});
        assert_eq!(normalize_theseus_instances(json!([item.clone()])), Some(vec![item.clone()]));
        assert_eq!(normalize_theseus_instances(json!({"instances":[item.clone()]})), Some(vec![item.clone()]));
        assert_eq!(normalize_theseus_instances(json!({"test-instance":item.clone()})), Some(vec![item]));
        assert!(normalize_theseus_instances(json!({"unexpected":true})).is_none());
    }

    #[test]
    fn module_ui_describe_returns_a_valid_contribution() {
        let root = std::env::temp_dir().join(format!("ferrum-module-ui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let contribution = describe_module_ui(&root).unwrap();
        assert_eq!(contribution["schema_version"], 1);
        assert_eq!(contribution["module_id"], ID);
        assert!(contribution["screens"].as_array().is_some_and(|screens| !screens.is_empty()));
        let manifest: Value = serde_json::from_str(include_str!("../module.json")).unwrap();
        assert!(manifest["rpc_permissions"].as_array().unwrap().iter()
            .any(|rule| rule["method"] == "module.ui.describe"));
        assert!(contribution["screens"].as_array().unwrap().iter().all(|screen| screen["id"].is_string() && screen["title"].is_string()));
        std::fs::remove_dir_all(root).unwrap();
    }
}
