//! Native per-instance Minecraft content inventory and file operations.
//! All paths are constrained to one managed content directory and symlinks are rejected.

use serde_json::{json, Value};
use std::{
    collections::HashSet,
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
    let managed = managed_paths(&game_dir);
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
            "managed": managed.contains(&relative)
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
    if project_id.is_empty() || project_id.len() > 128
        || !project_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) {
        return Err("invalid provider project ID".into());
    }
    if version_id.is_empty() || version_id.len() > 128
        || !version_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')) {
        return Err("invalid provider version ID".into());
    }
    let (instance_path, game_dir, metadata) = instance_context(root, instance_name)?;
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
        let lock = crate::fme_resolver::download_and_lock(
            &expanded_manifest, manifest_bytes.as_bytes(), &resolution, &staging
        ).await.map_err(|error| error.to_string())?;
        let mods_dir = game_dir.join("mods");
        ensure_real_directory(&mods_dir, "mods directory")?;
        let registry = registry_directory(&game_dir)?;

        let mut publish = Vec::new();
        for entry in &lock.entries {
            let (_, filename) = validate_mod_destination(&entry.path)?;
            let source = staging.join(&entry.path);
            let source_meta = fs::symlink_metadata(&source)
                .map_err(|error| format!("staged mod is missing: {error}"))?;
            if source_meta.file_type().is_symlink() || !source_meta.is_file() || source_meta.len() != entry.size {
                return Err(format!("staged mod failed final file validation: {}", entry.path));
            }
            let destination = game_dir.join(&entry.path);
            match fs::symlink_metadata(&destination) {
                Ok(_) => return Err(format!("refusing to overwrite existing file: {}", entry.path)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not inspect mod destination: {error}")),
            }
            let provider_name = match &entry.provider {
                crate::fme::Provider::Modrinth => "modrinth",
                crate::fme::Provider::CurseForge => "curseforge",
                crate::fme::Provider::Direct => "direct",
            };
            let registry_name = format!("{provider_name}-{}.json", entry.project_id);
            let registry_path = registry.join(&registry_name);
            match fs::symlink_metadata(&registry_path) {
                Ok(_) => return Err(format!("project {} is already tracked as installed content", entry.project_id)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not inspect content registry: {error}")),
            }
            publish.push((source, destination, registry_path, json!({
                "provider":provider_name,
                "project_id":entry.project_id,
                "version_id":entry.version_id,
                "file_path":entry.path,
                "filename":filename,
                "size":entry.size,
                "sha256":entry.sha256,
                "pinned":false
            })));
        }

        let mut published_files = Vec::new();
        let mut published_registry = Vec::new();
        for (source, destination, registry_path, record) in publish {
            if let Err(error) = fs::hard_link(&source, &destination) {
                for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
                for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
                return Err(format!("could not publish mod file without overwriting existing content: {error}"));
            }
            published_files.push(destination);
            let record_temp = staging.join(format!("{}.registry.tmp", published_registry.len()));
            let record_bytes = serde_json::to_vec_pretty(&record)
                .map_err(|error| format!("could not serialize content registry record: {error}"))?;
            if let Err(error) = fs::write(&record_temp, record_bytes) {
                for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
                for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
                return Err(format!("could not stage native content registry record: {error}"));
            }
            if let Err(error) = fs::hard_link(&record_temp, &registry_path) {
                for path in published_registry.iter().rev() { let _ = fs::remove_file(path); }
                for path in published_files.iter().rev() { let _ = fs::remove_file(path); }
                return Err(format!("could not publish native content registry record: {error}"));
            }
            let _ = fs::remove_file(record_temp);
            published_registry.push(registry_path);
        }

        Ok::<Value, String>(json!({
            "installed":true,
            "instance":instance_name,
            "provider":provider,
            "project_id":project_id,
            "version_id":version_id,
            "version":selected_label,
            "installed_files":lock.entries.len(),
            "files":lock.entries.iter().map(|entry| entry.path.clone()).collect::<Vec<_>>(),
            "dependencies_included":lock.entries.len().saturating_sub(1)
        }))
    }.await;
    let _ = fs::remove_dir_all(&staging);
    result
}

fn managed_paths(game_dir: &Path) -> HashSet<String> {
    let ferrum_dir = game_dir.join(".ferrum");
    let Ok(ferrum_meta) = fs::symlink_metadata(&ferrum_dir) else { return HashSet::new(); };
    if ferrum_meta.file_type().is_symlink() || !ferrum_meta.is_dir() { return HashSet::new(); }
    let registry = ferrum_dir.join("native-content");
    let Ok(metadata) = fs::symlink_metadata(&registry) else { return HashSet::new(); };
    if metadata.file_type().is_symlink() || !metadata.is_dir() { return HashSet::new(); }
    let Ok(entries) = fs::read_dir(registry) else { return HashSet::new(); };
    entries.filter_map(Result::ok).filter_map(|entry| {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() || path.extension()?.to_str()? != "json" {
            return None;
        }
        let value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        value.get("file_path")?.as_str().map(str::to_owned)
    }).collect()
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
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or_else(|| "native content registry record has an invalid project ID".to_owned())?;
        let version_id = record.get("version_id").and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or_else(|| "native content registry record has an invalid version ID".to_owned())?;
        let file_path = record.get("file_path").and_then(Value::as_str)
            .ok_or_else(|| "native content registry record is missing file_path".to_owned())?;
        validate_mod_destination(file_path)?;
        if record.get("filename").and_then(Value::as_str) != Path::new(file_path).file_name().and_then(|name| name.to_str()) {
            return Err("native content registry filename does not match its managed path".into());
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
        if provider == "direct" { continue; }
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
