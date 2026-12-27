//! Native Minecraft instance registry and filesystem operations.
//!
//! This module deliberately has no dependency on an external runtime. Instances
//! are ordinary directories containing Ferrum's instance.json metadata and a
//! .minecraft game directory.

use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static SETTINGS_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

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
        && !value.contains('\\')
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


fn default_memory_mb(root: &Path) -> u32 {
    let path = root.join("modules/io.github.waddon1.minecraft/preferences.json");
    fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.get("memory_gb").and_then(Value::as_u64))
        .unwrap_or(4).clamp(1, 32) as u32 * 1024
}

fn read_launch_settings(metadata: &Value, root: &Path) -> Value {
    let launch = metadata.get("launch").and_then(Value::as_object);
    let memory_mb = launch.and_then(|value| value.get("memory_mb")).and_then(Value::as_u64)
        .filter(|value| (512..=32768).contains(value)).unwrap_or(default_memory_mb(root) as u64);
    let min_memory_mb = launch.and_then(|value| value.get("min_memory_mb")).and_then(Value::as_u64)
        .filter(|value| (512..=memory_mb).contains(value)).unwrap_or(512);
    json!({
        "memory_mb": memory_mb,
        "min_memory_mb": min_memory_mb,
        "java_path": launch.and_then(|value| value.get("java_path")).and_then(Value::as_str).unwrap_or(""),
        "jvm_args": launch.and_then(|value| value.get("jvm_args")).and_then(Value::as_str).unwrap_or(""),
        "game_args": launch.and_then(|value| value.get("game_args")).and_then(Value::as_str).unwrap_or("")
    })
}

fn parse_optional_mb(params: &Value, key: &str) -> Result<Option<u32>, String> {
    let Some(value) = params.get(key) else { return Ok(None); };
    let parsed = match value {
        Value::Null => return Ok(None),
        Value::Number(number) => number.as_u64().and_then(|value| u32::try_from(value).ok()),
        Value::String(text) if text.trim().is_empty() => return Ok(None),
        Value::String(text) => text.trim().parse::<u32>().ok(),
        _ => None,
    }.ok_or_else(|| format!("{key} must be a whole number of megabytes"))?;
    if !(512..=32768).contains(&parsed) {
        return Err(format!("{key} must be between 512 and 32768 MB"));
    }
    Ok(Some(parsed))
}

fn validate_custom_java(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() { return Ok(String::new()); }
    if value.len() > 4096 || value.chars().any(char::is_control) {
        return Err("Java executable path is too long or contains control characters".into());
    }
    let requested = PathBuf::from(value);
    let path = requested.canonicalize()
        .map_err(|error| format!("configured Java executable is unavailable: {error}"))?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("could not inspect configured Java executable: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Java override must resolve to a regular executable file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err("configured Java file is not executable".into());
        }
    }
    #[cfg(windows)]
    {
        if !path.extension().and_then(|value| value.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")) {
            return Err("configured Java executable must be a .exe file".into());
        }
    }
    Ok(path.to_string_lossy().into_owned())
}

fn validate_custom_arguments(params: &Value, key: &str) -> Result<Option<String>, String> {
    let Some(value) = params.get(key) else { return Ok(None); };
    let text = match value {
        Value::Null => return Ok(Some(String::new())),
        Value::String(text) => text,
        _ => return Err(format!("{key} must be a string")),
    };
    if text.len() > 8192 || text.chars().any(char::is_control) {
        return Err(format!("{key} must be at most 8192 characters without control characters"));
    }
    let mut quote = None;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped { escaped = false; continue; }
        if ch == '\\' && quote != Some('\'') { escaped = true; continue; }
        if let Some(active) = quote {
            if ch == active { quote = None; }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        }
    }
    if quote.is_some() {
        return Err(format!("{key} contains an unterminated quote"));
    }
    Ok(Some(text.to_owned()))
}

fn write_metadata_atomic(path: &Path, metadata: &Value) -> Result<(), String> {
    let destination = path.join("instance.json");
    let nonce = SETTINGS_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = path.join(format!(".instance-settings-{}-{nonce}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(metadata)
        .map_err(|error| format!("could not serialize instance settings: {error}"))?;
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("could not create temporary instance settings: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write temporary instance settings: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, &destination) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not atomically publish instance settings: {error}"));
    }
    Ok(())
}

/// Return validated per-instance memory and Java launch settings.
pub fn settings(root: &Path, name: &str) -> Result<Value, String> {
    let path = instance_path(root, name)?;
    ensure_instance_dir(&path)?;
    let metadata = read_metadata(&path)?;
    let mut settings = read_launch_settings(&metadata, root);
    settings["instance_name"] = json!(name);
    settings["directory_name"] = json!(name);
    Ok(settings)
}

/// Update only the explicitly supplied launch settings on one native instance.
pub fn update_settings(root: &Path, name: &str, params: &Value) -> Result<Value, String> {
    let path = instance_path(root, name)?;
    ensure_instance_dir(&path)?;
    let mut metadata = read_metadata(&path)?;
    let mut launch = metadata.get("launch").and_then(Value::as_object)
        .cloned().unwrap_or_default();

    let max_memory = parse_optional_mb(params, "memory_mb")?;
    let min_memory = parse_optional_mb(params, "min_memory_mb")?;
    let existing_max = launch.get("memory_mb").and_then(Value::as_u64)
        .filter(|value| (512..=32768).contains(value))
        .unwrap_or(default_memory_mb(root) as u64) as u32;
    let next_max = max_memory.unwrap_or(existing_max);
    let existing_min = launch.get("min_memory_mb").and_then(Value::as_u64)
        .filter(|value| (512..=32768).contains(value)).unwrap_or(512) as u32;
    let next_min = min_memory.unwrap_or(existing_min);
    if next_min > next_max {
        return Err("minimum memory must not exceed maximum memory".into());
    }
    if params.get("memory_mb").is_some() { launch.insert("memory_mb".into(), json!(next_max)); }
    if params.get("min_memory_mb").is_some() { launch.insert("min_memory_mb".into(), json!(next_min)); }

    if let Some(value) = params.get("java_path") {
        let path = value.as_str().ok_or("java_path must be a string")?;
        let validated = validate_custom_java(path)?;
        launch.insert("java_path".into(), json!(validated));
    }
    for key in ["jvm_args", "game_args"] {
        if let Some(value) = validate_custom_arguments(params, key)? {
            launch.insert(key.into(), json!(value));
        }
    }
    metadata["launch"] = Value::Object(launch);
    write_metadata_atomic(&path, &metadata)?;
    let mut result = read_launch_settings(&metadata, root);
    result["updated"] = json!(true);
    result["instance_name"] = json!(name);
    Ok(result)
}

#[cfg(test)]
mod launch_settings_tests {
    use super::*;

    #[test]
    fn validates_per_instance_memory_ranges() {
        let params = json!({"memory_mb":"8192","min_memory_mb":"1024"});
        assert_eq!(parse_optional_mb(&params, "memory_mb").unwrap(), Some(8192));
        assert_eq!(parse_optional_mb(&params, "min_memory_mb").unwrap(), Some(1024));
        assert!(parse_optional_mb(&json!({"memory_mb":"128"}), "memory_mb").is_err());
        assert!(parse_optional_mb(&json!({"memory_mb":"many"}), "memory_mb").is_err());
    }

    #[test]
    fn instance_launch_settings_persist_and_invalid_memory_does_not_overwrite() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir()
            .join(format!("ferrum-instance-settings-{}-{nonce}", std::process::id()));
        let instance_dir = root.join("minecraft-native-instances").join("Pack");
        fs::create_dir_all(instance_dir.join(".minecraft")).unwrap();
        fs::write(instance_dir.join("instance.json"), br#"{"name":"Pack","game_directory":".minecraft"}"#).unwrap();

        let params = json!({
            "memory_mb":"8192",
            "min_memory_mb":"1024",
            "java_path":std::env::current_exe().unwrap().to_string_lossy(),
            "jvm_args":"-Dexample=true",
            "game_args":"--demo"
        });
        let saved = update_settings(&root, "Pack", &params).unwrap();
        assert_eq!(saved["memory_mb"], 8192);
        assert_eq!(saved["min_memory_mb"], 1024);
        assert_eq!(saved["jvm_args"], "-Dexample=true");
        assert_eq!(saved["game_args"], "--demo");
        assert!(Path::new(saved["java_path"].as_str().unwrap()).is_absolute());

        let invalid = update_settings(&root, "Pack", &json!({"memory_mb":"512"}));
        assert!(invalid.is_err(), "maximum memory below saved minimum must be rejected");
        let loaded = settings(&root, "Pack").unwrap();
        assert_eq!(loaded["memory_mb"], 8192);
        assert_eq!(loaded["min_memory_mb"], 1024);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_invalid_custom_argument_strings() {
        let game_args = format!("--gameDir {}{}{}", '"', "/tmp/My Game", '"');
        assert!(validate_custom_arguments(&json!({"jvm_args":"-Ddemo=true"}), "jvm_args").is_ok());
        assert!(validate_custom_arguments(&json!({"game_args":game_args}), "game_args").is_ok());
        let unterminated = String::from('"') + "unterminated";
        assert!(validate_custom_arguments(&json!({"jvm_args":unterminated}), "jvm_args").is_err());
        let control_character = String::from("bad") + "\n" + "arg";
        assert!(validate_custom_arguments(&json!({"game_args":control_character}), "game_args").is_err());
    }
}

pub fn rename(root: &Path, old_name: &str, new_name: &str) -> Result<Value, String> {
    crate::launch::ensure_stopped(root, old_name)?;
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
    crate::launch::ensure_stopped(root, source_name)?;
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
    crate::launch::ensure_stopped(root, name)?;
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
