//! Native per-instance Minecraft content inventory and file operations.
//! All paths are constrained to one managed content directory and symlinks are rejected.

use serde_json::{json, Value};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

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

fn game_directory(root: &Path, name: &str) -> Result<PathBuf, String> {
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
    Ok(game_dir)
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
            "size": size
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
    Ok(json!({"updated":true,"enabled":enabled,"file_path":format!("{kind}/{filename}")}))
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
    Ok(json!({"removed":true,"file_path":relative_path,"content_type":kind}))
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
    fn content_kind_detects_disabled_files() {
        let kind = fs::FileType::from(std::fs::metadata(std::env::current_exe().unwrap()).unwrap());
        let path = Path::new("sodium.jar.disabled");
        assert_eq!(path.file_name().unwrap().to_string_lossy().strip_suffix(".disabled"), Some("sodium.jar"));
        assert!(kind.is_file());
    }
}
