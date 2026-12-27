//! Native per-instance Minecraft content inventory and file operations.
//! All paths are constrained to one managed content directory and symlinks are rejected.

use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static INSTALL_COUNTER: AtomicU64 = AtomicU64::new(0);

const CONTENT_TYPES: [&str; 3] = ["mods", "resourcepacks", "shaderpacks"];

fn valid_instance_name(value: &str) -> bool {
    !value.is_empty() && value.len() <= 100 && !value.starts_with('.')
        && !value.contains('/') && !value.contains('\\')
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'(' | b')'))
}

fn content_type(value: &str) -> Result<&'static str, String> {
    CONTENT_TYPES.iter().copied().find(|kind| *kind == value)
        .ok_or_else(|| "content_type must be mods, resourcepacks or shaderpacks".to_owned())
}

fn instance_context(root: &Path, name: &str) -> Result<(PathBuf, PathBuf, Value), String> {
    if !valid_instance_name(name) {
        return Err("invalid Minecraft instance name".into());
    }
    let instance_path = crate::instances_directory(root)?.join(name);
    let instance_meta = fs::symlink_metadata(&instance_path)
        .map_err(|e| format!("could not inspect Minecraft instance: {e}"))?;
    if instance_meta.file_type().is_symlink() || !instance_meta.is_dir() {
        return Err("Minecraft instance must be a real directory".into());
    }
    let metadata_path = instance_path.join("instance.json");
    let metadata = fs::symlink_metadata(&metadata_path)
        .map_err(|e| format!("could not inspect instance metadata: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return Err("instance metadata must be a regular file no larger than 1 MiB".into());
    }
    let value: Value = serde_json::from_slice(&fs::read(metadata_path).map_err(|e| e.to_string())?)
        .map_err(|e| format!("invalid instance metadata: {e}"))?;
    let relative = value.get("game_directory").and_then(Value::as_str).unwrap_or(".minecraft");
    if relative != ".minecraft" {
        let path = Path::new(relative);
        if relative.is_empty() || relative.contains('\\') || relative.contains(':')
            || path.components().any(|part| !matches!(part, Component::Normal(_))) {
            return Err("instance metadata contains an unsafe game directory".into());
        }
    }
    let game_dir = instance_path.join(relative);
    let meta = fs::symlink_metadata(&game_dir)
        .map_err(|e| format!("Minecraft game directory is unavailable: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("Minecraft game directory must be a real directory".into());
    }
    Ok((instance_path, game_dir, value))
}

fn game_directory(root: &Path, name: &str) -> Result<PathBuf, String> {
    instance_context(root, name).map(|(_, game_dir, _)| game_dir)
}

fn safe_content_path(game_dir: &Path, kind: &str, relative: &str) -> Result<PathBuf, String> {
    let kind = content_type(kind)?;
    let path = Path::new(relative);
    let parts: Vec<_> = path.components().collect();
    if parts.len() != 2
        || !matches!(parts[0], Component::Normal(value) if value == kind)
        || !matches!(parts[1], Component::Normal(_))
        || relative.contains('\\') || relative.contains(':')
    {
        return Err("content path must name one file or folder directly inside its selected content directory".into());
    }
    Ok(game_dir.join(path))
}

fn is_content_item(kind: &str, path: &Path, file_type: &fs::FileType) -> bool {
    if file_type.is_symlink() { return false; }
    let name = path.file_name().and_then(|value| value.to_str()).unwrap_or("");
    let effective = name.strip_suffix(".disabled").unwrap_or(name);
    if file_type.is_file() {
        match kind {
            "mods" => effective.to_ascii_lowercase().ends_with(".jar"),
            "resourcepacks" => effective.to_ascii_lowercase().ends_with(".zip"),
            "shaderpacks" => effective.to_ascii_lowercase().ends_with(".zip"),
            _ => false,
        }
    } else if file_type.is_dir() {
        match kind {
            "mods" => false,
            "resourcepacks" => path.join("pack.mcmeta").is_file(),
            "shaderpacks" => true,
            _ => false,
        }
    } else {
        false
    }
}

pub fn list(root: &Path, instance_name: &str, selected_type: &str) -> Result<Value, String> {
    let kind = content_type(selected_type)?;
    let game_dir = game_directory(root, instance_name)?;
    let directory = game_dir.join(kind);
    match fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"instance":instance_name,"content_type":kind,"items":[],"count":0}));
        }
        Err(error) => return Err(format!("could not inspect {kind} directory: {error}")),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!("{kind} directory must be a real directory, not a symbolic link"));
        }
        Ok(_) => {}
    }
    let managed_records = read_managed_records(&game_dir)?;
    let managed_by_path: HashMap<String, &Value> = managed_records.iter()
        .filter_map(|record| record.get("file_path").and_then(Value::as_str)
            .map(|path| (path.to_owned(), record)))
        .collect();
    let mut items = Vec::new();
    for entry in fs::read_dir(&directory).map_err(|e| format!("could not list {kind}: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let path = entry.path();
        if !is_content_item(kind, &path, &file_type) { continue; }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let relative = format!("{kind}/{file_name}");
        let enabled = !file_name.ends_with(".disabled");
        let size = if file_type.is_file() {
            entry.metadata().map(|meta| meta.len()).unwrap_or(0)
        } else { 0 };
        items.push(json!({
            "file_name": file_name,
            "file_path": relative,
            "content_type": kind,
            "enabled": enabled,
            "is_directory": file_type.is_dir(),
            "size": size,
            "managed": managed_by_path.contains_key(&relative),
            "pinned": managed_by_path.get(&relative)
                .and_then(|record| record.get("pinned").and_then(Value::as_bool)).unwrap_or(false),
            "provider": managed_by_path.get(&relative)
                .and_then(|record| record.get("provider").and_then(Value::as_str)).unwrap_or(""),
            "project_id": managed_by_path.get(&relative)
                .and_then(|record| record.get("project_id").and_then(Value::as_str)).unwrap_or("")
        }));
    }
    items.sort_by(|a,b| a["file_name"].as_str().unwrap_or("").to_lowercase()
        .cmp(&b["file_name"].as_str().unwrap_or("").to_lowercase()));
    let count = items.len();
    Ok(json!({"instance":instance_name,"content_type":kind,"items":items,"count":count}))
}

pub fn toggle(
    root: &Path,
    instance_name: &str,
    selected_type: &str,
    relative_path: &str,
    enabled: bool,
) -> Result<Value, String> {
    let kind = content_type(selected_type)?;
    let game_dir = game_directory(root, instance_name)?;
    let source = safe_content_path(&game_dir, kind, relative_path)?;
    let meta = fs::symlink_metadata(&source)
        .map_err(|e| format!("could not inspect content item: {e}"))?;
    if meta.file_type().is_symlink() || (!meta.is_file() && !meta.is_dir()) {
        return Err("content item must be a regular file or directory, not a symbolic link".into());
    }
    let source_name = source.file_name().and_then(|value| value.to_str())
        .ok_or_else(|| "content item has an invalid filename".to_owned())?;
    let disabled = source_name.ends_with(".disabled");
    if enabled == !disabled {
        return Ok(json!({"updated":false,"enabled":enabled,"file_path":relative_path}));
    }
    let destination = if enabled {
        source.with_file_name(source_name.strip_suffix(".disabled")
            .ok_or_else(|| "disabled content item has an invalid name".to_owned())?)
    } else {
        source.with_file_name(format!("{source_name}.disabled"))
    };
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err("cannot toggle content because the destination already exists".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect content destination: {error}")),
    }
    fs::rename(&source, &destination).map_err(|e| format!("could not change content state: {e}"))?;
    let filename = destination.file_name().and_then(|value| value.to_str()).unwrap_or("");
    let new_relative = format!("{kind}/{filename}");
    if let Err(error) = update_managed_path(&game_dir, relative_path, Some(&new_relative)) {
        let _ = fs::rename(&destination, &source);
        return Err(error);
    }
    Ok(json!({"updated":true,"enabled":enabled,"file_path":new_relative}))
}

fn ensure_tree_has_no_symlinks(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() { return Err("content folder contains a symbolic link; refusing to remove it".into()); }
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
            ensure_tree_has_no_symlinks(&entry.map_err(|e| e.to_string())?.path())?;
        }
    } else if !meta.is_file() {
        return Err("content item contains an unsupported filesystem entry".into());
    }
    Ok(())
}

pub fn remove(
    root: &Path,
    instance_name: &str,
    selected_type: &str,
    relative_path: &str,
) -> Result<Value, String> {
    let kind = content_type(selected_type)?;
    let game_dir = game_directory(root, instance_name)?;
    let target = safe_content_path(&game_dir, kind, relative_path)?;
    ensure_tree_has_no_symlinks(&target)?;
    let meta = fs::symlink_metadata(&target).map_err(|e| format!("could not inspect content item: {e}"))?;
    if meta.is_dir() {
        fs::remove_dir_all(&target).map_err(|e| format!("could not remove content folder: {e}"))?;
    } else {
        fs::remove_file(&target).map_err(|e| format!("could not remove content file: {e}"))?;
    }
    let registry_warning = update_managed_path(&game_dir, relative_path, None).err();
    Ok(json!({"removed":true,"file_path":relative_path,"content_type":kind,"registry_warning":registry_warning}))
}

fn loader_from_metadata(metadata: &Value) -> Result<crate::fme::Loader, String> {
    match metadata.get("loader").and_then(Value::as_str).unwrap_or("vanilla").to_ascii_lowercase().as_str() {
        "vanilla" => Ok(crate::fme::Loader::Vanilla),
        "fabric" => Ok(crate::fme::Loader::Fabric),
        "quilt" => Ok(crate::fme::Loader::Quilt),
        "forge" => Ok(crate::fme::Loader::Forge),
        "neoforge" => Ok(crate::fme::Loader::NeoForge),
        other => Err(format!("unsupported Minecraft instance loader: {other}")),
    }
}

fn target_manifest(metadata: &Value, mods: Vec<crate::fme::ModDependency>) -> Result<crate::fme::Manifest, String> {
    let minecraft_version = metadata.get("mc_version").and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "instance metadata is missing mc_version".to_owned())?;
    let manifest = crate::fme::Manifest {
        schema: crate::fme::MANIFEST_SCHEMA,
        pack: crate::fme::PackMetadata {
            id: "ferrum-native-content".into(),
            name: "Ferrum Managed Content".into(),
            version: "1".into(),
            summary: Some("Managed by Ferrum's native Minecraft engine".into()),
            authors: vec!["Ferrum".into()],
        },
        minecraft: crate::fme::MinecraftTarget {
            version: minecraft_version.to_owned(),
            loader: loader_from_metadata(metadata)?,
            loader_version: metadata.get("loader_version").and_then(Value::as_str)
                .filter(|value| !value.is_empty()).map(str::to_owned),
        },
        mods,
    };
    let issues = manifest.validate();
    if !issues.is_empty() {
        return Err(issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; "));
    }
    Ok(manifest)
}

pub async fn search(
    root: &Path,
    instance_name: &str,
    provider: &str,
    query: &str,
) -> Result<Value, String> {
    let (_, _, metadata) = instance_context(root, instance_name)?;
    let target = target_manifest(&metadata, Vec::new())?;
    if target.minecraft.loader == crate::fme::Loader::Vanilla {
        return Err("Install a Fabric, Quilt, Forge or NeoForge instance before adding mods.".into());
    }
    let mut results = match provider {
        "modrinth" => {
            crate::fme_resolver::search_modrinth_projects(query, &target, 12).await
                .map_err(|error| error.to_string())?
        }
        "curseforge" => {
            let key = crate::auth::curseforge_api_key()?;
            crate::fme_resolver::search_curseforge_projects(query, &target, &key, 12).await
                .map_err(|error| error.to_string())?
        }
        _ => return Err("provider must be modrinth or curseforge".into()),
    };

    for result in &mut results {
        let project_id = result.get("project_id").and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "provider search result is missing project_id".to_owned())?;
        let versions = match provider {
            "modrinth" => crate::fme_resolver::list_modrinth_project_versions(&project_id, &target, 40).await,
            "curseforge" => {
                let key = crate::auth::curseforge_api_key()?;
                crate::fme_resolver::list_curseforge_project_versions(&project_id, &target, &key, 40).await
            }
            _ => unreachable!(),
        }.map_err(|error| error.to_string())?;

        let version_ids = versions.iter().filter_map(|item|
            item.get("version_id").and_then(Value::as_str).map(str::to_owned)
        ).collect::<Vec<_>>();
        if version_ids.is_empty() { continue; }
        let labels = versions.iter().map(|item| {
            let name = item.get("name").and_then(Value::as_str)
                .or_else(|| item.get("version_number").and_then(Value::as_str))
                .or_else(|| item.get("file_name").and_then(Value::as_str))
                .unwrap_or("Version");
            let published = item.get("date_published").and_then(Value::as_str).unwrap_or("");
            if published.is_empty() { name.to_owned() } else { format!("{name} ({published})") }
        }).collect::<Vec<_>>();
        result["versions"] = json!(version_ids);
        result["version_labels"] = json!(labels);
        result["default_version"] = json!(version_ids.first());
        let title = result.get("name").cloned().unwrap_or(Value::String("Unnamed mod".into()));
        let description = result.get("summary").cloned().unwrap_or(Value::String(String::new()));
        let slug = result.get("slug").and_then(Value::as_str).unwrap_or(&project_id).to_owned();
        result["title"] = title;
        result["description"] = description;
        result["project_url"] = if provider == "modrinth" {
            json!(format!("https://modrinth.com/mod/{slug}"))
        } else {
            json!(format!("https://www.curseforge.com/minecraft/mc-mods/{project_id}"))
        };
    }
    results.retain(|item| item.get("versions").and_then(Value::as_array).is_some_and(|versions| !versions.is_empty()));
    let count = results.len();
    Ok(json!({"provider":provider,"instance":instance_name,"results":results,"count":count}))
}

fn ensure_real_directory(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() =>
            Err(format!("{label} must be a real directory, not a symbolic link")),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
            fs::create_dir(path).map_err(|error| format!("could not create {label}: {error}")),
        Err(error) => Err(format!("could not inspect {label}: {error}")),
    }
}

fn validate_mod_destination(path: &str) -> Result<(String, String), String> {
    let path_buf = Path::new(path);
    let parts: Vec<_> = path_buf.components().collect();
    if parts.len() != 2 || !matches!(parts[0], Component::Normal(name) if name == "mods")
        || !matches!(parts[1], Component::Normal(_)) || path.contains('\\') || path.contains(':') {
        return Err(format!("mod destination must be mods/<filename>, got {path}"));
    }
    let filename = path_buf.file_name().and_then(|value| value.to_str())
        .ok_or_else(|| "resolved mod has an invalid filename".to_owned())?;
    if !filename.to_ascii_lowercase().ends_with(".jar") || filename.len() > 240
        || filename.chars().any(char::is_control) {
        return Err(format!("resolved content file is not a safe JAR filename: {filename}"));
    }
    Ok(("mods".into(), filename.to_owned()))
}

fn registry_directory(game_dir: &Path) -> Result<PathBuf, String> {
    let ferrum_dir = game_dir.join(".ferrum");
    ensure_real_directory(&ferrum_dir, "Ferrum metadata directory")?;
    let registry = ferrum_dir.join("native-content");
    ensure_real_directory(&registry, "Ferrum content registry")?;
    Ok(registry)
}

pub async fn install(
    root: &Path,
    instance_name: &str,
    provider: &str,
    project_id: &str,
    version_id: &str,
) -> Result<Value, String> {
    crate::launch::ensure_stopped(root, instance_name)?;
    if project_id.is_empty() || project_id.len() > 128
        || !project_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) {
        return Err("invalid provider project ID".into());
    }
    if version_id.is_empty() || version_id.len() > 128
        || !version_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return Err("invalid provider version ID".into());
    }
    let (instance_path, game_dir, metadata) = instance_context(root, instance_name)?;
    let records = read_managed_records(&game_dir)?;
    let existing_fme_lock = read_valid_fme_lock(&game_dir)?;
    let provider_kind = match provider {
        "modrinth" => crate::fme::Provider::Modrinth,
        "curseforge" => crate::fme::Provider::CurseForge,
        _ => return Err("provider must be modrinth or curseforge".into()),
    };
    let target = target_manifest(&metadata, Vec::new())?;
    if target.minecraft.loader == crate::fme::Loader::Vanilla {
        return Err("Mods require a Fabric, Quilt, Forge or NeoForge instance.".into());
    }

    let (install_path, selected_label) = match provider {
        "modrinth" => {
            let versions = crate::fme_resolver::list_modrinth_project_versions(project_id, &target, 100).await
                .map_err(|error| error.to_string())?;
            let selected = versions.iter().find(|item|
                item.get("version_id").and_then(Value::as_str) == Some(version_id)
            ).ok_or_else(|| "selected Modrinth version is not compatible with this instance".to_owned())?;
            (
                selected.get("install_path").and_then(Value::as_str).unwrap_or("").to_owned(),
                selected.get("version_number").and_then(Value::as_str).unwrap_or(version_id).to_owned()
            )
        }
        "curseforge" => {
            let key = crate::auth::curseforge_api_key()?;
            let versions = crate::fme_resolver::list_curseforge_project_versions(project_id, &target, &key, 100).await
                .map_err(|error| error.to_string())?;
            let selected = versions.iter().find(|item|
                item.get("version_id").and_then(Value::as_str) == Some(version_id)
            ).ok_or_else(|| "selected CurseForge file is not compatible with this instance".to_owned())?;
            (
                selected.get("install_path").and_then(Value::as_str).unwrap_or("").to_owned(),
                selected.get("name").and_then(Value::as_str).unwrap_or(version_id).to_owned()
            )
        }
        _ => unreachable!(),
    };
    validate_mod_destination(&install_path)?;

    let dependency = crate::fme::ModDependency {
        enabled: true,
        provider: provider_kind,
        project_id: project_id.to_owned(),
        version_id: version_id.to_owned(),
        path: install_path.clone(),
        direct_url: None,
        expected_size: None,
        expected_hashes: Default::default(),
        side: crate::fme::ModSide::Both,
        required: true,
        pinned: false,
    };
    let manifest = target_manifest(&metadata, vec![dependency])?;
    let api_key = crate::auth::curseforge_api_key().ok();
    let (expanded_manifest, resolution) = crate::fme_resolver::resolve_manifest_with_dependencies_and_key(
        &manifest, api_key.as_deref()
    ).await.map_err(|error| error.to_string())?;
    if resolution.artifacts.is_empty() {
        return Err("provider did not resolve any downloadable mod files".into());
    }
    let manifest_bytes = toml::to_string_pretty(&expanded_manifest)
        .map_err(|error| format!("could not serialize native mod manifest: {error}"))?;

    let nonce = INSTALL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = instance_path.join(format!(".ferrum-content-stage-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging).map_err(|error| format!("could not create content staging directory: {error}"))?;
    let result = async {
        let lock = crate::fme_resolver::download_and_lock_reusing(
            &expanded_manifest, manifest_bytes.as_bytes(), &resolution, &staging, &game_dir
        ).await.map_err(|error| error.to_string())?;
        let mods_dir = game_dir.join("mods");
        ensure_real_directory(&mods_dir, "mods directory")?;
        let registry = registry_directory(&game_dir)?;
        let existing_by_identity: HashMap<String, Value> = records.iter().map(|record| {
            let identity = format!("{}:{}", record["provider"].as_str().unwrap_or(""), record["project_id"].as_str().unwrap_or(""));
            (identity, record.clone())
        }).collect();
        let requested_identity = format!("{provider}:{project_id}");
        let mut reused_dependencies = 0usize;
        let mut publish: Vec<(Option<PathBuf>, PathBuf, PathBuf, Value)> = Vec::new();

        for entry in &lock.entries {
            let (_, filename) = validate_mod_destination(&entry.path)?;
            let provider_name = provider_for(entry);
            let identity = format!("{provider_name}:{}", entry.project_id);
            if let Some(existing) = existing_by_identity.get(&identity) {
                let existing_version = existing.get("version_id").and_then(Value::as_str).unwrap_or("");
                let existing_path = existing.get("file_path").and_then(Value::as_str).unwrap_or("");
                if identity == requested_identity {
                    return Err("this mod is already installed in the selected instance".into());
                }
                if existing_version == entry.version_id && existing_path == entry.path {
                    let _ = verify_registry_file(&game_dir, existing)?;
                    reused_dependencies += 1;
                    continue;
                }
                return Err(format!(
                    "required dependency {} is already installed at a different version or path; resolve that dependency first",
                    entry.project_id
                ));
            }

            let source = staging.join(&entry.path);
            let destination = game_dir.join(&entry.path);
            let reused_fme_file = existing_fme_lock.as_ref().is_some_and(|existing_lock|
                existing_lock.entries.iter().any(|locked|
                    locked.provider == entry.provider
                        && locked.project_id == entry.project_id
                        && locked.version_id == entry.version_id
                        && locked.path == entry.path
                        && locked.size == entry.size
                        && locked.sha256.eq_ignore_ascii_case(&entry.sha256)
                )
            );
            if reused_fme_file && identity == requested_identity {
                return Err("this mod is already part of the installed modpack".into());
            }
            let source_to_publish = if reused_fme_file {
                let meta = fs::symlink_metadata(&destination)
                    .map_err(|error| format!("FME-locked dependency {} is missing: {error}", entry.path))?;
                if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != entry.size
                    || !sha256_file(&destination)?.eq_ignore_ascii_case(&entry.sha256) {
                    return Err(format!("FME-locked dependency {} failed integrity verification", entry.path));
                }
                reused_dependencies += 1;
                None
            } else {
                let source_meta = fs::symlink_metadata(&source)
                    .map_err(|error| format!("staged mod is missing: {error}"))?;
                if source_meta.file_type().is_symlink() || !source_meta.is_file() || source_meta.len() != entry.size {
                    return Err(format!("staged mod failed final file validation: {}", entry.path));
                }
                if !sha256_file(&source)?.eq_ignore_ascii_case(&entry.sha256) {
                    return Err(format!("staged mod failed SHA-256 validation: {}", entry.path));
                }
                match fs::symlink_metadata(&destination) {
                    Ok(_) => return Err(format!("refusing to overwrite existing or unmanaged file: {}", entry.path)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("could not inspect mod destination: {error}")),
                }
                Some(source)
            };
            let registry_path = registry.join(format!("{provider_name}-{}.json", entry.project_id));
            match fs::symlink_metadata(&registry_path) {
                Ok(_) => return Err(format!("project {} already has a registry entry", entry.project_id)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not inspect content registry: {error}")),
            }
            publish.push((source_to_publish, destination, registry_path, registry_value(entry)));
        }

        let mut published_files = Vec::new();
        let mut published_registry = Vec::new();
        for (source, destination, registry_path, record) in &publish {
            if let Some(source) = source {
                if let Err(error) = fs::hard_link(source, destination) {
                    for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
                    for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
                    return Err(format!("could not publish mod file without overwriting existing content: {error}"));
                }
                published_files.push(destination.clone());
            }
            let record_temp = staging.join(format!("{}.registry.tmp", published_registry.len()));
            let record_bytes = serde_json::to_vec_pretty(record)
                .map_err(|error| format!("could not serialize content registry record: {error}"))?;
            if let Err(error) = fs::write(&record_temp, record_bytes) {
                for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
                for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
                return Err(format!("could not stage native content registry record: {error}"));
            }
            if let Err(error) = fs::hard_link(&record_temp, registry_path) {
                for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
                for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
                return Err(format!("could not publish native content registry record: {error}"));
            }
            let _ = fs::remove_file(record_temp);
            published_registry.push(registry_path.clone());
        }

        Ok::<Value, String>(json!({
            "installed":true,
            "instance":instance_name,
            "provider":provider,
            "project_id":project_id,
            "version_id":version_id,
            "version":selected_label,
            "installed_files":published_files.len(),
            "reused_dependencies":reused_dependencies,
            "files":publish.iter().map(|(_, destination, _, _)| destination.strip_prefix(&game_dir).unwrap_or(destination).to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "dependencies_included":lock.entries.len().saturating_sub(1)
        }))
    }.await;
    let _ = fs::remove_dir_all(&staging);
    result
}

fn read_valid_fme_lock(game_dir: &Path) -> Result<Option<crate::fme::Lockfile>, String> {
    let lock_path = game_dir.join(crate::fme::LOCK_FILE);
    let lock_meta = match fs::symlink_metadata(&lock_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not inspect existing FME lockfile: {error}")),
    };
    if lock_meta.file_type().is_symlink() || !lock_meta.is_file() || lock_meta.len() > 16 * 1024 * 1024 {
        return Err("existing FME lockfile is not a safe regular file".into());
    }
    let manifest_path = game_dir.join(crate::fme::MANIFEST_FILE);
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|error| format!("FME lockfile exists without a readable manifest: {error}"))?;
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() || manifest_meta.len() > 16 * 1024 * 1024 {
        return Err("existing FME manifest is not a safe regular file".into());
    }
    let manifest_bytes = fs::read(&manifest_path).map_err(|e| format!("could not read FME manifest: {e}"))?;
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .map_err(|_| "existing FME manifest is not valid UTF-8".to_owned())?;
    let manifest = crate::fme::Manifest::parse(manifest_text).map_err(|issues|
        issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; ")
    )?;
    let lock_text = fs::read_to_string(&lock_path).map_err(|e| format!("could not read FME lockfile: {e}"))?;
    let lock = crate::fme::Lockfile::parse(&lock_text).map_err(|issues|
        issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; ")
    )?;
    let mut issues = lock.validate_against(&manifest, &manifest_bytes);
    if issues.is_empty() { issues.extend(lock.verify_files(game_dir)); }
    if !issues.is_empty() {
        return Err(format!("existing FME lockfile cannot be trusted: {}", issues.into_iter()
            .map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; ")));
    }
    Ok(Some(lock))
}

fn read_managed_records(game_dir: &Path) -> Result<Vec<Value>, String> {
    let ferrum_dir = game_dir.join(".ferrum");
    match fs::symlink_metadata(&ferrum_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("could not inspect Ferrum metadata directory: {error}")),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() =>
            return Err("Ferrum metadata directory must be a real directory".into()),
        Ok(_) => {}
    }
    let registry = ferrum_dir.join("native-content");
    match fs::symlink_metadata(&registry) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("could not inspect native content registry: {error}")),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() =>
            return Err("native content registry must be a real directory".into()),
        Ok(_) => {}
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(&registry).map_err(|e| format!("could not read native content registry: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 1024 * 1024 {
            return Err("native content registry contains an unsafe entry".into());
        }
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let record: Value = serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("invalid native content registry record {}: {e}", path.display()))?;
        let provider = record.get("provider").and_then(Value::as_str)
            .ok_or_else(|| "native content registry record is missing provider".to_owned())?;
        if !matches!(provider, "modrinth" | "curseforge" | "direct") {
            return Err("native content registry record has an unsupported provider".into());
        }
        let project_id = record.get("project_id").and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128
                && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
            .ok_or_else(|| "native content registry record has an invalid project ID".to_owned())?;
        let expected_filename = format!("{provider}-{project_id}.json");
        if path.file_name().and_then(|value| value.to_str()) != Some(expected_filename.as_str()) {
            return Err("native content registry filename does not match its provider/project identity".into());
        }
        let version_id = record.get("version_id").and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or_else(|| "native content registry record has an invalid version ID".to_owned())?;
        let file_path = record.get("file_path").and_then(Value::as_str)
            .ok_or_else(|| "native content registry record is missing file_path".to_owned())?;
        validate_mod_destination(file_path)?;
        if record.get("filename").and_then(Value::as_str) != Path::new(file_path).file_name().and_then(|name| name.to_str()) {
            return Err("native content registry filename does not match its managed path".into());
        }
        if records.iter().any(|existing: &Value|
            existing.get("file_path").and_then(Value::as_str) == Some(file_path)) {
            return Err(format!("native content registry contains a duplicate managed path: {file_path}"));
        }
        records.push(record);
        if records.len() > 2000 {
            return Err("native content registry exceeds the 2,000 file safety limit".into());
        }
    }
    Ok(records)
}

pub async fn check_updates(root: &Path, instance_name: &str) -> Result<Value, String> {
    let (_, game_dir, metadata) = instance_context(root, instance_name)?;
    let manifest = target_manifest(&metadata, Vec::new())?;
    if manifest.minecraft.loader == crate::fme::Loader::Vanilla {
        return Ok(json!({"instance":instance_name,"updates":[],"count":0,
            "message":"A mod loader is required before managed mods can be updated."}));
    }
    let records = read_managed_records(&game_dir)?;
    let checked_managed_mods = records.len();
    let curseforge_key = if records.iter().any(|record|
        record.get("provider").and_then(Value::as_str) == Some("curseforge")) {
        Some(crate::auth::curseforge_api_key()?)
    } else {
        None
    };
    let mut updates = Vec::new();
    for record in records {
        let provider = record.get("provider").and_then(Value::as_str).unwrap_or("");
        if provider == "direct" || record.get("pinned").and_then(Value::as_bool) == Some(true) { continue; }
        let project_id = record.get("project_id").and_then(Value::as_str).unwrap_or("");
        let current_version = record.get("version_id").and_then(Value::as_str).unwrap_or("");
        let versions = match provider {
            "modrinth" => crate::fme_resolver::list_modrinth_project_versions(project_id, &manifest, 1).await,
            "curseforge" => {
                let key = curseforge_key.as_deref().ok_or("CurseForge API key is unavailable")?;
                crate::fme_resolver::list_curseforge_project_versions(project_id, &manifest, key, 1).await
            }
            _ => continue,
        }.map_err(|error| format!("{provider} update check failed for {project_id}: {error}"))?;
        let Some(latest) = versions.first() else { continue; };
        let latest_version = latest.get("version_id").and_then(Value::as_str).unwrap_or("");
        if latest_version.is_empty() || latest_version == current_version { continue; }
        updates.push(json!({
            "provider":provider,
            "project_id":project_id,
            "current_version_id":current_version,
            "latest_version_id":latest_version,
            "latest_version_name":latest.get("version_number").and_then(Value::as_str)
                .or_else(|| latest.get("name").and_then(Value::as_str))
                .or_else(|| latest.get("file_name").and_then(Value::as_str))
                .unwrap_or(latest_version),
            "file_path":record.get("file_path"),
            "current_sha256":record.get("sha256")
        }));
    }
    let count = updates.len();
    Ok(json!({"instance":instance_name,"updates":updates,"count":count,
        "checked_managed_mods":checked_managed_mods}))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let meta = fs::symlink_metadata(path).map_err(|e| format!("could not inspect managed mod: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("managed mod must be a regular file, not a symbolic link".into());
    }
    let mut file = fs::File::open(path).map_err(|e| format!("could not open managed mod: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| format!("could not hash managed mod: {e}"))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn verify_registry_file(game_dir: &Path, record: &Value) -> Result<PathBuf, String> {
    let relative = record.get("file_path").and_then(Value::as_str)
        .ok_or_else(|| "native content registry record is missing file_path".to_owned())?;
    validate_mod_destination(relative)?;
    let path = game_dir.join(relative);
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| format!("managed mod {} is missing or inaccessible: {e}", relative))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("managed mod {} is not a regular file", relative));
    }
    if record.get("size").and_then(Value::as_u64) != Some(meta.len()) {
        return Err(format!("managed mod {} was modified outside Ferrum; refusing to replace it", relative));
    }
    let expected = record.get("sha256").and_then(Value::as_str)
        .ok_or_else(|| "native content registry record is missing SHA-256".to_owned())?;
    if !sha256_file(&path)?.eq_ignore_ascii_case(expected) {
        return Err(format!("managed mod {} failed its recorded SHA-256 check", relative));
    }
    Ok(path)
}

fn registry_record_path(game_dir: &Path, provider: &str, project_id: &str) -> Result<PathBuf, String> {
    let registry = registry_directory(game_dir)?;
    if !matches!(provider, "modrinth" | "curseforge" | "direct") {
        return Err("unsupported managed content provider".into());
    }
    if project_id.is_empty() || project_id.len() > 128
        || !project_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return Err("invalid managed content project ID".into());
    }
    Ok(registry.join(format!("{provider}-{project_id}.json")))
}

fn provider_for(entry: &crate::fme::LockEntry) -> &'static str {
    match &entry.provider {
        crate::fme::Provider::Modrinth => "modrinth",
        crate::fme::Provider::CurseForge => "curseforge",
        crate::fme::Provider::Direct => "direct",
    }
}

fn registry_value(entry: &crate::fme::LockEntry) -> Value {
    json!({
        "provider":provider_for(entry),
        "project_id":entry.project_id,
        "version_id":entry.version_id,
        "file_path":entry.path,
        "filename":entry.filename,
        "size":entry.size,
        "sha256":entry.sha256,
        "pinned":false
    })
}

/// Apply one explicitly selected provider version. Existing user files are never
/// overwritten; previously managed files are backed up and restored on failure.
pub async fn apply_update(
    root: &Path,
    instance_name: &str,
    provider: &str,
    project_id: &str,
    version_id: &str,
) -> Result<Value, String> {
    if provider != "modrinth" && provider != "curseforge" {
        return Err("provider must be modrinth or curseforge".into());
    }
    if project_id.is_empty() || project_id.len() > 128
        || !project_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return Err("invalid provider project ID".into());
    }
    if version_id.is_empty() || version_id.len() > 128
        || !version_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
        return Err("invalid provider version ID".into());
    }

    let (instance_path, game_dir, metadata) = instance_context(root, instance_name)?;
    let target = target_manifest(&metadata, Vec::new())?;
    if target.minecraft.loader == crate::fme::Loader::Vanilla {
        return Err("Mods require a Fabric, Quilt, Forge or NeoForge instance.".into());
    }
    let records = read_managed_records(&game_dir)?;
    let old_record = records.iter().find(|record|
        record.get("provider").and_then(Value::as_str) == Some(provider)
            && record.get("project_id").and_then(Value::as_str) == Some(project_id)
    ).cloned().ok_or_else(|| "this project is not installed as Ferrum-managed content".to_owned())?;
    if old_record.get("pinned").and_then(Value::as_bool) == Some(true) {
        return Err("this mod is pinned; unpin it before applying an update".into());
    }
    let _old_file = verify_registry_file(&game_dir, &old_record)?;
    let old_version = old_record.get("version_id").and_then(Value::as_str).unwrap_or("");
    if old_version == version_id {
        return Err("the selected version is already installed".into());
    }

    let (install_path, version_label) = match provider {
        "modrinth" => {
            let versions = crate::fme_resolver::list_modrinth_project_versions(project_id, &target, 100).await
                .map_err(|error| error.to_string())?;
            let selected = versions.iter().find(|item|
                item.get("version_id").and_then(Value::as_str) == Some(version_id)
            ).ok_or_else(|| "selected Modrinth update is not compatible with this Minecraft instance".to_owned())?;
            (
                selected.get("install_path").and_then(Value::as_str).unwrap_or("").to_owned(),
                selected.get("version_number").and_then(Value::as_str).unwrap_or(version_id).to_owned()
            )
        }
        "curseforge" => {
            let key = crate::auth::curseforge_api_key()?;
            let versions = crate::fme_resolver::list_curseforge_project_versions(project_id, &target, &key, 100).await
                .map_err(|error| error.to_string())?;
            let selected = versions.iter().find(|item|
                item.get("version_id").and_then(Value::as_str) == Some(version_id)
            ).ok_or_else(|| "selected CurseForge update is not compatible with this Minecraft instance".to_owned())?;
            (
                selected.get("install_path").and_then(Value::as_str).unwrap_or("").to_owned(),
                selected.get("name").and_then(Value::as_str).unwrap_or(version_id).to_owned()
            )
        }
        _ => unreachable!(),
    };
    validate_mod_destination(&install_path)?;

    let provider_kind = if provider == "modrinth" {
        crate::fme::Provider::Modrinth
    } else {
        crate::fme::Provider::CurseForge
    };
    let mut dependencies = Vec::with_capacity(records.len() + 1);
    for record in &records {
        let record_provider = record.get("provider").and_then(Value::as_str).unwrap_or("");
        let record_project = record.get("project_id").and_then(Value::as_str).unwrap_or("");
        let record_version = record.get("version_id").and_then(Value::as_str).unwrap_or("");
        let record_path = record.get("file_path").and_then(Value::as_str).unwrap_or("");
        if record_provider == "direct" {
            continue;
        }
        let (kind, selected_version, selected_path, pinned) =
            if record_provider == provider && record_project == project_id {
                (provider_kind.clone(), version_id.to_owned(), install_path.clone(), false)
            } else {
                let kind = match record_provider {
                    "modrinth" => crate::fme::Provider::Modrinth,
                    "curseforge" => crate::fme::Provider::CurseForge,
                    _ => return Err(format!("unsupported managed provider: {record_provider}")),
                };
                (kind, record_version.to_owned(), record_path.to_owned(), true)
            };
        dependencies.push(crate::fme::ModDependency {
            enabled: true,
            provider: kind,
            project_id: record_project.to_owned(),
            version_id: selected_version,
            path: selected_path,
            direct_url: None,
            expected_size: None,
            expected_hashes: Default::default(),
            side: crate::fme::ModSide::Both,
            required: true,
            pinned,
        });
    }
    let mut found_target = false;
    for dependency in &dependencies {
        if dependency.provider == provider_kind && dependency.project_id == project_id {
            found_target = true;
            break;
        }
    }
    if !found_target {
        return Err("updated mod was not included in the native dependency plan".into());
    }
    let manifest = target_manifest(&metadata, dependencies)?;
    let api_key = if records.iter().any(|record|
        record.get("provider").and_then(Value::as_str) == Some("curseforge")) || provider == "curseforge" {
        Some(crate::auth::curseforge_api_key()?)
    } else { None };
    let (expanded, resolution) = crate::fme_resolver::resolve_manifest_with_dependencies_and_key(
        &manifest, api_key.as_deref()
    ).await.map_err(|error| error.to_string())?;
    let manifest_bytes = toml::to_string_pretty(&expanded)
        .map_err(|error| format!("could not serialize updated mod manifest: {error}"))?;
    let nonce = INSTALL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = instance_path.join(format!(".ferrum-content-update-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging).map_err(|error| format!("could not create mod update staging directory: {error}"))?;
    let result = async {
        let next_lock = crate::fme_resolver::download_and_lock_reusing(
            &expanded, manifest_bytes.as_bytes(), &resolution, &staging, &game_dir
        ).await.map_err(|error| error.to_string())?;
        let registry = registry_directory(&game_dir)?;
        let backup_root = staging.join(".previous");
        fs::create_dir(&backup_root).map_err(|error| error.to_string())?;

        let existing_by_identity: HashMap<String, Value> = records.iter().map(|record| {
            let identity = format!("{}:{}", record["provider"].as_str().unwrap_or(""), record["project_id"].as_str().unwrap_or(""));
            (identity, record.clone())
        }).collect();
        let mut next_files = Vec::<(PathBuf, PathBuf, Option<PathBuf>)>::new();
        let mut next_records = Vec::<(PathBuf, PathBuf)>::new();
        let mut reused = HashSet::<String>::new();

        for entry in &next_lock.entries {
            let destination_relative = PathBuf::from(&entry.path);
            if destination_relative.is_absolute()
                || destination_relative.components().any(|part| !matches!(part, Component::Normal(_)))
                || entry.path.contains('\\') {
                return Err(format!("unsafe update destination: {}", entry.path));
            }
            validate_mod_destination(&entry.path)?;
            let identity = format!("{}:{}", provider_for(entry), entry.project_id);
            if let Some(existing) = existing_by_identity.get(&identity) {
                let existing_version = existing.get("version_id").and_then(Value::as_str).unwrap_or("");
                if existing_version == entry.version_id
                    && existing.get("file_path").and_then(Value::as_str) == Some(entry.path.as_str()) {
                    let current_path = verify_registry_file(&game_dir, existing)?;
                    reused.insert(identity);
                    let _ = current_path;
                    continue;
                }
                if identity != format!("{provider}:{project_id}") {
                    return Err(format!("required dependency {} needs a different version from the one already installed; update that dependency explicitly first", entry.project_id));
                }
            }

            let source = staging.join(&destination_relative);
            let source_meta = fs::symlink_metadata(&source)
                .map_err(|error| format!("staged mod {} is missing: {error}", entry.path))?;
            if source_meta.file_type().is_symlink() || !source_meta.is_file() || source_meta.len() != entry.size {
                return Err(format!("staged mod {} failed file validation", entry.path));
            }
            if sha256_file(&source)?.eq_ignore_ascii_case(&entry.sha256) == false {
                return Err(format!("staged mod {} failed SHA-256 validation", entry.path));
            }
            let destination = game_dir.join(&destination_relative);
            let backup = match fs::symlink_metadata(&destination) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(format!("update destination {} is not a regular file", entry.path));
                    }
                    let is_old_target = entry.project_id == project_id
                        && provider_for(entry) == provider
                        && old_record.get("file_path").and_then(Value::as_str) == Some(entry.path.as_str());
                    if !is_old_target {
                        return Err(format!("refusing to overwrite unmanaged or separately managed file {}", entry.path));
                    }
                    let backup = backup_root.join(&destination_relative);
                    if let Some(parent) = backup.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                    Some(backup)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(format!("could not inspect update destination {}: {error}", entry.path)),
            };
            next_files.push((source, destination, backup));
        }

        // The target's old filename may no longer appear in the new version.
        let old_relative = old_record.get("file_path").and_then(Value::as_str)
            .ok_or_else(|| "old managed mod record is missing file_path".to_owned())?;
        if !next_lock.entries.iter().any(|entry| entry.path == old_relative) {
            let obsolete = game_dir.join(old_relative);
            let obsolete_backup = backup_root.join(old_relative);
            if let Some(parent) = obsolete_backup.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            next_files.push((PathBuf::new(), obsolete, Some(obsolete_backup)));
        }

        // Pre-compute all registry records and detect project-ID conflicts before publishing.
        for entry in &next_lock.entries {
            let identity = format!("{}:{}", provider_for(entry), entry.project_id);
            if reused.contains(&identity) { continue; }
            let registry_path = registry.join(format!("{}-{}.json", provider_for(entry), entry.project_id));
            let record_temp = staging.join(format!(".registry-{}-{}.tmp", provider_for(entry), entry.project_id));
            let bytes = serde_json::to_vec_pretty(&registry_value(entry)).map_err(|e| e.to_string())?;
            fs::write(&record_temp, bytes).map_err(|e| format!("could not stage content registry record: {e}"))?;
            next_records.push((record_temp, registry_path));
        }

        let mut backed_up = Vec::<(PathBuf, PathBuf)>::new();
        let mut published_files = Vec::<PathBuf>::new();
        let mut published_registry = Vec::<PathBuf>::new();
        let operation = (|| -> Result<(), String> {
            for (source, destination, backup) in &next_files {
                if let Some(backup) = backup {
                    if fs::symlink_metadata(destination).is_ok() {
                        fs::rename(destination, backup)
                            .map_err(|e| format!("could not back up managed mod {}: {e}", destination.display()))?;
                        backed_up.push((backup.clone(), destination.clone()));
                    }
                }
                if source.as_os_str().is_empty() { continue; }
                if let Some(parent) = destination.parent() {
                    ensure_real_directory(parent, "mods directory")?;
                }
                fs::rename(source, destination)
                    .map_err(|e| format!("could not publish updated mod {}: {e}", destination.display()))?;
                published_files.push(destination.clone());
            }
            let target_record_path = registry_record_path(&game_dir, provider, project_id)?;
            if fs::symlink_metadata(&target_record_path).is_ok() {
                let backup = backup_root.join("registry").join(target_record_path.file_name().unwrap_or_default());
                if let Some(parent) = backup.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                fs::rename(&target_record_path, &backup)
                    .map_err(|e| format!("could not back up previous managed mod record: {e}"))?;
                backed_up.push((backup, target_record_path));
            }
            for (source, destination) in &next_records {
                if fs::symlink_metadata(destination).is_ok() {
                    return Err(format!("managed dependency record already exists: {}", destination.display()));
                }
                fs::hard_link(source, destination)
                    .map_err(|e| format!("could not publish managed mod record: {e}"))?;
                published_registry.push(destination.clone());
            }
            Ok(())
        })();

        if let Err(error) = operation {
            for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
            for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
            for (backup, original) in backed_up.iter().rev() {
                if let Some(parent) = original.parent() { let _ = fs::create_dir_all(parent); }
                let _ = fs::rename(backup, original);
            }
            return Err(error);
        }
        Ok::<Value, String>(json!({
            "updated":true,
            "instance":instance_name,
            "provider":provider,
            "project_id":project_id,
            "previous_version_id":old_version,
            "version_id":version_id,
            "version":version_label,
            "updated_files":next_files.iter().filter(|(source,_,_)| !source.as_os_str().is_empty()).count(),
            "verified_file_count":next_lock.entries.len(),
            "dependencies_reused":reused.len()
        }))
    }.await;
    let _ = fs::remove_dir_all(&staging);
    result
}

pub fn set_pinned(
    root: &Path,
    instance_name: &str,
    provider: &str,
    project_id: &str,
    pinned: bool,
) -> Result<Value, String> {
    if provider != "modrinth" && provider != "curseforge" {
        return Err("only Modrinth and CurseForge managed mods support update pins".into());
    }
    let (_, game_dir, _) = instance_context(root, instance_name)?;
    let records = read_managed_records(&game_dir)?;
    let record = records.iter().find(|record|
        record.get("provider").and_then(Value::as_str) == Some(provider)
            && record.get("project_id").and_then(Value::as_str) == Some(project_id)
    ).cloned().ok_or_else(|| "this project is not installed as Ferrum-managed content".to_owned())?;
    let _ = verify_registry_file(&game_dir, &record)?;
    let current = record.get("pinned").and_then(Value::as_bool).unwrap_or(false);
    if current == pinned {
        return Ok(json!({"updated":false,"pinned":pinned,"project_id":project_id}));
    }
    let path = registry_record_path(&game_dir, provider, project_id)?;
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("could not inspect managed mod record: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("managed mod record must be a regular file".into());
    }
    let mut updated = record;
    updated["pinned"] = json!(pinned);
    let bytes = serde_json::to_vec_pretty(&updated)
        .map_err(|e| format!("could not serialize managed mod record: {e}"))?;
    let nonce = INSTALL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_file_name(format!(".native-pin-{}-{nonce}.tmp", std::process::id()));
    let backup = path.with_file_name(format!(".native-pin-{}-{nonce}.bak", std::process::id()));
    fs::write(&temporary, bytes).map_err(|e| format!("could not write temporary pin record: {e}"))?;
    if let Err(error) = fs::rename(&path, &backup) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not back up native mod record: {error}"));
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::rename(&backup, &path);
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not publish mod pin state: {error}"));
    }
    fs::remove_file(&backup).map_err(|e| format!("pin updated but backup cleanup failed: {e}"))?;
    Ok(json!({"updated":true,"pinned":pinned,"project_id":project_id}))
}

fn update_managed_path(game_dir: &Path, old_path: &str, new_path: Option<&str>) -> Result<(), String> {
    let ferrum_dir = game_dir.join(".ferrum");
    match fs::symlink_metadata(&ferrum_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err("Ferrum metadata directory must be a real directory".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("could not inspect Ferrum metadata directory: {error}")),
    }
    let registry = ferrum_dir.join("native-content");
    match fs::symlink_metadata(&registry) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err("native content registry must be a real directory".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("could not inspect native content registry: {error}")),
    }
    let entries = fs::read_dir(&registry)
        .map_err(|error| format!("could not inspect native content registry: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_file() || path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let bytes = fs::read(&path).map_err(|e| e.to_string())?;
        let mut value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid native content registry record: {e}"))?;
        if value.get("file_path").and_then(Value::as_str) != Some(old_path) { continue; }
        if let Some(new_path) = new_path {
            value["file_path"] = json!(new_path);
            let temp = path.with_extension("json.tmp");
            fs::write(&temp, serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            fs::rename(&temp, &path).map_err(|e| format!("could not update native content registry: {e}"))?;
        } else {
            fs::remove_file(&path).map_err(|e| format!("could not remove native content registry entry: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_paths_are_confined_to_selected_directory() {
        let root = Path::new("/tmp/minecraft-game");
        assert!(safe_content_path(root, "mods", "mods/sodium.jar").is_ok());
        assert!(safe_content_path(root, "mods", "resourcepacks/pack.zip").is_err());
        assert!(safe_content_path(root, "mods", "mods/../outside.jar").is_err());
        assert!(safe_content_path(root, "mods", "mods/nested/evil.jar").is_err());
        assert!(safe_content_path(root, "mods", "mods\\evil.jar").is_err());
        assert!(safe_content_path(root, "unknown", "unknown/a.jar").is_err());
    }

    #[test]
    fn native_manifest_uses_instance_loader_and_target() {
        let metadata = json!({"mc_version":"1.20.1","loader":"fabric","loader_version":"0.15.11"});
        let manifest = target_manifest(&metadata, Vec::new()).unwrap();
        assert_eq!(manifest.minecraft.version, "1.20.1");
        assert_eq!(manifest.minecraft.loader, crate::fme::Loader::Fabric);
        assert_eq!(manifest.minecraft.loader_version.as_deref(), Some("0.15.11"));
    }

    #[test]
    fn mod_destinations_require_a_single_jar_under_mods() {
        assert!(validate_mod_destination("mods/sodium.jar").is_ok());
        assert!(validate_mod_destination("mods/nested/sodium.jar").is_err());
        assert!(validate_mod_destination("../mods/sodium.jar").is_err());
        assert!(validate_mod_destination("resourcepacks/pack.zip").is_err());
        assert!(validate_mod_destination("mods/not-a-mod.zip").is_err());
    }

    #[test]
    fn disabled_file_names_keep_the_original_extension() {
        let name = "sodium.jar.disabled";
        let logical_name = name.strip_suffix(".disabled").unwrap();
        assert_eq!(logical_name, "sodium.jar");
        assert!(logical_name.ends_with(".jar"));
    }
}
