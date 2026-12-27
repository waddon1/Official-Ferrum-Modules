//! Native modpack update preview and transactional apply.
//!
//! Updates reconcile only files recorded in the FME lockfile. Worlds, options,
//! configs and all other unmanaged instance files are left untouched.

use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static UPDATE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn valid_instance_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 80
        && name == name.trim()
        && !name.starts_with('.')
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric()
            || matches!(byte, b' ' | b'-' | b'_' | b'.' | b'(' | b')'))
}

fn safe_relative_game_directory(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('/')
        && !value.contains('\\')
        && !value.contains(':')
        && Path::new(value).components().all(|part| matches!(part, Component::Normal(_)))
}

fn read_regular_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("could not inspect {label}: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Err(format!("{label} must be a regular file no larger than {max_bytes} bytes"));
    }
    fs::read(path).map_err(|error| format!("could not read {label}: {error}"))
}

fn load_instance_context(root: &Path, instance_name: &str) -> Result<(PathBuf, PathBuf, Value), String> {
    if !valid_instance_name(instance_name) {
        return Err("invalid Minecraft instance name".into());
    }
    let instances = crate::instances_directory(root)?;
    let instance_path = instances.join(instance_name);
    let instance_metadata = fs::symlink_metadata(&instance_path)
        .map_err(|error| format!("could not inspect Minecraft instance: {error}"))?;
    if instance_metadata.file_type().is_symlink() || !instance_metadata.is_dir() {
        return Err("Minecraft instance must be a real directory".into());
    }

    let bytes = read_regular_file(&instance_path.join("instance.json"), 1024 * 1024, "instance metadata")?;
    let metadata: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid instance metadata: {error}"))?;
    let relative = metadata.get("game_directory").and_then(Value::as_str).unwrap_or(".minecraft");
    if relative != ".minecraft" && !safe_relative_game_directory(relative) {
        return Err("instance metadata contains an unsafe game directory".into());
    }
    let game_dir = instance_path.join(relative);
    let game_metadata = fs::symlink_metadata(&game_dir)
        .map_err(|error| format!("Minecraft game directory is unavailable: {error}"))?;
    if game_metadata.file_type().is_symlink() || !game_metadata.is_dir() {
        return Err("Minecraft game directory must be a real directory, not a symbolic link".into());
    }
    Ok((instance_path, game_dir, metadata))
}

fn source_details(metadata: &Value) -> Result<(String, String, String, String, String), String> {
    let provider = metadata.get("source_provider").and_then(Value::as_str)
        .ok_or_else(|| "this instance was not installed from a supported modpack provider".to_owned())?;
    if provider != "modrinth" && provider != "curseforge" {
        return Err("only Modrinth and CurseForge sourced modpacks support native updates".into());
    }
    let project_id = metadata.get("project").and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "instance metadata is missing its modpack project ID".to_owned())?;
    let current_version = metadata.get("source_version").and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "instance metadata is missing its installed modpack version ID".to_owned())?;
    let minecraft_version = metadata.get("mc_version").and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "instance metadata is missing its Minecraft version".to_owned())?;
    let loader = metadata.get("loader").and_then(Value::as_str).unwrap_or("vanilla");
    Ok((
        provider.to_owned(),
        project_id.to_owned(),
        current_version.to_owned(),
        minecraft_version.to_owned(),
        loader.to_owned(),
    ))
}

fn read_valid_fme_state(game_dir: &Path) -> Result<(Vec<u8>, crate::fme::Manifest, crate::fme::Lockfile), String> {
    let manifest_bytes = read_regular_file(
        &game_dir.join(crate::fme::MANIFEST_FILE), 16 * 1024 * 1024, "FME manifest"
    )?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| "FME manifest is not valid UTF-8".to_owned())?;
    let manifest = crate::fme::Manifest::parse(manifest_text).map_err(|issues|
        issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; ")
    )?;

    let lock_bytes = read_regular_file(
        &game_dir.join(crate::fme::LOCK_FILE), 16 * 1024 * 1024, "FME lockfile"
    )?;
    let lock_text = std::str::from_utf8(&lock_bytes)
        .map_err(|_| "FME lockfile is not valid UTF-8".to_owned())?;
    let lock = crate::fme::Lockfile::parse(lock_text).map_err(|issues|
        issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; ")
    )?;

    let mut issues = lock.validate_against(&manifest, &manifest_bytes);
    if issues.is_empty() {
        issues.extend(lock.verify_files(game_dir));
    }
    if !issues.is_empty() {
        return Err(format!("FME instance lockfile is not trustworthy: {}", issues.into_iter()
            .map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; ")
        ));
    }
    Ok((manifest_bytes, manifest, lock))
}

fn candidate_details(
    root: &Path,
    instance_name: &str,
    metadata: &Value,
    release: &Value,
) -> Result<Value, String> {
    let (provider, project_id, current_version, minecraft_version, loader) = source_details(metadata)?;
    let latest_version = release.get("version_id").and_then(Value::as_str)
        .ok_or_else(|| "provider update response is missing a stable version ID".to_owned())?;
    let latest_name = release.get("version").and_then(Value::as_str).unwrap_or(latest_version);
    let latest_manifest = release.get("available").and_then(Value::as_bool).unwrap_or(false);
    let game_dir = load_instance_context(root, instance_name)?.1;
    let (_, manifest, lock) = read_valid_fme_state(&game_dir)?;
    if manifest.minecraft.version != minecraft_version {
        return Err("installed FME manifest and instance Minecraft versions do not match".into());
    }
    let count = lock.entries.len();
    Ok(json!({
        "instance_name":instance_name,
        "provider":provider,
        "project_id":project_id,
        "current_version_id":current_version,
        "latest_version_id":latest_version,
        "latest_version":latest_name,
        "available":latest_manifest,
        "minecraft_version":minecraft_version,
        "loader":loader,
        "managed_file_count":count,
        "published_at":release.get("published_at"),
        "changelog":release.get("changelog"),
        "latest_minecraft_versions":release.get("minecraft_versions"),
        "latest_loaders":release.get("loaders"),
        "latest_mod_loader_type":release.get("mod_loader_type")
    }))
}

pub async fn check(root: &Path, instance_name: &str) -> Result<Value, String> {
    let (_, game_dir, metadata) = load_instance_context(root, instance_name)?;
    let (provider, project_id, current_version, minecraft_version, loader) = source_details(&metadata)?;
    let (_, manifest, _) = read_valid_fme_state(&game_dir)?;
    if manifest.minecraft.version != minecraft_version {
        return Err("instance metadata and FME manifest Minecraft versions differ".into());
    }

    let release = crate::installer::check_modpack_release(
        &provider, &project_id, &current_version, &minecraft_version, &loader
    ).await?;
    let available = release.get("available").and_then(Value::as_bool).unwrap_or(false);
    let updates = if available {
        vec![candidate_details(root, instance_name, &metadata, &release)?]
    } else {
        Vec::new()
    };
    let count = updates.len();
    Ok(json!({
        "instance":instance_name,
        "provider":provider,
        "project_id":project_id,
        "current_version_id":current_version,
        "available":available,
        "updates":updates,
        "count":count,
        "status":release.get("status").and_then(Value::as_str).unwrap_or("Update check completed")
    }))
}

fn ensure_safe_parent(root: &Path, relative: &Path) -> Result<(), String> {
    let components: Vec<_> = relative.components().collect();
    if relative.is_absolute()
        || components.is_empty()
        || components.iter().any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("unsafe modpack update path: {}", relative.display()));
    }
    let mut current = root.to_path_buf();
    for component in &components[..components.len() - 1] {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
                return Err(format!("unsafe modpack update directory: {}", current.display())),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
                fs::create_dir(&current).map_err(|error| format!("could not create update directory: {error}"))?,
            Err(error) => return Err(format!("could not inspect update directory: {error}")),
        }
    }
    Ok(())
}

fn valid_runtime_version_id(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 || matches!(value, "." | "..")
        || value.ends_with('.') || value.ends_with(' ')
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return false;
    }
    let stem = value.split('.').next().unwrap_or_default().to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
            })
        })
}

fn runtime_profile_specs(metadata: &Value) -> Result<Vec<(String, Option<String>)>, String> {
    let Some(minecraft_version) = metadata.get("mc_version").and_then(Value::as_str) else {
        if metadata.get("version_id").is_some() {
            return Err("updated instance metadata has a version ID but no Minecraft version".into());
        }
        return Ok(Vec::new());
    };
    let version_id = metadata.get("version_id").and_then(Value::as_str)
        .ok_or_else(|| "updated instance metadata is missing its version profile ID".to_owned())?;
    let loader = metadata.get("loader").and_then(Value::as_str).unwrap_or("vanilla");
    if !valid_runtime_version_id(minecraft_version) || !valid_runtime_version_id(version_id) {
        return Err("updated runtime contains an unsafe Minecraft version/profile ID".into());
    }
    if !matches!(loader, "vanilla" | "fabric" | "quilt" | "forge" | "neoforge") {
        return Err(format!("updated runtime contains unsupported loader {loader}"));
    }
    if loader == "vanilla" && version_id != minecraft_version {
        return Err("vanilla instance profile ID must match its Minecraft version".into());
    }
    if loader != "vanilla" && version_id == minecraft_version {
        return Err("mod-loader profile ID must be distinct from its inherited Minecraft version".into());
    }

    let mut profiles = vec![(minecraft_version.to_owned(), None)];
    if version_id != minecraft_version {
        profiles.push((version_id.to_owned(), Some(minecraft_version.to_owned())));
    }
    Ok(profiles)
}

fn validate_runtime_tree(path: &Path, total_bytes: &mut u64, depth: usize) -> Result<(), String> {
    if depth > 32 {
        return Err("Minecraft runtime profile directory is nested too deeply".into());
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("could not inspect runtime profile entry {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("runtime profile contains a symbolic link: {}", path.display()));
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path).map_err(|error| format!("could not list runtime profile directory: {error}"))? {
            let entry = entry.map_err(|error| error.to_string())?;
            validate_runtime_tree(&entry.path(), total_bytes, depth + 1)?;
        }
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(format!("runtime profile contains an unsupported filesystem entry: {}", path.display()));
    }
    *total_bytes = total_bytes.checked_add(metadata.len())
        .ok_or("runtime profile size overflow")?;
    if *total_bytes > 2 * 1024 * 1024 * 1024 {
        return Err("staged Minecraft runtime profile exceeds the 2 GiB safety limit".into());
    }
    Ok(())
}

fn validate_runtime_profile(
    game_dir: &Path,
    version_id: &str,
    expected_parent: Option<&str>,
) -> Result<(), String> {
    let version_dir = game_dir.join("versions").join(version_id);
    let metadata = fs::symlink_metadata(&version_dir)
        .map_err(|error| format!("staged Minecraft runtime profile {version_id} is missing: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!("staged Minecraft runtime profile {version_id} is not a real directory"));
    }
    let mut total_bytes = 0u64;
    validate_runtime_tree(&version_dir, &mut total_bytes, 0)?;

    let json_path = version_dir.join(format!("{version_id}.json"));
    let json_metadata = fs::symlink_metadata(&json_path)
        .map_err(|error| format!("staged Minecraft runtime profile {version_id} has no version JSON: {error}"))?;
    if json_metadata.file_type().is_symlink() || !json_metadata.is_file() || json_metadata.len() > 16 * 1024 * 1024 {
        return Err(format!("staged Minecraft runtime profile {version_id} has an invalid version JSON"));
    }
    let bytes = fs::read(&json_path).map_err(|error| format!("could not read staged version profile {version_id}: {error}"))?;
    let profile: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("staged version profile {version_id} is invalid JSON: {error}"))?;
    if profile.get("id").and_then(Value::as_str) != Some(version_id) {
        return Err(format!("staged version profile ID does not match directory {version_id}"));
    }
    match expected_parent {
        Some(parent) if profile.get("inheritsFrom").and_then(Value::as_str) != Some(parent) =>
            return Err(format!("loader profile {version_id} does not inherit from Minecraft {parent}")),
        None if profile.get("inheritsFrom").and_then(Value::as_str).is_some() =>
            return Err(format!("base Minecraft profile {version_id} unexpectedly inherits another version")),
        _ => {}
    }
    if profile.pointer("/downloads/client").is_some() {
        let jar = version_dir.join(format!("{version_id}.jar"));
        let jar_metadata = fs::symlink_metadata(&jar)
            .map_err(|error| format!("staged Minecraft client JAR for {version_id} is missing: {error}"))?;
        if jar_metadata.file_type().is_symlink() || !jar_metadata.is_file() {
            return Err(format!("staged Minecraft client JAR for {version_id} is not a regular file"));
        }
    }
    Ok(())
}

fn publish_runtime_profiles(
    game_dir: &Path,
    staging_game_dir: &Path,
    backup_root: &Path,
    specs: &[(String, Option<String>)],
    backed_up: &mut Vec<(PathBuf, PathBuf)>,
    published: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if specs.is_empty() { return Ok(()); }
    let source_versions = staging_game_dir.join("versions");
    let destination_versions = game_dir.join("versions");
    let source_root = fs::symlink_metadata(&source_versions)
        .map_err(|error| format!("staged Minecraft versions directory is missing: {error}"))?;
    if source_root.file_type().is_symlink() || !source_root.is_dir() {
        return Err("staged Minecraft versions path must be a real directory".into());
    }
    match fs::symlink_metadata(&destination_versions) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err("instance Minecraft versions path must be a real directory".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
            fs::create_dir(&destination_versions).map_err(|error| format!("could not create instance versions directory: {error}"))?,
        Err(error) => return Err(format!("could not inspect instance versions directory: {error}")),
    }

    for (version_id, parent) in specs {
        validate_runtime_profile(staging_game_dir, version_id, parent.as_deref())?;
        let source = source_versions.join(version_id);
        let destination = destination_versions.join(version_id);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!("existing Minecraft version profile {version_id} is not a real directory"));
                }
                let mut old_size = 0u64;
                validate_runtime_tree(&destination, &mut old_size, 0)?;
                let backup = backup_root.join("versions").join(version_id);
                if let Some(parent) = backup.parent() {
                    fs::create_dir_all(parent).map_err(|error| format!("could not create version backup directory: {error}"))?;
                }
                fs::rename(&destination, &backup)
                    .map_err(|error| format!("could not back up existing Minecraft profile {version_id}: {error}"))?;
                backed_up.push((backup, destination.clone()));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not inspect Minecraft profile destination {version_id}: {error}")),
        }
        fs::rename(&source, &destination)
            .map_err(|error| format!("could not publish Minecraft runtime profile {version_id}: {error}"))?;
        published.push(destination);
    }
    Ok(())
}

fn remove_published_entry(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => { let _ = fs::remove_file(path); }
        Err(_) => {}
    }
}

fn publish_update_transaction(
    instance_path: &Path,
    game_dir: &Path,
    staging_instance: &Path,
    staging_game_dir: &Path,
    previous_lock: &crate::fme::Lockfile,
    next_lock: &crate::fme::Lockfile,
    next_manifest: &[u8],
    next_metadata: &[u8],
) -> Result<Value, String> {
    let old_paths: BTreeSet<String> = previous_lock.entries.iter().map(|entry| entry.path.clone()).collect();
    let new_paths: BTreeSet<String> = next_lock.entries.iter().map(|entry| entry.path.clone()).collect();
    let unchanged_override_paths = crate::pack_overrides::unchanged_override_paths(game_dir, &new_paths)?;
    let next_metadata_value: Value = serde_json::from_slice(next_metadata)
        .map_err(|error| format!("updated instance metadata is invalid JSON: {error}"))?;
    let runtime_specs = runtime_profile_specs(&next_metadata_value)?;
    for (version_id, parent) in &runtime_specs {
        validate_runtime_profile(staging_game_dir, version_id, parent.as_deref())?;
    }
    let nonce = UPDATE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let backup_root = instance_path.join(format!(".ferrum-pack-update-backup-{}-{nonce}", std::process::id()));
    fs::create_dir(&backup_root).map_err(|error| format!("could not create modpack update backup: {error}"))?;
    let mut backed_up = Vec::<(PathBuf, PathBuf)>::new();
    let mut published = Vec::<PathBuf>::new();
    let mut override_summary = Value::Null;

    let operation = (|| -> Result<(), String> {
        publish_runtime_profiles(
            game_dir,
            staging_game_dir,
            &backup_root,
            &runtime_specs,
            &mut backed_up,
            &mut published,
        )?;

        for entry in &next_lock.entries {
            let relative = Path::new(&entry.path);
            ensure_safe_parent(game_dir, relative)?;
            let source = staging_game_dir.join(relative);
            let source_meta = fs::symlink_metadata(&source)
                .map_err(|error| format!("updated managed file {} is missing: {error}", entry.path))?;
            if source_meta.file_type().is_symlink() || !source_meta.is_file() || source_meta.len() != entry.size {
                return Err(format!("updated managed file {} failed size/type validation", entry.path));
            }
            let source_bytes = fs::read(&source).map_err(|error| format!("could not read updated managed file: {error}"))?;
            let digest = {
                use sha2::{Digest, Sha256};
                Sha256::digest(&source_bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>()
            };
            if !digest.eq_ignore_ascii_case(&entry.sha256) {
                return Err(format!("updated managed file {} failed SHA-256 validation", entry.path));
            }

            let destination = game_dir.join(relative);
            match fs::symlink_metadata(&destination) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() || !metadata.is_file() {
                        return Err(format!("modpack update destination {} is not a regular file", entry.path));
                    }
                    let path_key = crate::pack_overrides::normalized_path_key(&entry.path);
                    if !old_paths.contains(&entry.path) && !unchanged_override_paths.contains(&path_key) {
                        return Err(format!("refusing to overwrite unmanaged or locally modified file {}", entry.path));
                    }
                    let backup = backup_root.join("files").join(relative);
                    if let Some(parent) = backup.parent() {
                        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                    }
                    fs::rename(&destination, &backup)
                        .map_err(|error| format!("could not back up managed file {}: {error}", entry.path))?;
                    backed_up.push((backup, destination.clone()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not inspect update destination {}: {error}", entry.path)),
            }
            fs::rename(&source, &destination)
                .map_err(|error| format!("could not publish updated managed file {}: {error}", entry.path))?;
            published.push(destination);
        }

        for entry in &previous_lock.entries {
            if new_paths.contains(&entry.path) { continue; }
            let relative = Path::new(&entry.path);
            let destination = game_dir.join(relative);
            let metadata = fs::symlink_metadata(&destination)
                .map_err(|error| format!("obsolete managed file {} is unavailable: {error}", entry.path))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(format!("obsolete managed file {} is no longer a regular file", entry.path));
            }
            let backup = backup_root.join("files").join(relative);
            if let Some(parent) = backup.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            fs::rename(&destination, &backup)
                .map_err(|error| format!("could not stage obsolete managed file {}: {error}", entry.path))?;
            backed_up.push((backup, destination));
        }

        override_summary = crate::pack_overrides::reconcile_update(
            game_dir, staging_game_dir, &backup_root, &mut backed_up, &mut published,
        )?;

        for (filename, staged_bytes) in [
            (crate::fme::MANIFEST_FILE, Some(next_manifest)),
            (crate::fme::LOCK_FILE, None),
        ] {
            let destination = game_dir.join(filename);
            let source = if filename == crate::fme::MANIFEST_FILE {
                let temporary = staging_instance.join(".ferrum-next-manifest");
                fs::write(&temporary, staged_bytes.unwrap_or_default()).map_err(|e| e.to_string())?;
                temporary
            } else {
                staging_game_dir.join(filename)
            };
            let current = fs::symlink_metadata(&destination)
                .map_err(|error| format!("could not inspect existing {filename}: {error}"))?;
            if current.file_type().is_symlink() || !current.is_file() {
                return Err(format!("existing {filename} must be a regular file"));
            }
            let backup = backup_root.join(filename);
            fs::rename(&destination, &backup)
                .map_err(|error| format!("could not back up existing {filename}: {error}"))?;
            backed_up.push((backup, destination.clone()));
            fs::rename(&source, &destination)
                .map_err(|error| format!("could not publish updated {filename}: {error}"))?;
            published.push(destination);
        }

        let metadata_destination = instance_path.join("instance.json");
        let metadata_current = fs::symlink_metadata(&metadata_destination)
            .map_err(|error| format!("could not inspect existing instance metadata: {error}"))?;
        if metadata_current.file_type().is_symlink() || !metadata_current.is_file() {
            return Err("existing instance metadata must be a regular file".into());
        }
        let metadata_backup = backup_root.join("instance.json");
        fs::rename(&metadata_destination, &metadata_backup)
            .map_err(|error| format!("could not back up instance metadata: {error}"))?;
        backed_up.push((metadata_backup, metadata_destination.clone()));
        let staged_metadata = staging_instance.join("instance.json");
        fs::write(&staged_metadata, next_metadata).map_err(|error| format!("could not stage updated instance metadata: {error}"))?;
        fs::rename(&staged_metadata, &metadata_destination)
            .map_err(|error| format!("could not publish updated instance metadata: {error}"))?;
        published.push(metadata_destination);
        Ok(())
    })();

    if let Err(error) = operation {
        for path in published.iter().rev() { remove_published_entry(path); }
        for (saved, original) in backed_up.iter().rev() {
            if let Some(parent) = original.parent() { let _ = fs::create_dir_all(parent); }
            let _ = fs::rename(saved, original);
        }
        let _ = fs::remove_dir_all(&backup_root);
        return Err(error);
    }
    fs::remove_dir_all(&backup_root)
        .map_err(|error| format!("modpack update committed but backup cleanup failed: {error}"))?;
    Ok(override_summary)
}

pub async fn apply(
    root: &Path,
    instance_name: &str,
    selected_version_id: &str,
) -> Result<Value, String> {
    crate::launch::ensure_stopped(root, instance_name)?;
    if selected_version_id.is_empty() || selected_version_id.len() > 128
        || selected_version_id.chars().any(char::is_control)
    {
        return Err("invalid selected modpack version ID".into());
    }
    let (instance_path, game_dir, mut metadata) = load_instance_context(root, instance_name)?;
    let (provider, project_id, current_version, minecraft_version, loader) = source_details(&metadata)?;
    let (_previous_manifest_bytes, _previous_manifest, previous_lock) = read_valid_fme_state(&game_dir)?;
    let candidate = crate::installer::check_modpack_release(
        &provider, &project_id, &current_version, &minecraft_version, &loader
    ).await?;
    if !candidate.get("available").and_then(Value::as_bool).unwrap_or(false)
        || candidate.get("version_id").and_then(Value::as_str) != Some(selected_version_id)
    {
        return Err("the selected modpack update is no longer the latest published release; check again before applying".into());
    }

    let temp_name = format!(
        "FerrumUpdate-{}-{}",
        std::process::id(),
        UPDATE_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let mut progress = |_event: Value| {};
    let install_result = match provider.as_str() {
        "modrinth" => crate::installer::install_modrinth_project(
            root, &project_id, &temp_name, Some(selected_version_id), &mut progress
        ).await,
        "curseforge" => crate::installer::install_curseforge_project(
            root, &project_id, selected_version_id, &temp_name, &mut progress
        ).await,
        _ => unreachable!(),
    };
    install_result.map_err(|error| format!("could not stage the selected modpack update: {error}"))?;

    let result = (|| -> Result<Value, String> {
        let (staging_instance, staging_game_dir, new_metadata) = load_instance_context(root, &temp_name)?;
        let (next_manifest_bytes, next_manifest, next_lock) = read_valid_fme_state(&staging_game_dir)?;
        let next_minecraft = new_metadata.get("mc_version").and_then(Value::as_str).unwrap_or("");
        let next_loader = new_metadata.get("loader").and_then(Value::as_str).unwrap_or("vanilla");
        let next_loader_version = new_metadata.get("loader_version").and_then(Value::as_str).unwrap_or("");
        let next_version_id = new_metadata.get("version_id").and_then(Value::as_str).unwrap_or("");
        let previous_version_profile = metadata.get("version_id").and_then(Value::as_str).unwrap_or("").to_owned();
        if next_minecraft.is_empty() || next_version_id.is_empty() {
            return Err("staged modpack metadata is missing its Minecraft runtime profile".into());
        }
        let manifest_loader = match &next_manifest.minecraft.loader {
            crate::fme::Loader::Vanilla => "vanilla",
            crate::fme::Loader::NeoForge => "neoforge",
            crate::fme::Loader::Fabric => "fabric",
            crate::fme::Loader::Quilt => "quilt",
            crate::fme::Loader::Forge => "forge",
        };
        if next_manifest.minecraft.version != next_minecraft
            || manifest_loader != next_loader
            || next_manifest.minecraft.loader_version.as_deref().unwrap_or("") != next_loader_version
        {
            return Err("the staged FME manifest and instance metadata disagree about the new runtime profile".into());
        }
        // Runtime profiles are validated and moved into the instance inside the
        // same rollback-capable transaction as managed mods and pack overrides.

        metadata["pack_name"] = new_metadata.get("pack_name").cloned().unwrap_or_else(|| metadata["pack_name"].clone());
        metadata["pack_version"] = new_metadata.get("pack_version").cloned().unwrap_or_else(|| metadata["pack_version"].clone());
        metadata["source_version"] = new_metadata.get("source_version").cloned().unwrap_or(json!(selected_version_id));
        metadata["mc_version"] = json!(next_minecraft);
        metadata["loader"] = json!(next_loader);
        metadata["loader_version"] = new_metadata.get("loader_version").cloned().unwrap_or(Value::Null);
        metadata["version_id"] = json!(next_version_id);
        if let Some(icon) = new_metadata.get("icon_url") { metadata["icon_url"] = icon.clone(); }
        let metadata_bytes = serde_json::to_vec_pretty(&metadata)
            .map_err(|error| format!("could not serialize updated instance metadata: {error}"))?;

        let override_summary = publish_update_transaction(
            &instance_path,
            &game_dir,
            &staging_instance,
            &staging_game_dir,
            &previous_lock,
            &next_lock,
            &next_manifest_bytes,
            &metadata_bytes,
        )?;
        Ok(json!({
            "updated":true,
            "instance":instance_name,
            "provider":provider,
            "project_id":project_id,
            "previous_version_id":current_version,
            "version_id":selected_version_id,
            "version":candidate.get("version").and_then(Value::as_str).unwrap_or(selected_version_id),
            "managed_files_before":previous_lock.entries.len(),
            "managed_files_after":next_lock.entries.len(),
            "previous_minecraft_version":minecraft_version,
            "minecraft_version":next_minecraft,
            "previous_loader":loader,
            "loader":next_loader,
            "previous_version_profile":previous_version_profile,
            "version_profile":next_version_id,
            "preserved_unmanaged_files":true,
            "pack_overrides":override_summary
        }))
    })();
    let _ = fs::remove_dir_all(&staging_instance_path(root, &temp_name));
    result
}

fn staging_instance_path(root: &Path, name: &str) -> PathBuf {
    crate::instances_directory(root).unwrap_or_else(|_| root.join("instances")).join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_directory_validation_rejects_traversal_and_symlinks() {
        for path in ["", "../outside", "/tmp/game", "a/../b", "a\\\\b"] {
            assert!(!safe_relative_game_directory(path));
        }
        assert!(safe_relative_game_directory(".minecraft"));
        assert!(safe_relative_game_directory("instance/.minecraft"));
    }

    fn temporary_update_root(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-pack-update-{label}-{}-{nonce}", std::process::id()))
    }

    fn lock_entry(path: &str, bytes: &[u8], version: &str) -> crate::fme::LockEntry {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        crate::fme::LockEntry {
            provider: crate::fme::Provider::Modrinth,
            project_id: "project123".into(),
            version_id: version.into(),
            path: path.into(),
            url: "https://cdn.example.org/test.jar".into(),
            sha256: digest,
            size: bytes.len() as u64,
            filename: Path::new(path).file_name().unwrap().to_string_lossy().into_owned(),
        }
    }

    fn prepare_update_fixture(label: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = temporary_update_root(label);
        let instance = root.join("Pack");
        let game = instance.join(".minecraft");
        let stage = root.join("PackUpdate");
        let stage_game = stage.join(".minecraft");
        fs::create_dir_all(game.join("mods")).unwrap();
        fs::create_dir_all(stage_game.join("mods")).unwrap();
        fs::write(instance.join("instance.json"), br#"{"name":"Pack","pack_version":"1"}"#).unwrap();
        fs::write(game.join(crate::fme::MANIFEST_FILE), b"old manifest").unwrap();
        fs::write(game.join(crate::fme::LOCK_FILE), b"old lock").unwrap();
        fs::write(game.join("options.txt"), b"user options").unwrap();
        fs::write(stage.join("instance.json"), br#"{"name":"PackUpdate"}"#).unwrap();
        fs::write(stage_game.join(crate::fme::MANIFEST_FILE), b"new manifest").unwrap();
        let empty_lock = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "0".repeat(64),
            entries: Vec::new(),
        };
        fs::write(stage_game.join(crate::fme::LOCK_FILE), empty_lock.to_toml().unwrap()).unwrap();
        (root, instance, stage)
    }

    fn write_runtime_profile(game_dir: &Path, id: &str, parent: Option<&str>) {
        let directory = game_dir.join("versions").join(id);
        fs::create_dir_all(&directory).unwrap();
        let mut profile = json!({"id":id,"type":"release"});
        if let Some(parent) = parent {
            profile["inheritsFrom"] = json!(parent);
        } else {
            profile["downloads"] = json!({
                "client":{"url":"https://launcher.mojang.com/client.jar","sha1":"0".repeat(40)}
            });
            fs::write(directory.join(format!("{id}.jar")), b"minecraft-client-jar").unwrap();
        }
        fs::write(directory.join(format!("{id}.json")), serde_json::to_vec(&profile).unwrap()).unwrap();
    }

    #[test]
    fn successful_modpack_update_replaces_only_locked_files_and_metadata() {
        let (root, instance, stage) = prepare_update_fixture("success");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        fs::write(game.join("mods/old.jar"), b"old managed mod").unwrap();
        fs::write(stage_game.join("mods/new.jar"), b"new managed mod").unwrap();
        let previous = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "0".repeat(64),
            entries: vec![lock_entry("mods/old.jar", b"old managed mod", "v1")],
        };
        let next = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "1".repeat(64),
            entries: vec![lock_entry("mods/new.jar", b"new managed mod", "v2")],
        };
        let next_lock_bytes = next.to_toml().unwrap();
        fs::write(stage_game.join(crate::fme::LOCK_FILE), &next_lock_bytes).unwrap();
        let metadata = br#"{"name":"Pack","pack_version":"2"}"#;
        publish_update_transaction(
            &instance, &game, &stage, &stage_game, &previous, &next,
            b"new manifest", metadata
        ).unwrap();

        assert_eq!(fs::read(game.join("mods/new.jar")).unwrap(), b"new managed mod");
        assert!(!game.join("mods/old.jar").exists());
        assert_eq!(fs::read(game.join("options.txt")).unwrap(), b"user options");
        assert_eq!(fs::read(game.join(crate::fme::MANIFEST_FILE)).unwrap(), b"new manifest");
        assert_eq!(fs::read(game.join(crate::fme::LOCK_FILE)).unwrap(), next_lock_bytes.as_bytes());
        assert_eq!(fs::read(instance.join("instance.json")).unwrap(), metadata);
        assert!(!fs::read_dir(&instance).unwrap().any(|entry|
            entry.unwrap().file_name().to_string_lossy().starts_with(".ferrum-pack-update-backup-")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_profile_specs_reject_traversal_and_nonportable_ids() {
        for id in [".", "..", "CON", "NUL", "COM1", "LPT9", "1.21.1."] {
            let metadata = json!({
                "mc_version":"1.21.1",
                "loader":"vanilla",
                "version_id":id
            });
            assert!(runtime_profile_specs(&metadata).is_err(), "accepted unsafe runtime ID {id}");
        }
        assert!(runtime_profile_specs(&json!({
            "mc_version":"1.21.1",
            "loader":"vanilla",
            "version_id":"1.21.1"
        })).is_ok());
    }

    #[test]
    fn runtime_migration_publishes_new_profiles_and_preserves_previous_versions() {
        let (root, instance, stage) = prepare_update_fixture("runtime-migration");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        let old_base = "1.20.1";
        let old_profile = "fabric-loader-0.15.0-1.20.1";
        let next_base = "1.21.1";
        let next_profile = "fabric-loader-0.16.0-1.21.1";
        write_runtime_profile(&game, old_base, None);
        write_runtime_profile(&game, old_profile, Some(old_base));
        write_runtime_profile(&stage_game, next_base, None);
        write_runtime_profile(&stage_game, next_profile, Some(next_base));

        let empty = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "1".repeat(64),
            entries: Vec::new(),
        };
        let lock_bytes = empty.to_toml().unwrap();
        fs::write(stage_game.join(crate::fme::LOCK_FILE), &lock_bytes).unwrap();
        let metadata = serde_json::to_vec(&json!({
            "name":"Pack",
            "pack_name":"Pack",
            "pack_version":"2",
            "mc_version":next_base,
            "loader":"fabric",
            "loader_version":"0.16.0",
            "version_id":next_profile,
            "game_directory":".minecraft"
        })).unwrap();

        publish_update_transaction(
            &instance,
            &game,
            &stage,
            &stage_game,
            &empty,
            &empty,
            b"new manifest",
            &metadata,
        ).unwrap();

        assert!(game.join("versions").join(next_base).join(format!("{next_base}.json")).is_file());
        assert!(game.join("versions").join(next_profile).join(format!("{next_profile}.json")).is_file());
        assert!(game.join("versions").join(old_base).join(format!("{old_base}.json")).is_file());
        assert!(game.join("versions").join(old_profile).join(format!("{old_profile}.json")).is_file());
        let installed_metadata: Value = serde_json::from_slice(&fs::read(instance.join("instance.json")).unwrap()).unwrap();
        assert_eq!(installed_metadata["mc_version"], next_base);
        assert_eq!(installed_metadata["loader"], "fabric");
        assert_eq!(installed_metadata["version_id"], next_profile);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_migration_rejects_missing_client_jar_before_mutating_instance() {
        let (root, instance, stage) = prepare_update_fixture("runtime-invalid");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        let version = "1.21.1";
        let version_dir = stage_game.join("versions").join(version);
        fs::create_dir_all(&version_dir).unwrap();
        fs::write(version_dir.join(format!("{version}.json")), serde_json::to_vec(&json!({
            "id":version,
            "type":"release",
            "downloads":{"client":{"url":"https://launcher.mojang.com/client.jar","sha1":"0".repeat(40)}}
        })).unwrap()).unwrap();

        let empty = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "1".repeat(64),
            entries: Vec::new(),
        };
        fs::write(stage_game.join(crate::fme::LOCK_FILE), empty.to_toml().unwrap()).unwrap();
        let metadata = serde_json::to_vec(&json!({
            "name":"Pack",
            "mc_version":version,
            "loader":"vanilla",
            "loader_version":null,
            "version_id":version
        })).unwrap();

        let error = publish_update_transaction(
            &instance,
            &game,
            &stage,
            &stage_game,
            &empty,
            &empty,
            b"new manifest",
            &metadata,
        ).unwrap_err();

        assert!(error.contains("client JAR"));
        assert!(!game.join("versions").exists());
        assert_eq!(fs::read(game.join(crate::fme::MANIFEST_FILE)).unwrap(), b"old manifest");
        assert_eq!(fs::read(game.join(crate::fme::LOCK_FILE)).unwrap(), b"old lock");
        assert_eq!(fs::read(instance.join("instance.json")).unwrap(), br#"{"name":"Pack","pack_version":"1"}"#);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn runtime_migration_rolls_back_new_profiles_when_later_publication_fails() {
        let (root, instance, stage) = prepare_update_fixture("runtime-rollback");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        let next_base = "1.21.1";
        let next_profile = "fabric-loader-0.16.0-1.21.1";
        write_runtime_profile(&stage_game, next_base, None);
        write_runtime_profile(&stage_game, next_profile, Some(next_base));
        let empty = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "1".repeat(64),
            entries: Vec::new(),
        };
        fs::write(stage_game.join(crate::fme::LOCK_FILE), empty.to_toml().unwrap()).unwrap();
        let metadata = serde_json::to_vec(&json!({
            "name":"Pack",
            "mc_version":next_base,
            "loader":"fabric",
            "loader_version":"0.16.0",
            "version_id":next_profile
        })).unwrap();

        fs::remove_file(instance.join("instance.json")).unwrap();
        fs::create_dir(instance.join("instance.json")).unwrap();
        let error = publish_update_transaction(
            &instance,
            &game,
            &stage,
            &stage_game,
            &empty,
            &empty,
            b"new manifest",
            &metadata,
        ).unwrap_err();

        assert!(error.contains("existing instance metadata must be a regular file"));
        assert!(!game.join("versions").join(next_base).exists());
        assert!(!game.join("versions").join(next_profile).exists());
        assert_eq!(fs::read(game.join(crate::fme::MANIFEST_FILE)).unwrap(), b"old manifest");
        assert_eq!(fs::read(game.join(crate::fme::LOCK_FILE)).unwrap(), b"old lock");
        assert!(instance.join("instance.json").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn provider_update_can_take_over_an_unchanged_pack_owned_mod_override() {
        let (root, instance, stage) = prepare_update_fixture("provider-takeover");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        let old_bytes = b"old local override jar";
        let provider_bytes = b"new provider jar";
        fs::write(game.join("mods/local.jar"), old_bytes).unwrap();
        fs::write(stage_game.join("mods/local.jar"), provider_bytes).unwrap();

        use sha2::{Digest, Sha256};
        let old_hash = Sha256::digest(old_bytes).iter()
            .map(|byte| format!("{byte:02x}")).collect::<String>();
        fs::create_dir_all(game.join(".ferrum")).unwrap();
        fs::write(game.join(".ferrum/pack-overrides.json"), serde_json::to_vec(&json!({
            "schema":1,
            "entries":[{"path":"mods/local.jar","size":old_bytes.len(),"sha256":old_hash}]
        })).unwrap()).unwrap();

        let previous = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "0".repeat(64),
            entries: Vec::new(),
        };
        let next = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "1".repeat(64),
            entries: vec![lock_entry("mods/local.jar", provider_bytes, "provider-v2")],
        };
        fs::write(stage_game.join(crate::fme::LOCK_FILE), next.to_toml().unwrap()).unwrap();

        let summary = publish_update_transaction(
            &instance,
            &game,
            &stage,
            &stage_game,
            &previous,
            &next,
            b"new manifest",
            br#"{"name":"Pack","pack_version":"2"}"#,
        ).unwrap();

        assert_eq!(fs::read(game.join("mods/local.jar")).unwrap(), provider_bytes);
        assert_eq!(summary["provider_managed_files"], 1);
        let registry: Value = serde_json::from_slice(&fs::read(game.join(".ferrum/pack-overrides.json")).unwrap()).unwrap();
        assert!(registry["entries"].as_array().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_modpack_update_rolls_back_managed_files_and_preserves_unmanaged_collisions() {
        let (root, instance, stage) = prepare_update_fixture("rollback");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        fs::write(game.join("mods/replace.jar"), b"old managed mod").unwrap();
        fs::write(game.join("mods/user.jar"), b"user-owned mod").unwrap();
        fs::write(stage_game.join("mods/replace.jar"), b"new managed mod").unwrap();
        fs::write(stage_game.join("mods/user.jar"), b"must not overwrite").unwrap();
        let previous = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "0".repeat(64),
            entries: vec![lock_entry("mods/replace.jar", b"old managed mod", "v1")],
        };
        let next = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "1".repeat(64),
            entries: vec![
                lock_entry("mods/replace.jar", b"new managed mod", "v2"),
                lock_entry("mods/user.jar", b"must not overwrite", "dependency"),
            ],
        };
        let original_metadata = fs::read(instance.join("instance.json")).unwrap();
        let error = publish_update_transaction(
            &instance, &game, &stage, &stage_game, &previous, &next,
            b"new manifest", br#"{"name":"Pack","pack_version":"2"}"#
        ).unwrap_err();

        assert!(error.contains("unmanaged or locally modified file"));
        assert_eq!(fs::read(game.join("mods/replace.jar")).unwrap(), b"old managed mod");
        assert_eq!(fs::read(game.join("mods/user.jar")).unwrap(), b"user-owned mod");
        assert_eq!(fs::read(game.join(crate::fme::MANIFEST_FILE)).unwrap(), b"old manifest");
        assert_eq!(fs::read(game.join(crate::fme::LOCK_FILE)).unwrap(), b"old lock");
        assert_eq!(fs::read(instance.join("instance.json")).unwrap(), original_metadata);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_transaction_rolls_back_pack_override_files_and_registry() {
        let (root, instance, stage) = prepare_update_fixture("override-rollback");
        let game = instance.join(".minecraft");
        let stage_game = stage.join(".minecraft");
        fs::create_dir_all(game.join("config")).unwrap();
        fs::create_dir_all(stage_game.join("config")).unwrap();
        fs::create_dir_all(game.join(".ferrum")).unwrap();
        fs::create_dir_all(stage_game.join(".ferrum")).unwrap();

        let old_bytes = b"old pack configuration";
        let next_bytes = b"new pack configuration";
        fs::write(game.join("config/pack.toml"), old_bytes).unwrap();
        fs::write(stage_game.join("config/pack.toml"), next_bytes).unwrap();

        fn registry_bytes(path: &str, bytes: &[u8]) -> Vec<u8> {
            use sha2::{Digest, Sha256};
            let sha256 = Sha256::digest(bytes).iter()
                .map(|byte| format!("{byte:02x}")).collect::<String>();
            serde_json::to_vec(&json!({
                "schema":1,
                "entries":[{"path":path,"size":bytes.len(),"sha256":sha256}]
            })).unwrap()
        }
        let old_registry = registry_bytes("config/pack.toml", old_bytes);
        let next_registry = registry_bytes("config/pack.toml", next_bytes);
        fs::write(game.join(".ferrum/pack-overrides.json"), &old_registry).unwrap();
        fs::write(stage_game.join(".ferrum/pack-overrides.json"), next_registry).unwrap();

        // Force a failure after override, manifest and lock publication:
        // the transaction must restore every original file and the registry.
        fs::remove_file(instance.join("instance.json")).unwrap();
        fs::create_dir(instance.join("instance.json")).unwrap();
        let empty = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "0".repeat(64),
            entries: Vec::new(),
        };
        let error = publish_update_transaction(
            &instance,
            &game,
            &stage,
            &stage_game,
            &empty,
            &empty,
            b"new manifest",
            br#"{"name":"Pack","pack_version":"2"}"#,
        ).unwrap_err();

        assert!(error.contains("existing instance metadata must be a regular file"));
        assert_eq!(fs::read(game.join("config/pack.toml")).unwrap(), old_bytes);
        assert_eq!(fs::read(game.join(".ferrum/pack-overrides.json")).unwrap(), old_registry);
        assert_eq!(fs::read(game.join(crate::fme::MANIFEST_FILE)).unwrap(), b"old manifest");
        assert_eq!(fs::read(game.join(crate::fme::LOCK_FILE)).unwrap(), b"old lock");
        assert!(instance.join("instance.json").is_dir());
        assert!(!fs::read_dir(&instance).unwrap().any(|entry|
            entry.unwrap().file_name().to_string_lossy().starts_with(".ferrum-pack-update-backup-")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn modpack_source_requires_provider_project_and_version() {
        let invalid = json!({"source_provider":"vanilla"});
        assert!(source_details(&invalid).is_err());
        let valid = json!({
            "source_provider":"modrinth",
            "project":"abc123",
            "source_version":"v2",
            "mc_version":"1.21.1",
            "loader":"fabric"
        });
        let result = source_details(&valid).unwrap();
        assert_eq!(result.0, "modrinth");
        assert_eq!(result.1, "abc123");
        assert_eq!(result.2, "v2");
    }
}
