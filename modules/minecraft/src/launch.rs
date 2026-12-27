//! Native Minecraft launcher and process lifecycle.
//! This module launches Ferrum-owned instances directly through the native Rust process manager.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    process::{Command as StdCommand, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::process::{Child, Command};

static RUNNING: OnceLock<Mutex<HashMap<String, Child>>> = OnceLock::new();
const MAX_VERSION_JSON: u64 = 8 * 1024 * 1024;
const MAX_PROCESS_REGISTRY_BYTES: u64 = 1024 * 1024;
static PROCESS_REGISTRY_COUNTER: OnceLock<Mutex<u64>> = OnceLock::new();

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProcessRecord {
    instance: String,
    pid: u32,
    executable: String,
    game_directory: String,
    process_start_token: u64,
    launched_at_unix: u64,
}

fn children() -> &'static Mutex<HashMap<String, Child>> {
    RUNNING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_process_registry_nonce() -> u64 {
    let counter = PROCESS_REGISTRY_COUNTER.get_or_init(|| Mutex::new(0));
    let Ok(mut value) = counter.lock() else { return 0; };
    *value = value.wrapping_add(1);
    *value
}

fn ensure_real_directory(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            Err(format!("process registry path {} must be a real directory", path.display())),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound =>
            fs::create_dir(path).map_err(|error| format!("could not create {}: {error}", path.display())),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

fn process_registry_path(root: &Path) -> Result<PathBuf, String> {
    ensure_real_directory(root)?;
    let modules = root.join("modules");
    ensure_real_directory(&modules)?;
    let module_data = modules.join(crate::ID);
    ensure_real_directory(&module_data)?;
    Ok(module_data.join("running-processes.json"))
}

fn read_process_records(root: &Path) -> Result<Vec<ProcessRecord>, String> {
    let path = process_registry_path(root)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("could not inspect Minecraft process registry: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file()
        || metadata.len() > MAX_PROCESS_REGISTRY_BYTES
    {
        return Err("Minecraft process registry must be a regular JSON file no larger than 1 MiB".into());
    }
    let bytes = fs::read(&path).map_err(|error| format!("could not read Minecraft process registry: {error}"))?;
    let records: Vec<ProcessRecord> = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid Minecraft process registry: {error}"))?;
    if records.len() > 64 {
        return Err("Minecraft process registry contains more than 64 entries".into());
    }
    let mut names = HashSet::new();
    for record in &records {
        if record.instance.is_empty() || record.instance.len() > 100
            || record.instance.starts_with('.')
            || record.instance.contains('/') || record.instance.contains('\\')
            || record.pid == 0 || record.process_start_token == 0
            || !Path::new(&record.executable).is_absolute()
            || !Path::new(&record.game_directory).is_absolute()
        {
            return Err("Minecraft process registry contains an invalid process record".into());
        }
        if !names.insert(record.instance.clone()) {
            return Err("Minecraft process registry contains duplicate instance entries".into());
        }
    }
    Ok(records)
}

fn write_process_records(root: &Path, records: &[ProcessRecord]) -> Result<(), String> {
    let path = process_registry_path(root)?;
    let nonce = next_process_registry_nonce();
    let temporary = path.with_file_name(format!(".running-processes-{}-{nonce}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(records)
        .map_err(|error| format!("could not serialize Minecraft process registry: {error}"))?;
    if bytes.len() as u64 > MAX_PROCESS_REGISTRY_BYTES {
        return Err("Minecraft process registry exceeds 1 MiB".into());
    }
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("could not create temporary process registry: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write temporary process registry: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not atomically publish process registry: {error}"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn process_start_token(pid: u32) -> Result<Option<u64>, String> {
    let path = PathBuf::from(format!("/proc/{pid}/stat"));
    let stat = match fs::read_to_string(path) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read process identity for PID {pid}: {error}")),
    };
    let close = stat.rfind(')').ok_or_else(|| "invalid Linux process stat record".to_owned())?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    if fields.first().copied().is_some_and(|state| state == "Z" || state == "X") {
        return Ok(None);
    }
    let start_time = fields.get(19)
        .ok_or_else(|| "Linux process stat record has no start-time field".to_owned())?
        .parse::<u64>()
        .map_err(|error| format!("invalid Linux process start time: {error}"))?;
    Ok(Some(start_time))
}

#[cfg(windows)]
fn windows_process_details(pid: u32) -> Result<Option<(String, String, u64)>, String> {
    let script = format!(
        "$p=Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}'; if ($p) {{ Write-Output $p.ExecutablePath; Write-Output $p.CommandLine; Write-Output $p.CreationDate.ToFileTimeUtc() }}"
    );
    let output = StdCommand::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|error| format!("could not query Minecraft process identity: {error}"))?;
    if !output.status.success() {
        return Err("Windows process identity query failed".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let Some(executable) = lines.next() else { return Ok(None); };
    let Some(command_line) = lines.next() else { return Ok(None); };
    let Some(start) = lines.next() else { return Ok(None); };
    let start = start.trim().parse::<u64>()
        .map_err(|error| format!("invalid Windows process start token: {error}"))?;
    Ok(Some((executable.trim().to_owned(), command_line.to_owned(), start)))
}

#[cfg(windows)]
fn process_start_token(pid: u32) -> Result<Option<u64>, String> {
    Ok(windows_process_details(pid)?.map(|(_, _, start)| start))
}

#[cfg(not(any(target_os = "linux", windows)))]
fn process_start_token(_pid: u32) -> Result<Option<u64>, String> {
    Ok(None)
}

fn canonical_process_path(path: &Path, label: &str) -> Result<Option<PathBuf>, String> {
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        // A process can exit between reading /proc/<pid>/stat and inspecting
        // its executable or working directory. Treat that race as "not live".
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not resolve {label}: {error}")),
    }
}

fn process_matches(record: &ProcessRecord) -> Result<bool, String> {
    let Some(current_start) = process_start_token(record.pid)? else { return Ok(false); };
    if current_start != record.process_start_token { return Ok(false); }

    #[cfg(target_os = "linux")]
    {
        let executable_link = match fs::read_link(format!("/proc/{}/exe", record.pid)) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("could not inspect Minecraft executable identity: {error}")),
        };
        let Some(executable) = canonical_process_path(&executable_link, "Minecraft executable identity")? else {
            return Ok(false);
        };
        let Some(expected_executable) = canonical_process_path(Path::new(&record.executable), "recorded Minecraft executable")? else {
            return Ok(false);
        };
        if executable != expected_executable { return Ok(false); }

        let directory_link = match fs::read_link(format!("/proc/{}/cwd", record.pid)) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("could not inspect Minecraft working directory: {error}")),
        };
        let Some(working_directory) = canonical_process_path(&directory_link, "Minecraft working directory")? else {
            return Ok(false);
        };
        let Some(expected_directory) = canonical_process_path(Path::new(&record.game_directory), "recorded Minecraft game directory")? else {
            return Ok(false);
        };
        return Ok(working_directory == expected_directory);
    }

    #[cfg(windows)]
    {
        let Some((executable, command_line, _)) = windows_process_details(record.pid)? else { return Ok(false); };
        let Some(expected_executable) = canonical_process_path(Path::new(&record.executable), "recorded Java executable")? else {
            return Ok(false);
        };
        let Some(actual_executable) = canonical_process_path(Path::new(&executable), "running Java executable")? else {
            return Ok(false);
        };
        return Ok(actual_executable == expected_executable
            && command_line.contains(&record.game_directory));
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Ok(false)
    }
}

#[cfg(unix)]
fn send_process_signal(pid: u32, signal: i32) -> Result<(), String> {
    let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if result == 0 { Ok(()) }
    else { Err(format!("could not signal Minecraft process {pid}: {}", io::Error::last_os_error())) }
}

#[cfg(windows)]
fn terminate_recovered_process(pid: u32) -> Result<(), String> {
    let output = StdCommand::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output().map_err(|error| format!("could not stop Minecraft process: {error}"))?;
    if output.status.success() { Ok(()) }
    else { Err(format!("taskkill could not stop Minecraft process {pid}: {}", String::from_utf8_lossy(&output.stderr).trim())) }
}

#[cfg(target_os = "linux")]
async fn stop_recovered_process(record: &ProcessRecord) -> Result<(), String> {
    if !process_matches(record)? {
        return Err("the saved Minecraft PID no longer identifies this instance".into());
    }
    send_process_signal(record.pid, libc::SIGTERM)?;
    for _ in 0..50 {
        if !process_matches(record)? { return Ok(()); }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    send_process_signal(record.pid, libc::SIGKILL)?;
    for _ in 0..20 {
        if !process_matches(record)? { return Ok(()); }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("Minecraft process did not exit after SIGKILL".into())
}

#[cfg(windows)]
async fn stop_recovered_process(record: &ProcessRecord) -> Result<(), String> {
    if !process_matches(record)? {
        return Err("the saved Minecraft PID no longer identifies this instance".into());
    }
    terminate_recovered_process(record.pid)?;
    for _ in 0..50 {
        if !process_matches(record)? { return Ok(()); }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("Minecraft process did not exit after taskkill".into())
}

#[cfg(not(any(target_os = "linux", windows)))]
async fn stop_recovered_process(_record: &ProcessRecord) -> Result<(), String> {
    Err("process recovery is not supported on this platform yet".into())
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|value| value.as_secs()).unwrap_or(0)
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value != "." && value != ".."
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
}

fn safe_relative(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() || value.contains('\\') || value.contains(':') {
        return Err("Minecraft metadata contains an unsafe relative path".into());
    }
    let path = Path::new(value);
    if path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err("Minecraft metadata contains an unsafe relative path".into());
    }
    Ok(path.to_path_buf())
}

fn read_json(path: &Path) -> Result<Value, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("could not inspect {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_VERSION_JSON {
        return Err(format!("{} must be a regular JSON file no larger than 8 MiB", path.display()));
    }
    let value: Value = serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
        .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
    if !value.is_object() { return Err(format!("{} must contain a JSON object", path.display())); }
    Ok(value)
}

fn library_identity(library: &Value) -> Option<String> {
    let name = library.get("name").and_then(Value::as_str)?;
    let parts: Vec<&str> = name.split(':').collect();
    if !(3..=4).contains(&parts.len()) || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    // A child loader profile overrides the inherited version of the same
    // Maven artifact, while classifiers remain distinct native/runtime files.
    Some(format!("{}:{}:{}", parts[0], parts[1], parts.get(3).copied().unwrap_or("")))
}

fn merge_version(parent: Value, child: Value) -> Value {
    let mut merged = parent;
    let mut libraries = merged.get("libraries").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(children) = child.get("libraries").and_then(Value::as_array) {
        for library in children {
            match library_identity(library) {
                Some(identity) => {
                    if let Some(existing) = libraries.iter_mut().find(|item|
                        library_identity(item).as_deref() == Some(identity.as_str())) {
                        *existing = library.clone();
                    } else {
                        libraries.push(library.clone());
                    }
                }
                None => libraries.push(library.clone()),
            }
        }
    }
    if !libraries.is_empty() { merged["libraries"] = Value::Array(libraries); }

    let mut args = merged.get("arguments").cloned().unwrap_or_else(|| json!({}));
    for key in ["jvm", "game"] {
        let mut values = args.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        if let Some(children) = child.pointer(&format!("/arguments/{key}")).and_then(Value::as_array) {
            values.extend(children.iter().cloned());
        }
        if !values.is_empty() { args[key] = Value::Array(values); }
    }
    if args.as_object().is_some_and(|value| !value.is_empty()) { merged["arguments"] = args; }

    if let Some(object) = child.as_object() {
        for key in ["id", "mainClass", "minecraftArguments", "assets", "assetIndex", "downloads",
            "javaVersion", "logging", "type", "releaseTime", "time", "complianceLevel",
            "minimumLauncherVersion"] {
            if let Some(value) = object.get(key) { merged[key] = value.clone(); }
        }
        if let Some(child_downloads) = object.get("downloads").and_then(Value::as_object) {
            let mut downloads = merged.get("downloads").and_then(Value::as_object).cloned().unwrap_or_default();
            for (key, value) in child_downloads {
                downloads.insert(key.clone(), value.clone());
            }
            merged["downloads"] = Value::Object(downloads);
        }
    }
    merged
}

fn resolve_version(
    game_dir: &Path, id: &str, depth: usize, seen: &mut HashSet<String>,
) -> Result<(Value, String), String> {
    if depth > 8 || !valid_id(id) || !seen.insert(id.to_owned()) {
        return Err("Minecraft version metadata has an invalid ID or inheritance cycle".into());
    }
    let path = game_dir.join("versions").join(id).join(format!("{id}.json"));
    let child = read_json(&path)?;
    if let Some(parent_id) = child.get("inheritsFrom").and_then(Value::as_str) {
        let (parent, client_id) = resolve_version(game_dir, parent_id, depth + 1, seen)?;
        Ok((merge_version(parent, child), client_id))
    } else {
        let client_id = child.get("jar").and_then(Value::as_str).unwrap_or(id).to_owned();
        if !valid_id(&client_id) { return Err("invalid client JAR version ID".into()); }
        Ok((child, client_id))
    }
}

fn os_name() -> &'static str {
    if cfg!(target_os = "windows") { "windows" } else if cfg!(target_os = "macos") { "osx" } else { "linux" }
}

fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64", "x86" => "x86", "aarch64" => "aarch64", "arm" => "arm", other => other,
    }
}

fn rule_matches(rule: &Value, features: &Map<String, Value>) -> bool {
    if let Some(os) = rule.get("os") {
        if os.get("name").and_then(Value::as_str).is_some_and(|v| v != os_name()) { return false; }
        if os.get("arch").and_then(Value::as_str).is_some_and(|v| v != arch_name()) { return false; }
        if let Some(version) = os.get("version").and_then(Value::as_str) {
            let current = std::env::var("FERRUM_OS_VERSION").unwrap_or_default();
            if !current.is_empty() && version != current { return false; }
        }
    }
    if let Some(required) = rule.get("features").and_then(Value::as_object) {
        if required.iter().any(|(key, value)| features.get(key) != Some(value)) { return false; }
    }
    true
}

fn allowed_by_rules(value: &Value, features: &Map<String, Value>) -> bool {
    let Some(rules) = value.get("rules").and_then(Value::as_array) else { return true; };
    let mut allowed = false;
    for rule in rules {
        if rule_matches(rule, features) {
            allowed = rule.get("action").and_then(Value::as_str) == Some("allow");
        }
    }
    allowed
}

fn maven_path(coordinate: &str) -> Result<PathBuf, String> {
    let parts: Vec<&str> = coordinate.split(':').collect();
    if !(3..=4).contains(&parts.len()) { return Err(format!("invalid Maven coordinate: {coordinate}")); }
    let valid = |part: &str| !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        && part.split('.').all(|s| !s.is_empty());
    if !parts[0].split('.').all(|s| valid(s)) || !valid(parts[1]) || !valid(parts[2])
        || parts.get(3).is_some_and(|s| !valid(s)) {
        return Err(format!("unsafe Maven coordinate: {coordinate}"));
    }
    let classifier = parts.get(3).map(|s| format!("-{s}")).unwrap_or_default();
    Ok(PathBuf::from(format!("{}/{}/{}/{}-{}{}.jar",
        parts[0].replace('.', "/"), parts[1], parts[2], parts[1], parts[2], classifier)))
}

fn extract_native(archive_path: &Path, destination: &Path, library: &Value) -> Result<(), String> {
    let file = File::open(archive_path).map_err(|e| format!("could not open native library: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("invalid native archive: {e}"))?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let relative = entry.enclosed_name().map(|p| p.to_owned())
            .ok_or("native archive contains an unsafe path")?;
        if entry.is_dir() || relative.components().any(|p| p.as_os_str() == "META-INF") { continue; }
        if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err("native archive contains a symbolic link".into());
        }
        if relative.components().any(|p| !matches!(p, Component::Normal(_))) {
            return Err("native archive contains an unsafe path".into());
        }
        let excluded = library.get("extract").and_then(|v| v.get("exclude")).and_then(Value::as_array)
            .is_some_and(|items| items.iter().filter_map(Value::as_str).any(|name| relative.starts_with(name)));
        if excluded { continue; }
        let target = destination.join(relative);
        if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        let mut output = File::create(target).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut output).map_err(|e| format!("could not extract native: {e}"))?;
        output.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn substitute(value: &str, variables: &HashMap<&str, String>) -> String {
    let mut output = value.to_owned();
    for (key, replacement) in variables {
        let marker = format!("{}{{{key}}}", '$');
        output = output.replace(&marker, replacement);
    }
    output
}

fn parse_legacy_arguments(value: &str) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped { current.push(ch); escaped = false; }
        else if ch == '\\' && quote != Some('\'') { escaped = true; }
        else if let Some(active) = quote {
            if ch == active { quote = None; } else { current.push(ch); }
        } else if ch == '\'' || ch == '"' { quote = Some(ch); }
        else if ch.is_whitespace() {
            if !current.is_empty() { result.push(std::mem::take(&mut current)); }
        } else { current.push(ch); }
    }
    if escaped { current.push('\\'); }
    if quote.is_some() { return Err("unterminated quote in Minecraft launch arguments".into()); }
    if !current.is_empty() { result.push(current); }
    Ok(result)
}

fn argument_values(entries: &[Value], features: &Map<String, Value>, vars: &HashMap<&str, String>) -> Vec<String> {
    let mut output = Vec::new();
    for entry in entries {
        if let Some(text) = entry.as_str() { output.push(substitute(text, vars)); }
        else if entry.is_object() && allowed_by_rules(entry, features) {
            match entry.get("value") {
                Some(Value::String(text)) => output.push(substitute(text, vars)),
                Some(Value::Array(values)) => for value in values.iter().filter_map(Value::as_str) {
                    output.push(substitute(value, vars));
                },
                _ => {}
            }
        }
    }
    output
}

fn game_dir_for(instance_path: &Path, metadata: &Value) -> Result<PathBuf, String> {
    let relative = metadata.get("game_directory").and_then(Value::as_str).unwrap_or(".minecraft");
    if relative != ".minecraft" {
        if relative.is_empty() || relative.contains('\\') || relative.contains(':')
            || Path::new(relative).components().any(|p| !matches!(p, Component::Normal(_))) {
            return Err("instance metadata contains an unsafe game directory".into());
        }
    }
    let path = instance_path.join(relative);
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("Minecraft game directory is unavailable: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("Minecraft game directory must be a real directory".into());
    }
    Ok(path)
}

fn load_instance(root: &Path, name: &str) -> Result<(PathBuf, PathBuf, Value), String> {
    if name.is_empty() || name.len() > 100 || name.starts_with('.')
        || name.contains('/') || name.contains('\\') {
        return Err("invalid Minecraft instance name".into());
    }
    let instances = crate::instances_directory(root)?;
    let path = instances.join(name);
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("could not inspect instance: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() { return Err("instance must be a real directory".into()); }
    let metadata = read_json(&path.join("instance.json"))?;
    let game_dir = game_dir_for(&path, &metadata)?;
    let version = metadata.get("version_id").and_then(Value::as_str).unwrap_or("");
    if !valid_id(version) { return Err("instance metadata has an invalid version ID".into()); }
    Ok((path, game_dir, metadata))
}

fn memory_mb(root: &Path, metadata: &Value) -> u32 {
    if let Some(value) = metadata.pointer("/launch/memory_mb").and_then(Value::as_u64) {
        if (512..=32768).contains(&value) { return value as u32; }
    }
    let path = root.join("modules/io.github.waddon1.minecraft/preferences.json");
    let configured = fs::read(path).ok().and_then(|v| serde_json::from_slice::<Value>(&v).ok())
        .and_then(|v| v.get("memory_gb").and_then(Value::as_u64)).unwrap_or(4).clamp(1, 32);
    configured as u32 * 1024
}

fn minimum_memory_mb(metadata: &Value, maximum: u32) -> u32 {
    metadata.pointer("/launch/min_memory_mb").and_then(Value::as_u64)
        .filter(|value| (512..=maximum as u64).contains(value))
        .unwrap_or(512) as u32
}

fn custom_java(metadata: &Value) -> Result<Option<PathBuf>, String> {
    let value = metadata.pointer("/launch/java_path").and_then(Value::as_str).unwrap_or("").trim();
    if value.is_empty() { return Ok(None); }
    let path = PathBuf::from(value).canonicalize()
        .map_err(|e| format!("configured Java executable is unavailable: {e}"))?;
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("could not inspect configured Java: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() { return Err("configured Java path must resolve to a regular executable file".into()); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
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
    Ok(Some(path))
}

fn system_java() -> Option<PathBuf> {
    let exe = if cfg!(target_os = "windows") { "java.exe" } else { "java" };
    if let Some(home) = std::env::var_os("JAVA_HOME") {
        let candidate = PathBuf::from(home).join("bin").join(exe);
        if candidate.is_file() { return Some(candidate); }
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path)
        .map(|directory| directory.join(exe)).find(|candidate| candidate.is_file()))
}

fn build_arguments(
    root: &Path, game_dir: &Path, metadata: &Value, version: &Value, client_id: &str, auth: &Value,
) -> Result<Vec<String>, String> {
    let id = metadata.get("version_id").and_then(Value::as_str).unwrap_or("");
    let libraries_dir = game_dir.join("libraries");
    let assets_dir = game_dir.join("assets");
    let natives_dir = game_dir.join(".ferrum").join("natives").join(id);
    if let Some(parent) = natives_dir.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    match fs::symlink_metadata(&natives_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Err("native directory is unsafe".into()),
        Ok(_) => fs::remove_dir_all(&natives_dir).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {},
        Err(e) => return Err(e.to_string()),
    }
    fs::create_dir_all(&natives_dir).map_err(|e| e.to_string())?;

    let features = Map::from_iter([
        ("is_demo_user".to_owned(), Value::Bool(false)),
        ("has_custom_resolution".to_owned(), Value::Bool(false)),
        ("has_quick_plays_support".to_owned(), Value::Bool(false)),
        ("is_quick_play_singleplayer".to_owned(), Value::Bool(false)),
        ("is_quick_play_multiplayer".to_owned(), Value::Bool(false)),
        ("is_quick_play_realms".to_owned(), Value::Bool(false)),
    ]);
    let libraries = version.get("libraries").and_then(Value::as_array)
        .ok_or("version metadata has no libraries array")?;
    let mut classpath = Vec::new();
    let mut native_archives = Vec::new();
    for library in libraries.iter().filter(|item| allowed_by_rules(item, &features)) {
        if let Some(artifact) = library.pointer("/downloads/artifact") {
            if let Some(relative) = artifact.get("path").and_then(Value::as_str) {
                let path = libraries_dir.join(safe_relative(relative)?);
                if !path.is_file() { return Err(format!("required library is missing: {}", path.display())); }
                classpath.push(path);
            }
        } else if let Some(name) = library.get("name").and_then(Value::as_str) {
            let path = libraries_dir.join(maven_path(name)?);
            if path.is_file() { classpath.push(path); }
        }

        if let Some(template) = library.get("natives").and_then(|v| v.get(os_name())).and_then(Value::as_str) {
            let arch = if cfg!(target_pointer_width = "64") { "64" } else { "32" };
            let arch_marker = format!("{}{{arch}}", '$');
            let key = template.replace(&arch_marker, arch);
            if let Some(classifier) = library.pointer("/downloads/classifiers").and_then(|v| v.get(&key)) {
                if let Some(relative) = classifier.get("path").and_then(Value::as_str) {
                    let path = libraries_dir.join(safe_relative(relative)?);
                    if !path.is_file() { return Err(format!("native library is missing: {}", path.display())); }
                    native_archives.push((path, library.clone()));
                }
            }
        }
    }
    for (archive, library) in native_archives { extract_native(&archive, &natives_dir, &library)?; }

    let client_jar = game_dir.join("versions").join(client_id).join(format!("{client_id}.jar"));
    if !client_jar.is_file() { return Err(format!("Minecraft client JAR is missing: {}", client_jar.display())); }
    classpath.insert(0, client_jar);
    let separator = if cfg!(target_os = "windows") { ";" } else { ":" };
    let classpath = classpath.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join(separator);
    let username = auth.get("username").and_then(Value::as_str).filter(|v| !v.is_empty() && v.len() <= 64)
        .ok_or("Microsoft profile has no valid username")?;
    let uuid = auth.get("uuid").and_then(Value::as_str).filter(|v| v.len() == 32 || v.len() == 36)
        .ok_or("Microsoft profile has no valid UUID")?.replace('-', "");
    let token = auth.get("access_token").and_then(Value::as_str).filter(|v| !v.is_empty())
        .ok_or("Microsoft launch session has no access token")?;
    let asset_index = version.pointer("/assetIndex/id").and_then(Value::as_str)
        .or_else(|| version.get("assets").and_then(Value::as_str)).unwrap_or("legacy");
    let version_type = version.get("type").and_then(Value::as_str).unwrap_or("release");
    let mut vars = HashMap::new();
    vars.insert("auth_player_name", username.to_owned());
    vars.insert("version_name", id.to_owned());
    vars.insert("game_directory", game_dir.to_string_lossy().into_owned());
    vars.insert("assets_root", assets_dir.to_string_lossy().into_owned());
    vars.insert("assets_index_name", asset_index.to_owned());
    vars.insert("auth_uuid", uuid);
    vars.insert("auth_access_token", token.to_owned());
    vars.insert("user_type", "msa".to_owned());
    vars.insert("version_type", version_type.to_owned());
    vars.insert("clientid", "00000000402b5328".to_owned());
    vars.insert("auth_xuid", String::new());
    vars.insert("user_properties", "{}".to_owned());
    vars.insert("natives_directory", natives_dir.to_string_lossy().into_owned());
    vars.insert("library_directory", libraries_dir.to_string_lossy().into_owned());
    vars.insert("classpath", classpath.clone());
    vars.insert("classpath_separator", separator.to_owned());
    vars.insert("launcher_name", "Ferrum".to_owned());
    vars.insert("launcher_version", env!("CARGO_PKG_VERSION").to_owned());
    vars.insert("resolution_width", "854".to_owned());
    vars.insert("resolution_height", "480".to_owned());

    let maximum_memory = memory_mb(root, metadata);
    let minimum_memory = minimum_memory_mb(metadata, maximum_memory);
    let mut args = vec![format!("-Xms{minimum_memory}M"), format!("-Xmx{maximum_memory}M")];
    if let Some(jvm) = version.pointer("/arguments/jvm").and_then(Value::as_array) {
        args.extend(argument_values(jvm, &features, &vars));
    } else {
        args.push(format!("-Djava.library.path={}", vars["natives_directory"]));
        args.push(format!("-Djna.tmpdir={}", vars["natives_directory"]));
        args.extend(["-cp".into(), classpath.clone()]);
    }
    if !args.iter().any(|arg| arg.starts_with("-Djava.library.path=")) {
        args.push(format!("-Djava.library.path={}", vars["natives_directory"]));
    }
    if !args.iter().any(|arg| arg.starts_with("-Djna.tmpdir=")) {
        args.push(format!("-Djna.tmpdir={}", vars["natives_directory"]));
    }
    if !args.iter().any(|arg| arg == "-cp" || arg == "-classpath" || arg.contains(&classpath)) {
        args.extend(["-cp".into(), classpath]);
    }
    if let Some(custom) = metadata.pointer("/launch/jvm_args").and_then(Value::as_str).filter(|v| !v.trim().is_empty()) {
        args.extend(parse_legacy_arguments(custom)?.iter().map(|v| substitute(v, &vars)));
    }
    let main_class = version.get("mainClass").and_then(Value::as_str).filter(|v| !v.is_empty())
        .ok_or("Minecraft metadata does not specify mainClass")?;
    args.push(main_class.to_owned());

    if let Some(game) = version.pointer("/arguments/game").and_then(Value::as_array) {
        args.extend(argument_values(game, &features, &vars));
    } else if let Some(legacy) = version.get("minecraftArguments").and_then(Value::as_str) {
        args.extend(parse_legacy_arguments(legacy)?.iter().map(|v| substitute(v, &vars)));
    } else {
        args.extend([
            "--username".into(), vars["auth_player_name"].clone(), "--version".into(), id.into(),
            "--gameDir".into(), vars["game_directory"].clone(), "--assetsDir".into(), vars["assets_root"].clone(),
            "--assetIndex".into(), asset_index.into(), "--uuid".into(), vars["auth_uuid"].clone(),
            "--accessToken".into(), vars["auth_access_token"].clone(), "--userType".into(), "msa".into(),
            "--versionType".into(), version_type.into(),
        ]);
    }
    if let Some(custom) = metadata.pointer("/launch/game_args").and_then(Value::as_str).filter(|v| !v.trim().is_empty()) {
        args.extend(parse_legacy_arguments(custom)?.iter().map(|v| substitute(v, &vars)));
    }
    Ok(args)
}

fn remove_process_record(root: &Path, instance: &str) -> Result<(), String> {
    let mut records = read_process_records(root)?;
    records.retain(|record| record.instance != instance);
    write_process_records(root, &records)
}

fn add_process_record(root: &Path, record: ProcessRecord) -> Result<(), String> {
    let mut records = read_process_records(root)?;
    records.retain(|existing| existing.instance != record.instance);
    records.push(record);
    write_process_records(root, &records)
}

fn make_process_record(
    name: &str,
    pid: u32,
    executable: &Path,
    game_directory: &Path,
) -> Result<ProcessRecord, String> {
    let executable = executable.canonicalize()
        .map_err(|error| format!("could not resolve Java executable for process registry: {error}"))?;
    let game_directory = game_directory.canonicalize()
        .map_err(|error| format!("could not resolve game directory for process registry: {error}"))?;
    let mut token = None;
    for _ in 0..20 {
        token = process_start_token(pid)?;
        if token.is_some() { break; }
        std::thread::sleep(Duration::from_millis(25));
    }
    let process_start_token = token
        .ok_or("Minecraft exited before its process identity could be recorded")?;
    Ok(ProcessRecord {
        instance: name.to_owned(),
        pid,
        executable: executable.to_string_lossy().into_owned(),
        game_directory: game_directory.to_string_lossy().into_owned(),
        process_start_token,
        launched_at_unix: unix_now(),
    })
}

pub async fn launch(root: &Path, name: &str) -> Result<Value, String> {
    let (_instance_path, game_dir, metadata) = load_instance(root, name)?;
    {
        let mut map = children().lock().map_err(|_| "Minecraft process registry is unavailable")?;
        if let Some(child) = map.get_mut(name) {
            if child.try_wait().map_err(|error| format!("could not inspect running Minecraft process: {error}"))?.is_none() {
                return Err("this Minecraft instance is already running".into());
            }
            map.remove(name);
        }
    }

    // A live game can outlast this module process. Check the persisted PID and
    // OS start identity before starting another copy for the same instance.
    let mut records = read_process_records(root)?;
    if let Some(existing) = records.iter().find(|record| record.instance == name).cloned() {
        if process_matches(&existing)? {
            return Err("this Minecraft instance is already running".into());
        }
        records.retain(|record| record.instance != name);
        write_process_records(root, &records)?;
    }

    let auth = crate::auth::launch_session().await?;
    let version_id = metadata.get("version_id").and_then(Value::as_str).unwrap_or("");
    let (version, client_id) = resolve_version(&game_dir, version_id, 0, &mut HashSet::new())?;
    let mc_version = metadata.get("mc_version").and_then(Value::as_str).unwrap_or(version_id);
    let java = match custom_java(&metadata)? {
        Some(path) => path,
        None => match crate::loaders::managed_java_for_minecraft(&root.join("runtimes"), mc_version).await {
            Ok(path) => path,
            Err(managed_error) => system_java().ok_or(managed_error)?,
        }
    };
    let java = java.canonicalize().map_err(|error| format!("could not resolve Java executable: {error}"))?;
    if !java.is_file() { return Err(format!("Java executable is unavailable: {}", java.display())); }
    let args = build_arguments(root, &game_dir, &metadata, &version, &client_id, &auth)?;
    let log_dir = game_dir.join("logs");
    fs::create_dir_all(&log_dir).map_err(|error| error.to_string())?;
    let log_path = log_dir.join("ferrum-game.log");
    let stdout = fs::OpenOptions::new().create(true).append(true).open(&log_path)
        .map_err(|error| format!("could not open game log: {error}"))?;
    let stderr = stdout.try_clone().map_err(|error| error.to_string())?;
    let mut child = Command::new(&java).args(args).current_dir(&game_dir)
        .stdin(Stdio::null()).stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr))
        .spawn().map_err(|error| format!("could not launch Minecraft using {}: {error}", java.display()))?;
    let pid = child.id().ok_or("Minecraft process did not return a PID")?;
    let record = match make_process_record(name, pid, &java, &game_dir) {
        Ok(record) => record,
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(error);
        }
    };
    if let Err(error) = add_process_record(root, record) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(format!("could not persist Minecraft process identity: {error}"));
    }
    children().lock().map_err(|_| "Minecraft process registry is unavailable")?
        .insert(name.to_owned(), child);
    Ok(json!({
        "running":true,
        "instance":name,
        "pid":pid,
        "minecraft_version":mc_version,
        "loader":metadata.get("loader").and_then(Value::as_str).unwrap_or("vanilla"),
        "log_path":log_path
    }))
}

pub fn status(root: &Path, instance_name: Option<&str>) -> Result<Value, String> {
    let records = read_process_records(root)?;
    let mut records_by_name: HashMap<String, ProcessRecord> =
        records.into_iter().map(|record| (record.instance.clone(), record)).collect();
    let mut map = children().lock().map_err(|_| "Minecraft process registry is unavailable")?;
    let names: Vec<String> = if let Some(name) = instance_name {
        vec![name.to_owned()]
    } else {
        let mut names: HashSet<String> = records_by_name.keys().cloned().collect();
        names.extend(map.keys().cloned());
        names.into_iter().collect()
    };
    let mut running = Vec::new();
    let mut exited = Vec::new();
    let mut live_records = Vec::new();

    for name in names {
        if let Some(child) = map.get_mut(&name) {
            match child.try_wait() {
                Ok(None) => {
                    let record = records_by_name.remove(&name)
                        .ok_or_else(|| format!("running Minecraft process '{name}' has no persisted identity"))?;
                    live_records.push(record.clone());
                    running.push(json!({"instance":name,"pid":child.id(),"running":true,"recovered":false}));
                }
                Ok(Some(exit)) => {
                    map.remove(&name);
                    records_by_name.remove(&name);
                    exited.push(json!({"instance":name,"running":false,"exit_code":exit.code(),"recovered":false}));
                }
                Err(error) => return Err(format!("could not inspect Minecraft process '{name}': {error}")),
            }
        } else if let Some(record) = records_by_name.remove(&name) {
            if process_matches(&record)? {
                running.push(json!({
                    "instance":name,
                    "pid":record.pid,
                    "running":true,
                    "recovered":true,
                    "launched_at_unix":record.launched_at_unix
                }));
                live_records.push(record);
            } else {
                exited.push(json!({"instance":name,"running":false,"exit_code":null,"recovered":true}));
            }
        }
    }

    if let Some(selected) = instance_name {
        live_records.extend(records_by_name.into_values().filter(|record| record.instance != selected));
    }
    write_process_records(root, &live_records)?;
    let count = running.len();
    Ok(json!({"running":running,"exited":exited,"count":count}))
}


/// Refuse filesystem mutations while the instance's game process is live.
pub fn ensure_stopped(root: &Path, instance_name: &str) -> Result<(), String> {
    let state = status(root, Some(instance_name))?;
    if state.get("running").and_then(Value::as_array).is_some_and(|items| !items.is_empty()) {
        return Err("stop Minecraft before changing this instance".into());
    }
    Ok(())
}

pub async fn stop(root: &Path, name: &str) -> Result<Value, String> {
    let child = {
        let mut map = children().lock().map_err(|_| "Minecraft process registry is unavailable")?;
        map.remove(name)
    };
    let exit_code = if let Some(mut child) = child {
        child.kill().await.map_err(|error| format!("could not stop Minecraft process: {error}"))?;
        child.wait().await.map_err(|error| format!("could not confirm Minecraft process exit: {error}"))?.code()
    } else {
        let records = read_process_records(root)?;
        let record = records.into_iter().find(|record| record.instance == name)
            .ok_or_else(|| "Minecraft instance is not currently running".to_owned())?;
        if !process_matches(&record)? {
            remove_process_record(root, name)?;
            return Err("Minecraft process is no longer running; stale process record removed".into());
        }
        stop_recovered_process(&record).await?;
        None
    };
    remove_process_record(root, name)?;
    Ok(json!({"instance":name,"running":false,"exit_code":exit_code,"stopped":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_metadata_merges_arguments_and_libraries() {
        let parent = json!({"libraries":[{"name":"a:b:1"},{"name":"c:d:1"}],
            "arguments":{"jvm":["-Dparent=true"],"game":["--username"]},"assets":"legacy"});
        let player_arg = String::from("$") + "{auth_player_name}";
        let child = json!({
            "libraries": [{"name":"c:d:2"},{"name":"e:f:2"}],
            "arguments": {"jvm":["-Dchild=true"], "game":[player_arg]},
            "downloads": {"client":{"url":"child-client.jar"}},
            "mainClass":"example.Main"
        });
        
        let merged = merge_version(parent, child);
        assert_eq!(merged["libraries"].as_array().unwrap().len(), 3);
        assert_eq!(merged["libraries"][1]["name"], "c:d:2");
        assert_eq!(merged["arguments"]["jvm"].as_array().unwrap().len(), 2);
        assert_eq!(merged["arguments"]["game"].as_array().unwrap().len(), 2);
        assert_eq!(merged["assets"], "legacy");
        assert_eq!(merged["downloads"]["client"]["url"], "child-client.jar");
        assert_eq!(merged["mainClass"], "example.Main");
    }

 
    #[test]
    fn legacy_argument_parser_keeps_quoted_paths_together() {
        let parsed = parse_legacy_arguments("--username Steve --gameDir \"/tmp/My Game\" --demo").unwrap();
        assert_eq!(parsed, vec!["--username", "Steve", "--gameDir", "/tmp/My Game", "--demo"]);
        assert!(parse_legacy_arguments("\"unterminated").is_err());
    }

    #[test]
    fn maven_paths_reject_traversal() {
        assert_eq!(
            maven_path("org.lwjgl:lwjgl:3.3.3:natives-linux").unwrap(),
            PathBuf::from("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-linux.jar")
        );
        assert!(maven_path("../../evil:artifact:1").is_err());
    }

    #[test]
    fn minimum_memory_never_exceeds_the_instance_maximum() {
        let metadata = json!({"launch":{"min_memory_mb":4096}});
        assert_eq!(minimum_memory_mb(&metadata, 8192), 4096);
        assert_eq!(minimum_memory_mb(&metadata, 2048), 512);
        assert_eq!(minimum_memory_mb(&json!({}), 4096), 512);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_persisted_instance_is_protected_from_filesystem_mutations() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-live-process-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let record = ProcessRecord {
            instance: "Pack".into(),
            pid: std::process::id(),
            executable: std::env::current_exe().unwrap().canonicalize().unwrap().to_string_lossy().into_owned(),
            game_directory: std::env::current_dir().unwrap().canonicalize().unwrap().to_string_lossy().into_owned(),
            process_start_token: process_start_token(std::process::id()).unwrap().unwrap(),
            launched_at_unix: unix_now(),
        };
        write_process_records(&root, &[record]).unwrap();
        assert!(ensure_stopped(&root, "Pack").is_err());
        remove_process_record(&root, "Pack").unwrap();
        assert!(ensure_stopped(&root, "Pack").is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_registry_round_trips_and_validates_instance_identity() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-process-registry-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let record = ProcessRecord {
            instance: "Pack".into(),
            pid: std::process::id(),
            executable: std::env::current_exe().unwrap().canonicalize().unwrap().to_string_lossy().into_owned(),
            game_directory: std::env::current_dir().unwrap().canonicalize().unwrap().to_string_lossy().into_owned(),
            process_start_token: 1,
            launched_at_unix: unix_now(),
        };
        write_process_records(&root, &[record.clone()]).unwrap();
        let loaded = read_process_records(&root).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].instance, "Pack");
        assert_eq!(loaded[0].pid, std::process::id());
        assert_eq!(loaded[0].executable, record.executable);
        remove_process_record(&root, "Pack").unwrap();
        assert!(read_process_records(&root).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovered_process_status_and_stop_work_without_child_handle() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("could not create process-recovery test runtime");
        runtime.block_on(async {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-process-recovery-{}-{nonce}", std::process::id()));
        let game_directory = root.join("Pack").join(".minecraft");
        fs::create_dir_all(&game_directory).unwrap();
        // Preserve the executable's invocation name. Some Linux images expose
        // coreutils as a multi-call binary through a "sleep" symlink; spawning
        // the canonical target directly would not invoke its sleep applet.
        let sleep_launcher = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("sleep"))
            .find(|path| path.is_file())
            .expect("Linux CI provides the sleep utility");
        let sleep_executable = sleep_launcher.canonicalize().unwrap();
        let child = StdCommand::new(&sleep_launcher).arg("30").current_dir(&game_directory)
            .spawn().expect("could not start test process");
        let pid = child.id();
        let record = make_process_record("Pack", pid, &sleep_executable, &game_directory).unwrap();
        drop(child); // Simulate losing the process handle when the module restarts.
        write_process_records(&root, &[record]).unwrap();

        let state = status(&root, Some("Pack")).unwrap();
        assert_eq!(state["running"].as_array().unwrap().len(), 1);
        assert_eq!(state["running"][0]["recovered"], true);
        assert_eq!(state["running"][0]["pid"], pid);

        let stopped = stop(&root, "Pack").await.unwrap();
        assert_eq!(stopped["stopped"], true);
        assert_eq!(stopped["running"], false);
        assert!(read_process_records(&root).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_identity_rejects_a_recycled_or_mismatched_pid() {
        let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
        let game_directory = std::env::current_dir().unwrap().canonicalize().unwrap();
        let token = process_start_token(std::process::id()).unwrap().unwrap();
        let matching = ProcessRecord {
            instance: "Pack".into(),
            pid: std::process::id(),
            executable: executable.to_string_lossy().into_owned(),
            game_directory: game_directory.to_string_lossy().into_owned(),
            process_start_token: token,
            launched_at_unix: unix_now(),
        };
        assert!(process_matches(&matching).unwrap());

        let stale = ProcessRecord {
            process_start_token: token.wrapping_add(1),
            ..matching
        };
        assert!(!process_matches(&stale).unwrap());
    }

    #[test]
    fn relative_paths_and_version_ids_are_validated() {
        assert!(safe_relative("../outside").is_err());
        assert!(safe_relative("libraries/a.jar").is_ok());
        assert!(!valid_id("../escape"));
    }
}
