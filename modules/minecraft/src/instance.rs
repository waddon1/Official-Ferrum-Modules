//! Native Minecraft instance registry and filesystem operations.
//!
//! This module deliberately has no dependency on an external runtime. Instances
//! are ordinary directories containing Ferrum's instance.json metadata and a
//! .minecraft game directory.

use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn valid_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 80
        || trimmed == "."
        || trimmed == ".."
        || trimmed.starts_with('.')
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'(' | b')'))
    {
        return Err("Instance name must use 1-80 letters, numbers, spaces, dots, parentheses, hyphens or underscores".into());
    }
    Ok(())
}

fn instance_path(root: &Path, name: &str) -> Result<PathBuf, String> {
    valid_name(name)?;
    let base = crate::instances_directory(root)?;
    let path = base.join(name);
    if !path.starts_with(&base) {
        return Err("Instance path escapes the configured instance directory".into());
    }
    Ok(path)
}

fn safe_relative_game_directory(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('/')
        && !value.contains('\\\\')
        && !value.contains(':')
        && value.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

fn read_metadata(path: &Path) -> Result<Value, String> {
    let meta_path = path.join("instance.json");
    let meta = fs::symlink_metadata(&meta_path)
        .map_err(|e| format!("could not inspect instance metadata: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 1024 * 1024 {
        return Err("Instance metadata must be a regular file no larger than 1 MiB".into());
    }
    let value: Value = serde_json::from_slice(
        &fs::read(&meta_path).map_err(|e| format!("could not read instance metadata: {e}"))?
    ).map_err(|e| format!("instance metadata is invalid: {e}"))?;
    if !value.is_object() {
        return Err("Instance metadata must be a JSON object".into());
    }
    Ok(value)
}

fn ensure_instance_dir(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("could not inspect instance directory: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("Instance path must be a real directory, not a symbolic link".into());
    }
    Ok(())
}

pub fn list(root: &Path) -> Result<Value, String> {
    let base = crate::instances_directory(root)?;
    let mut instances = Vec::new();
    for entry in fs::read_dir(&base).map_err(|e| format!("could not list instances: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_dir() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if let Ok(mut metadata) = read_metadata(&path) {
            if let Some(object) = metadata.as_object_mut() {
                object.insert("directory_name".into(), json!(entry.file_name().to_string_lossy()));
                instances.push(metadata);
            }
        }
    }
    instances.sort_by(|a, b| {
        a.get("name").and_then(Value::as_str).unwrap_or("")
            .to_lowercase().cmp(&b.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase())
    });
    let count = instances.len();
    Ok(json!({"instances": instances, "count": count}))
}

pub fn inspect(root: &Path, name: &str) -> Result<Value, String> {
    let path = instance_path(root, name)?;
    ensure_instance_dir(&path)?;
    let mut metadata = read_metadata(&path)?;
    if let Some(object) = metadata.as_object_mut() {
        object.insert("directory_name".into(), json!(name));
        object.insert("instance_path".into(), json!(path.to_string_lossy()));
        let game_dir = object.get("game_directory").and_then(Value::as_str).unwrap_or(".minecraft");
        let relative = Path::new(game_dir);
        if !safe_relative_game_directory(game_dir) {
            return Err("Instance metadata contains an unsafe game directory path".into());
        }
        let game_path = path.join(relative);
        object.insert("game_directory_exists".into(), json!(game_path.is_dir()));
    }
    Ok(metadata)
}

pub fn rename(root: &Path, old_name: &str, new_name: &str) -> Result<Value, String> {
    let old_path = instance_path(root, old_name)?;
    let new_path = instance_path(root, new_name)?;
    ensure_instance_dir(&old_path)?;
    if new_path.exists() {
        return Err("An instance with the new name already exists".into());
    }
    let mut metadata = read_metadata(&old_path)?;
    metadata["name"] = json!(new_name);
    let tmp = old_path.join(".instance.json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?)
        .map_err(|e| format!("could not stage renamed instance metadata: {e}"))?;
    fs::rename(&tmp, old_path.join("instance.json"))
        .map_err(|e| format!("could not update instance metadata: {e}"))?;
    fs::rename(&old_path, &new_path).map_err(|e| format!("could not rename instance directory: {e}"))?;
    Ok(json!({"renamed":true,"old_name":old_name,"name":new_name}))
}

fn copy_tree(source: &Path, destination: &Path, shared_cache: &Path) -> Result<(), String> {
    fs::create_dir(destination).map_err(|e| format!("could not create duplicate directory: {e}"))?;
    for entry in fs::read_dir(source).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&from).map_err(|e| format!("could not inspect instance cache link: {e}"))?;
            if !target.is_absolute() {
                return Err(format!("Cannot duplicate an instance with a relative symbolic link: {}", from.display()));
            }
            let canonical_target = target.canonicalize().map_err(|e| format!("instance symbolic link target is unavailable: {e}"))?;
            if !canonical_target.starts_with(shared_cache) {
                return Err(format!("Cannot duplicate an instance containing a symbolic link outside Ferrum's shared cache: {}", from.display()));
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &to).map_err(|e| format!("could not recreate shared cache link: {e}"))?;
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(&target, &to).map_err(|e| format!("could not recreate shared cache link: {e}"))?;
        } else if meta.is_dir() {
            copy_tree(&from, &to, shared_cache)?;
        } else if meta.is_file() {
            fs::copy(&from, &to).map_err(|e| format!("could not copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

pub fn duplicate(root: &Path, source_name: &str, new_name: &str) -> Result<Value, String> {
    let source = instance_path(root, source_name)?;
    let destination = instance_path(root, new_name)?;
    ensure_instance_dir(&source)?;
    if destination.exists() {
        return Err("An instance with the duplicate name already exists".into());
    }
    let mut metadata = read_metadata(&source)?;
    let shared_cache = root.join("cache").canonicalize()
        .map_err(|e| format!("could not resolve Ferrum's shared cache directory: {e}"))?;
    let staging = destination.with_file_name(format!(".duplicate-{}-{}", std::process::id(), new_name));
    if staging.exists() {
        return Err("A previous duplicate staging directory already exists; remove it before retrying".into());
    }
    let result = (|| {
        copy_tree(&source, &staging, &shared_cache)?;
        metadata["name"] = json!(new_name);
        fs::write(staging.join("instance.json"), serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?)
            .map_err(|e| format!("could not write duplicate metadata: {e}"))?;
        fs::rename(&staging, &destination).map_err(|e| format!("could not publish duplicate instance: {e}"))?;
        Ok::<(), String>(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result?;
    Ok(json!({"duplicated":true,"source":source_name,"name":new_name}))
}

pub fn delete(root: &Path, name: &str) -> Result<Value, String> {
    let path = instance_path(root, name)?;
    ensure_instance_dir(&path)?;
    // Do not follow symlinks; remove_dir_all removes the link itself if one is
    // encountered below the instance root on supported Rust platforms.
    fs::remove_dir_all(&path).map_err(|e| format!("could not delete instance: {e}"))?;
    Ok(json!({"deleted":true,"name":name}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_instance_names() {
        for name in ["", "../escape", "/tmp/x", ".hidden", "a/b", "a\\b"] {
            assert!(valid_name(name).is_err(), "accepted {name:?}");
        }
        assert!(valid_name("My Modpack (1.20)").is_ok());
    }

    #[test]
    fn validates_game_directory_paths() {
        for path in ["", ".", "../outside", "a/../../outside", "/tmp/game", "a/./b"] {
            assert!(!safe_relative_game_directory(path), "accepted unsafe path {path:?}");
        }
        for path in [".minecraft", "game", "instances/pack/.minecraft"] {
            assert!(safe_relative_game_directory(path), "rejected safe path {path:?}");
        }
    }
}
