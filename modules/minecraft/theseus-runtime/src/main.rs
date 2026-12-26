//! Persistent, isolated bridge to the Modrinth Theseus runtime.
//!
//! This process is deliberately separate from Ferrum's short-lived Minecraft
//! module RPC process. Theseus owns a process-global State singleton and must
//! remain alive while installation jobs and background recovery are active.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::{Cursor, Read},
    os::unix::{fs::{FileTypeExt, MetadataExt, PermissionsExt}, net::UnixStream as StdUnixStream},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, atomic::{AtomicU64, AtomicUsize, Ordering}},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Mutex,
};
use uuid::Uuid;
use sha2::Digest;

const APP_IDENTIFIER: &str = "io.github.waddon1.ferrum";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
struct Request {
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct Response {
    id: Value,
    result: Option<Value>,
    error: Option<String>,
}

fn fallback_socket_path(uid: u32) -> Result<PathBuf> {
    if let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR") {
        let runtime_dir = PathBuf::from(runtime_dir);
        if runtime_dir.is_absolute() {
            if let Ok(metadata) = fs::symlink_metadata(&runtime_dir) {
                if !metadata.file_type().is_symlink()
                    && metadata.is_dir()
                    && metadata.uid() == uid
                    && metadata.permissions().mode() & 0o077 == 0
                {
                    let socket = runtime_dir.join("ferrum-minecraft.sock");
                    if socket.as_os_str().as_encoded_bytes().len() <= 100 {
                        return Ok(socket);
                    }
                }
            }
        }
    }

    let directory = env::temp_dir().join(format!("ferrum-{}-mc", uid));
    fs::create_dir_all(&directory).context("creating private fallback Theseus socket directory")?;
    let metadata = fs::symlink_metadata(&directory)
        .context("inspecting private fallback Theseus socket directory")?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() || metadata.uid() != uid {
        bail!("fallback Theseus socket directory must be owned by the current user");
    }
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
        .context("securing private fallback Theseus socket directory")?;
    let socket = directory.join("runtime.sock");
    if socket.as_os_str().as_encoded_bytes().len() > 100 {
        bail!("fallback Theseus socket path exceeds the Unix socket limit");
    }
    Ok(socket)
}

fn select_socket_path(configured: Option<PathBuf>, uid: u32) -> Result<PathBuf> {
    match configured {
        Some(path) if path.is_absolute() && path.as_os_str().as_encoded_bytes().len() <= 100 => Ok(path),
        Some(path) => {
            eprintln!(
                "Ignoring invalid or overlong Theseus socket path ({} bytes): {}",
                path.as_os_str().as_encoded_bytes().len(),
                path.display()
            );
            fallback_socket_path(uid)
        }
        None => fallback_socket_path(uid),
    }
}

fn socket_path() -> Result<PathBuf> {
    let uid = fs::metadata("/proc/self")
        .context("determining current user ID")?.uid();
    let configured = env::var_os("FERRUM_THESEUS_SOCKET_PATH").map(PathBuf::from);
    let path = select_socket_path(configured, uid)?;
    let parent = path.parent().context("Theseus socket path has no parent directory")?;
    let metadata = fs::symlink_metadata(parent)
        .context("inspecting private Theseus socket directory")?;
    if metadata.file_type().is_symlink()
        || !metadata.is_dir()
        || metadata.uid() != uid
        || metadata.permissions().mode() & 0o077 != 0
    {
        bail!("Theseus socket parent must be a private directory owned by the current user");
    }
    Ok(path)
}

fn prepare_socket(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            match StdUnixStream::connect(path) {
                Ok(_) => bail!("a Theseus runtime is already listening on this socket"),
                Err(error) if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) => fs::remove_file(path)?,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(_) => bail!("refusing to replace a non-socket runtime path"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

static MUTATION_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
#[derive(Clone)]
struct PendingContentPreview {
    expires_at: u64,
    plan: Value,
}

static PENDING_CONTENT_PREVIEWS: LazyLock<Mutex<HashMap<String, PendingContentPreview>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct PendingPackUpdatePreview {
    expires_at: u64,
    current_version_id: String,
    target_version_id: String,
    diff: Value,
}

static PENDING_PACK_UPDATE_PREVIEWS: LazyLock<Mutex<HashMap<String, PendingPackUpdatePreview>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const MAX_MODPACK_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MODPACK_OVERRIDE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SINGLE_OVERRIDE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_MODPACK_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MODPACK_MANIFEST_FILES: usize = 100_000;
const MAX_DIFF_ENTRIES_PER_KIND: usize = 100;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MrpackManifest {
    name: String,
    version_id: String,
    dependencies: BTreeMap<String, String>,
    files: Vec<MrpackManifestFile>,
}

#[derive(Deserialize)]
struct MrpackManifestFile {
    path: String,
    hashes: HashMap<String, String>,
    env: Option<HashMap<String, String>>,
}

struct PackManifestSnapshot {
    name: String,
    version_id: String,
    dependencies: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
}

async fn fetch_pack_manifest(version: &Value) -> Result<PackManifestSnapshot> {
    let files = version.get("files").and_then(Value::as_array)
        .context("Modrinth version has no file list")?;
    let file = files.iter().find(|file| file.get("primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| files.first())
        .context("Modrinth version has no downloadable file")?;
    let raw_url = file.get("url").and_then(Value::as_str)
        .context("Modrinth version file has no URL")?;
    let parsed_url = reqwest::Url::parse(raw_url).context("invalid Modrinth pack URL")?;
    let allowed_host = parsed_url.host_str().is_some_and(|host|
        host == "modrinth.com" || host.ends_with(".modrinth.com"));
    if parsed_url.scheme() != "https" || !allowed_host {
        bail!("refusing to download a modpack archive from an untrusted URL");
    }
    let response = reqwest::get(parsed_url).await.context("downloading modpack archive")?;
    if !response.status().is_success() {
        bail!("Modrinth pack download returned HTTP {}", response.status());
    }
    let final_host = response.url().host_str().unwrap_or_default();
    if response.url().scheme() != "https"
        || !(final_host == "modrinth.com" || final_host.ends_with(".modrinth.com"))
    {
        bail!("Modrinth pack download redirected to an untrusted host");
    }
    if response.content_length().is_some_and(|size| size > MAX_MODPACK_ARCHIVE_BYTES) {
        bail!("modpack archive exceeds the 512 MiB preview limit");
    }
    let bytes = response.bytes().await.context("reading modpack archive")?;
    if bytes.len() as u64 > MAX_MODPACK_ARCHIVE_BYTES {
        bail!("modpack archive exceeds the 512 MiB preview limit");
    }

    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .context("reading Modrinth modpack ZIP archive")?;
    let manifest = {
        let mut entry = archive.by_name("modrinth.index.json")
            .context("modpack archive does not contain modrinth.index.json")?;
        if entry.size() > MAX_MODPACK_MANIFEST_BYTES {
            bail!("modrinth.index.json exceeds the 16 MiB preview limit");
        }
        let mut contents = String::new();
        entry.read_to_string(&mut contents)?;
        serde_json::from_str::<MrpackManifest>(&contents)
            .context("parsing modrinth.index.json")?
    };

    if manifest.files.len() > MAX_MODPACK_MANIFEST_FILES {
        bail!("modpack manifest contains more than 100,000 managed files");
    }
    let mut managed_files = BTreeMap::new();
    for file in manifest.files {
        if file.env.as_ref().and_then(|env| env.get("client")).is_some_and(|side| side == "unsupported") {
            continue;
        }
        if file.path.is_empty() || file.path.len() > 1024 || file.path.contains('\\')
            || std::path::Path::new(&file.path).is_absolute()
            || std::path::Path::new(&file.path).components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            bail!("modpack manifest contains an unsafe content path");
        }
        let fingerprint = file.hashes.get("sha1")
            .or_else(|| file.hashes.get("sha512"))
            .cloned()
            .unwrap_or_else(|| "hash-unavailable".into());
        managed_files.insert(file.path, fingerprint);
    }

    // Include overrides in the same diff. Hash their archive contents so a
    // changed config/resource file is visible even when its path is unchanged.
    let mut total_override_bytes = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name()?.into_owned();
        let relative = name.strip_prefix("overrides/")
            .or_else(|| name.strip_prefix("client-overrides/"));
        let Some(relative) = relative else { continue };
        if relative.is_empty() || relative.ends_with('/') { continue; }
        if relative.contains('\\') || std::path::Path::new(relative).is_absolute()
            || std::path::Path::new(relative).components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            bail!("modpack archive contains an unsafe override path");
        }
        let entry_size = entry.size();
        if entry_size > MAX_SINGLE_OVERRIDE_BYTES {
            bail!("a modpack override exceeds the 128 MiB per-file preview limit");
        }
        total_override_bytes = total_override_bytes.saturating_add(entry_size);
        if total_override_bytes > MAX_MODPACK_OVERRIDE_BYTES {
            bail!("modpack overrides exceed the 512 MiB total preview limit");
        }
        let mut content = Vec::with_capacity(entry_size as usize);
        entry.read_to_end(&mut content)?;
        let digest = sha2::Sha256::digest(&content);
        let digest_hex = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        managed_files.insert(relative.to_owned(), format!("sha256:{digest_hex}"));
    }

    Ok(PackManifestSnapshot {
        name: manifest.name,
        version_id: manifest.version_id,
        dependencies: manifest.dependencies,
        files: managed_files,
    })
}

fn compare_pack_manifests(current: &PackManifestSnapshot, target: &PackManifestSnapshot) -> Value {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    for (path, target_hash) in &target.files {
        match current.files.get(path) {
            None => added.push(json!({"path": path, "hash": target_hash})),
            Some(current_hash) if current_hash != target_hash =>
                changed.push(json!({"path": path, "previous_hash": current_hash, "target_hash": target_hash})),
            Some(_) => {}
        }
    }
    for (path, current_hash) in &current.files {
        if !target.files.contains_key(path) {
            removed.push(json!({"path": path, "previous_hash": current_hash}));
        }
    }
    let mut dependency_changes = BTreeMap::new();
    for key in current.dependencies.keys().chain(target.dependencies.keys()) {
        let old = current.dependencies.get(key);
        let new = target.dependencies.get(key);
        if old != new {
            dependency_changes.insert(key.clone(), json!({"current": old, "target": new}));
        }
    }
    let added_count = added.len();
    let removed_count = removed.len();
    let changed_count = changed.len();
    let added_truncated = added_count > MAX_DIFF_ENTRIES_PER_KIND;
    let removed_truncated = removed_count > MAX_DIFF_ENTRIES_PER_KIND;
    let changed_truncated = changed_count > MAX_DIFF_ENTRIES_PER_KIND;
    added.truncate(MAX_DIFF_ENTRIES_PER_KIND);
    removed.truncate(MAX_DIFF_ENTRIES_PER_KIND);
    changed.truncate(MAX_DIFF_ENTRIES_PER_KIND);
    json!({
        "current_pack": {"name": current.name, "version_id": current.version_id},
        "target_pack": {"name": target.name, "version_id": target.version_id},
        "files": {
            "added": added,
            "removed": removed,
            "changed": changed,
            "added_count": added_count,
            "removed_count": removed_count,
            "changed_count": changed_count,
            "added_truncated": added_truncated,
            "removed_truncated": removed_truncated,
            "changed_truncated": changed_truncated
        },
        "dependencies": dependency_changes,
        "current_file_count": current.files.len(),
        "target_file_count": target.files.len()
    })
}

async fn build_modpack_update_preview(instance_id: &str) -> Result<(String, String, Value)> {
    let info = theseus::instance::get_linked_modpack_info(
        instance_id,
        Some(theseus::data::CacheBehaviour::Bypass),
    ).await?.context("instance is not linked to a Modrinth modpack")?;
    let current_version = serde_json::to_value(
        info.version.context("current modpack version metadata is unavailable")?
    )?;
    let target_version = serde_json::to_value(
        info.update_version.context("no modpack update is currently available")?
    )?;
    let current_version_id = current_version.get("id").and_then(Value::as_str)
        .context("current modpack version has no ID")?.to_owned();
    let target_version_id = target_version.get("id").and_then(Value::as_str)
        .context("target modpack version has no ID")?.to_owned();
    if current_version_id == target_version_id {
        bail!("the installed modpack is already on the latest version");
    }
    let current_manifest = fetch_pack_manifest(&current_version).await?;
    let target_manifest = fetch_pack_manifest(&target_version).await?;
    let diff = compare_pack_manifests(&current_manifest, &target_manifest);
    Ok((current_version_id, target_version_id, diff))
}

async fn preview_modpack_update(instance_id: &str) -> Result<Value> {
    if instance_id.trim().is_empty() {
        bail!("instance_id is required");
    }
    let (current_version_id, target_version_id, diff) =
        build_modpack_update_preview(instance_id).await?;
    let expires_at = unix_time_seconds().saturating_add(600);
    PENDING_PACK_UPDATE_PREVIEWS.lock().await.insert(
        instance_id.to_owned(),
        PendingPackUpdatePreview {
            expires_at,
            current_version_id: current_version_id.clone(),
            target_version_id: target_version_id.clone(),
            diff: diff.clone(),
        },
    );
    Ok(json!({
        "previewed": true,
        "instance_id": instance_id,
        "current_version_id": current_version_id,
        "target_version_id": target_version_id,
        "expires_in_seconds": 600,
        "diff": diff,
        "approval_required": true
    }))
}

fn pack_update_approval_matches(
    approved: &PendingPackUpdatePreview,
    current_version_id: &str,
    target_version_id: &str,
    current_diff: &Value,
    now: u64,
) -> bool {
    approved.expires_at > now
        && approved.current_version_id == current_version_id
        && approved.target_version_id == target_version_id
        && approved.diff == *current_diff
}

async fn apply_previewed_modpack_update(instance_id: &str) -> Result<Value> {
    let approved = PENDING_PACK_UPDATE_PREVIEWS.lock().await.remove(instance_id)
        .context("preview this modpack update and review its file changes before applying")?;
    if approved.expires_at <= unix_time_seconds() {
        bail!("the modpack update preview expired; preview it again before applying");
    }
    let (current_version_id, target_version_id, current_diff) =
        build_modpack_update_preview(instance_id).await?;
    if !pack_update_approval_matches(
        &approved,
        &current_version_id,
        &target_version_id,
        &current_diff,
        unix_time_seconds(),
    ) {
        bail!("the modpack update changed after preview; review a fresh preview before applying");
    }
    let job = theseus::instance::update_managed_modrinth_version(
        instance_id,
        &approved.target_version_id,
    ).await?;
    serde_json::to_value(job).context("serializing approved modpack update job")
}

fn content_preview_key(instance_id: &str, install_request: &Value) -> Result<String> {
    Ok(format!("{instance_id}:{}", serde_json::to_string(install_request)?))
}

async fn dispatch(request: Request) -> Result<Value> {
    let mutating = matches!(
        request.method.as_str(),
        "instances.launch"
            | "instances.stop"
            | "instances.rename"
            | "instances.settings.update"
            | "instances.remove"
            | "instances.duplicate"
            | "processes.kill"
            | "packs.install_modrinth"
            | "instances.content.toggle"
            | "instances.content.remove"
            | "instances.content.preview_install"
            | "instances.content.install"
            | "packs.preview_update"
            | "packs.apply_update"
            | "jobs.cancel"
            | "jobs.pause"
            | "jobs.resume"
            | "jobs.retry"
            | "auth.finish_login"
            | "auth.launch_session"
            | "auth.device_poll"
            | "auth.set_default_user"
            | "auth.remove_user"
    );
    if mutating {
        let _guard = MUTATION_LOCK.lock().await;
        dispatch_inner(request).await
    } else {
        dispatch_inner(request).await
    }
}


fn normalize_instance_collection(value: Value) -> Result<Value> {
    match value {
        Value::Array(_) => Ok(value),
        Value::Object(mut object) => {
            for key in ["instances", "items", "data"] {
                if let Some(Value::Array(items)) = object.remove(key) {
                    return Ok(Value::Array(items));
                }
            }
            let values = object.into_values().collect::<Vec<_>>();
            if values.iter().all(Value::is_object) {
                Ok(Value::Array(values))
            } else {
                bail!("Theseus instance list did not contain an array or a recognized instance map");
            }
        }
        _ => bail!("Theseus instance list did not contain an array"),
    }
}

async fn dispatch_inner(request: Request) -> Result<Value> {
    match request.method.as_str() {
        "runtime.health" => Ok(json!({
            "status": "ready",
            "backend": "theseus",
            "protocol": 1,
            "upstream_revision": "40db6f53103793ff08b8b725e09094a7091bba91"
        })),
        "instances.settings.get" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let metadata = theseus::instance::get(instance_id).await?
                .context("unknown Theseus instance")?;
            Ok(json!({
                "instance_id": metadata.instance.id,
                "name": metadata.instance.name,
                "launch_overrides": metadata.launch_overrides,
                "applied_content_set": metadata.applied_content_set
            }))
        }
        "instances.list" => {
            let instances = theseus::instance::list().await?;
            let value = serde_json::to_value(instances).context("serializing Theseus instance list")?;
            normalize_instance_collection(value)
        }
        "instances.rename" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let name = request.params.get("name").and_then(Value::as_str)
                .context("name is required")?;
            if name.trim().is_empty() || name.len() > 80 {
                bail!("instance name must be between 1 and 80 characters");
            }
            let updated = theseus::instance::rename(instance_id, name.trim()).await?;
            serde_json::to_value(updated).context("serializing renamed Theseus instance")
        }
        "instances.settings.update" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let mut patch = request.params.get("patch").cloned()
                .context("settings patch is required")?;
            let launch = patch.get_mut("launch_overrides")
                .and_then(Value::as_object_mut)
                .context("launch_overrides must be an object")?;

            let clear_java_path = launch.get("java_path")
                .and_then(Value::as_str)
                .is_some_and(|path| path.trim().is_empty());
            if clear_java_path {
                launch.remove("java_path");
            } else if let Some(java_path) = launch.get_mut("java_path") {
                if let Some(path) = java_path.as_str() {
                    let trimmed = path.trim();
                    if trimmed.len() > 4096 || trimmed.contains('\0') {
                        bail!("Java executable path is invalid or too long");
                    }
                    *java_path = Value::String(trimmed.to_owned());
                }
            }

            let clear_memory = launch.get("memory")
                .and_then(Value::as_object)
                .and_then(|memory| memory.get("maximum"))
                .and_then(Value::as_str)
                .is_some_and(|raw| raw.trim().is_empty());
            if let Some(memory) = launch.get_mut("memory").and_then(Value::as_object_mut) {
                if clear_memory {
                    memory.remove("maximum");
                } else if let Some(maximum) = memory.get_mut("maximum") {
                    let value = match maximum {
                        Value::String(raw) => raw.parse::<u32>()
                            .context("maximum memory must be a whole number of MiB")?,
                        Value::Number(raw) => raw.as_u64()
                            .and_then(|value| u32::try_from(value).ok())
                            .context("maximum memory must be a whole number of MiB")?,
                        _ => bail!("maximum memory must be a whole number of MiB"),
                    };
                    if !(512..=65536).contains(&value) {
                        bail!("maximum memory must be between 512 and 65536 MiB");
                    }
                    *maximum = json!(value);
                }
            }
            let remove_memory = launch.get("memory")
                .and_then(Value::as_object)
                .is_some_and(|memory| memory.is_empty());
            if remove_memory {
                launch.remove("memory");
            }

            let leave_fullscreen_unchanged = launch.get("force_fullscreen")
                .and_then(Value::as_str) == Some("unchanged");
            if leave_fullscreen_unchanged {
                launch.remove("force_fullscreen");
            } else if let Some(fullscreen) = launch.get_mut("force_fullscreen") {
                if let Some(raw) = fullscreen.as_str() {
                    *fullscreen = match raw {
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        _ => bail!("fullscreen must be true or false"),
                    };
                }
            }

            let updated = theseus::instance::edit_settings(instance_id, patch).await?;
            serde_json::to_value(updated).context("serializing updated Theseus instance settings")
        }
        "instances.remove" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            theseus::instance::remove(instance_id).await?;
            Ok(json!({"removed": true, "instance_id": instance_id}))
        }
        "instances.duplicate" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let name = request.params.get("name").and_then(Value::as_str)
                .map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned);
            let job = theseus::install::duplicate_instance(instance_id.to_owned(), name, None).await?;
            serde_json::to_value(job).context("serializing Theseus duplicate job")
        }
        "instances.path" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let path = theseus::instance::get_full_path(instance_id).await?;
            Ok(json!({"path": path.to_string_lossy()}))
        }
        "instances.launch" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let process = theseus::instance::run(instance_id, theseus::instance::QuickPlayType::None).await?;
            serde_json::to_value(process).context("serializing launched process metadata")
        }
        "instances.stop" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            theseus::instance::kill(instance_id).await?;
            Ok(json!({"stopped": true, "instance_id": instance_id}))
        }
        "processes.list" => {
            let processes = theseus::process::get_all().await?;
            serde_json::to_value(processes).context("serializing Theseus process list")
        }
        "processes.kill" => {
            let process_id = request.params.get("process_id").and_then(Value::as_str)
                .context("process_id must be a UUID string")?;
            let process_id = Uuid::parse_str(process_id)?;
            theseus::process::kill(process_id).await?;
            Ok(json!({"stopped": true, "process_id": process_id}))
        }
        "auth.begin_login" => {
            let flow = theseus::minecraft_auth::begin_login().await?;
            serde_json::to_value(flow).context("serializing Microsoft login flow")
        }
        "auth.finish_login" => {
            let code = request.params.get("code").and_then(Value::as_str)
                .context("authorization code is required")?;
            let flow = serde_json::from_value(request.params.get("flow")
                .cloned().context("login flow is required")?)?;
            let credentials = theseus::minecraft_auth::finish_login(code, flow).await?;
            Ok(json!({
                "uuid": credentials.offline_profile.id,
                "name": credentials.offline_profile.name,
                "active": credentials.active
            }))
        }
        "auth.device_begin" => Ok(theseus::minecraft_auth::device_login_begin().await?),
        "auth.device_poll" => {
            let code = request.params.get("device_code").and_then(Value::as_str)
                .context("device_code is required")?;
            Ok(match theseus::minecraft_auth::device_login_poll(code).await? {
                Ok(credentials) => json!({
                    "signed_in": true,
                    "uuid": credentials.offline_profile.id,
                    "name": credentials.offline_profile.name
                }),
                Err(error) => json!({"signed_in": false, "error": error}),
            })
        }
        "auth.launch_session" => {
            theseus::minecraft_auth::launch_session().await?
                .context("no active Microsoft Minecraft account; sign in first")
        }
        "auth.users" => {
            let users = theseus::minecraft_auth::users().await?;
            let users = users.into_iter().map(|credentials| json!({
                "uuid": credentials.offline_profile.id,
                "name": credentials.offline_profile.name,
                "active": credentials.active
            })).collect::<Vec<_>>();
            Ok(json!({"users": users}))
        }
        "auth.default_user" => {
            let user = theseus::minecraft_auth::get_default_user().await?;
            Ok(json!({"uuid": user}))
        }
        "auth.set_default_user" => {
            let user = request.params.get("uuid").and_then(Value::as_str)
                .context("uuid is required")?;
            let user = Uuid::parse_str(user)?;
            theseus::minecraft_auth::set_default_user(user).await?;
            Ok(json!({"uuid": user, "active": true}))
        }
        "auth.remove_user" => {
            let user = request.params.get("uuid").and_then(Value::as_str)
                .context("uuid is required")?;
            let user = Uuid::parse_str(user)?;
            theseus::minecraft_auth::remove_user(user).await?;
            Ok(json!({"uuid": user, "removed": true}))
        }
        "instances.content.list" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let items = theseus::instance::get_content_items(instance_id, None).await?;
            serde_json::to_value(items).context("serializing Theseus content inventory")
        }
        "instances.content.toggle" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let project_path = request.params.get("project_path").and_then(Value::as_str)
                .context("project_path is required")?;
            let enabled = request.params.get("enabled").and_then(Value::as_bool)
                .context("enabled must be a boolean")?;
            let path = theseus::instance::toggle_disable_project(instance_id, project_path, Some(enabled)).await?;
            Ok(json!({"project_path": path, "enabled": enabled}))
        }
        "instances.content.remove" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let project_path = request.params.get("project_path").and_then(Value::as_str)
                .context("project_path is required")?;
            theseus::instance::remove_project(instance_id, project_path).await?;
            Ok(json!({"removed": true, "project_path": project_path}))
        }
        "instances.content.preview_install" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let raw_install_request = request.params.get("install_request")
                .cloned().context("install_request is required")?;
            if raw_install_request.get("content_type").and_then(Value::as_str) != Some("mod") {
                bail!("only Modrinth mods can be previewed through this operation");
            }
            let install_request: theseus::instance::InstallProjectWithDependenciesRequest =
                serde_json::from_value(raw_install_request.clone())?;
            let plan = theseus::instance::preview_install_project_with_dependencies(
                instance_id,
                install_request,
            ).await?;
            let plan = serde_json::to_value(plan)
                .context("serializing non-mutating mod installation preview")?;
            let key = content_preview_key(instance_id, &raw_install_request)?;
            let expires_at = unix_time_seconds().saturating_add(600);
            {
                let mut pending = PENDING_CONTENT_PREVIEWS.lock().await;
                pending.retain(|_, preview| preview.expires_at > unix_time_seconds());
                pending.insert(key, PendingContentPreview {
                    expires_at,
                    plan: plan.clone(),
                });
            }
            Ok(json!({
                "plan": plan,
                "approval_required": true,
                "approval_expires_at": expires_at
            }))
        }
        "instances.content.install" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let raw_install_request = request.params.get("install_request")
                .cloned().context("install_request is required")?;
            if raw_install_request.get("content_type").and_then(Value::as_str) != Some("mod") {
                bail!("only Modrinth mods can be added through this operation");
            }
            let key = content_preview_key(instance_id, &raw_install_request)?;
            let approved = {
                let mut pending = PENDING_CONTENT_PREVIEWS.lock().await;
                pending.remove(&key)
                    .context("preview this exact mod installation and review its dependency plan before applying it")?
            };
            if approved.expires_at <= unix_time_seconds() {
                bail!("the mod installation preview expired; preview it again before applying");
            }
            let preview_request: theseus::instance::InstallProjectWithDependenciesRequest =
                serde_json::from_value(raw_install_request.clone())?;
            let current_plan = theseus::instance::preview_install_project_with_dependencies(
                instance_id,
                preview_request,
            ).await?;
            let current_plan = serde_json::to_value(current_plan)
                .context("serializing current mod installation plan")?;
            if current_plan != approved.plan {
                bail!("the dependency plan changed after preview; review a fresh preview before applying");
            }
            let install_request: theseus::instance::InstallProjectWithDependenciesRequest =
                serde_json::from_value(raw_install_request)?;
            let plan = theseus::instance::install_project_with_dependencies(
                instance_id,
                install_request,
            ).await?;
            serde_json::to_value(plan).context("serializing approved mod installation plan")
        }
        "instances.linked_modpack_info" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            let info = theseus::instance::get_linked_modpack_info(instance_id, Some(theseus::data::CacheBehaviour::Bypass)).await?;
            serde_json::to_value(info).context("serializing linked modpack update information")
        }
        "packs.preview_update" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            preview_modpack_update(instance_id).await
        }
        "packs.apply_update" => {
            let instance_id = request.params.get("instance_id").and_then(Value::as_str)
                .context("instance_id is required")?;
            apply_previewed_modpack_update(instance_id).await
        }
        "packs.preview" => {
            let location: theseus::pack::install_from::CreatePackLocation =
                serde_json::from_value(request.params.get("location")
                    .cloned().context("missing pack location")?)?;
            let preview = theseus::pack::install_from::get_instance_from_pack(location).await?;
            serde_json::to_value(preview).context("serializing Theseus modpack preview")
        }
        "packs.install_modrinth" => {
            let location: theseus::pack::install_from::CreatePackLocation =
                serde_json::from_value(request.params.get("location")
                    .cloned().context("missing pack location")?)?;
            let post_install_edit = request.params.get("post_install_edit")
                .cloned().filter(|value| !value.is_null())
                .map(serde_json::from_value).transpose()?;
            let job = theseus::install::create_modpack_instance(location, post_install_edit).await?;
            serde_json::to_value(job).context("serializing Theseus install job")
        }
        "jobs.list" => {
            let include_finished = request.params.get("include_finished")
                .and_then(Value::as_bool).unwrap_or(true);
            let jobs = theseus::install::list_jobs(include_finished).await?;
            serde_json::to_value(jobs).context("serializing Theseus install jobs")
        }
        "jobs.get" => {
            let id = parse_job_id(&request.params)?;
            let job = theseus::install::get_job(id).await?;
            serde_json::to_value(job).context("serializing Theseus install job")
        }
        "jobs.cancel" => {
            let id = parse_job_id(&request.params)?;
            let job = theseus::install::cancel_job(id).await?;
            serde_json::to_value(job).context("serializing canceled install job")
        }
        "jobs.pause" => {
            let id = parse_job_id(&request.params)?;
            let job = theseus::install::pause_job(id).await?;
            serde_json::to_value(job).context("serializing paused install job")
        }
        "jobs.resume" => {
            let id = parse_job_id(&request.params)?;
            let job = theseus::install::resume_job(id).await?;
            serde_json::to_value(job).context("serializing resumed install job")
        }
        "jobs.retry" => {
            let id = parse_job_id(&request.params)?;
            let job = theseus::install::retry_job(id).await?;
            serde_json::to_value(job).context("serializing retried install job")
        }
        other => bail!("unsupported runtime method: {other}"),
    }
}

fn parse_job_id(params: &Value) -> Result<Uuid> {
    let raw = params.get("job_id").and_then(Value::as_str)
        .context("job_id must be a UUID string")?;
    Ok(Uuid::parse_str(raw)?)
}

fn unix_time_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs()).unwrap_or_default()
}

async fn has_live_pending_approvals() -> bool {
    let now = unix_time_seconds();
    let mut content_previews = PENDING_CONTENT_PREVIEWS.lock().await;
    content_previews.retain(|_, preview| preview.expires_at > now);
    let has_content_preview = !content_previews.is_empty();
    drop(content_previews);

    let mut pack_previews = PENDING_PACK_UPDATE_PREVIEWS.lock().await;
    pack_previews.retain(|_, preview| preview.expires_at > now);
    has_content_preview || !pack_previews.is_empty()
}

struct ConnectionGuard(Arc<AtomicUsize>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn handle_connection(stream: UnixStream, active: Arc<AtomicUsize>) -> Result<()> {
    let _connection = ConnectionGuard(active);
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut line = Vec::new();
        let mut complete = false;
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                break;
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(available.len(), |index| index + 1);
            if line.len().saturating_add(count) > MAX_REQUEST_BYTES + 1 {
                bail!("runtime request exceeds size limit");
            }
            line.extend_from_slice(&available[..count]);
            reader.consume(count);
            if newline.is_some() {
                complete = true;
                break;
            }
        }
        if line.is_empty() {
            break;
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let parsed = serde_json::from_slice::<Request>(&line);
        let response = match parsed {
            Ok(request) => {
                let id = request.id.clone();
                match dispatch(request).await {
                    Ok(result) => Response { id, result: Some(result), error: None },
                    Err(error) => Response { id, result: None, error: Some(format!("{error:#}")) },
                }
            }
            Err(error) => Response {
                id: Value::Null,
                result: None,
                error: Some(format!("invalid runtime request: {error}")),
            },
        };
        let mut encoded = serde_json::to_vec(&response)?;
        encoded.push(b'\n');
        write.write_all(&encoded).await?;
        write.flush().await?;
        if !complete {
            break;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let socket = socket_path()?;
    prepare_socket(&socket)?;
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("binding runtime socket {}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;

    // Bind before expensive initialisation so concurrent module requests see
    // the live socket and do not launch competing Theseus processes.
    let initialization = async {
        theseus::install_crypto_provider();
        theseus::EventState::init().await.context("initializing Theseus event state")?;
        theseus::State::init(APP_IDENTIFIER.to_owned()).await.context("initializing Theseus state")?;
        Ok::<(), anyhow::Error>(())
    };
    if let Err(error) = initialization.await {
        let _ = fs::remove_file(&socket);
        return Err(error);
    }

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let active_connections = Arc::new(AtomicUsize::new(0));
    let last_activity = Arc::new(AtomicU64::new(unix_time_seconds()));
    let mut idle_check = tokio::time::interval(std::time::Duration::from_secs(10));
    idle_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _peer) = accepted?;
                last_activity.store(unix_time_seconds(), Ordering::Relaxed);
                active_connections.fetch_add(1, Ordering::Relaxed);
                let active = Arc::clone(&active_connections);
                tokio::spawn(async move {
                    if let Err(error) = handle_connection(stream, active).await {
                        eprintln!("Theseus runtime connection error: {error:#}");
                    }
                });
            }
            _ = idle_check.tick() => {
                let idle_for = unix_time_seconds().saturating_sub(last_activity.load(Ordering::Relaxed));
                if idle_for >= 60 && active_connections.load(Ordering::Relaxed) == 0
                    && !has_live_pending_approvals().await
                {
                    let (jobs, processes) = tokio::join!(
                        theseus::install::list_jobs(false),
                        theseus::process::get_all()
                    );
                    if let (Ok(jobs), Ok(processes)) = (jobs, processes)
                        && jobs.is_empty()
                        && processes.is_empty()
                    {
                        break;
                    }
                }
            }
            _ = &mut shutdown => break,
        }
    }

    let _ = fs::remove_file(&socket);
    Ok(())
}


#[cfg(test)]
mod socket_path_tests {
    use super::*;

    #[test]
    fn overlong_configured_socket_uses_a_short_private_fallback() {
        let uid = fs::metadata("/proc/self").unwrap().uid();
        let long_path = PathBuf::from(format!("/tmp/{}", "long-directory-name/".repeat(12)))
            .join("runtime.sock");
        assert!(long_path.as_os_str().as_encoded_bytes().len() > 100);

        let selected = select_socket_path(Some(long_path), uid).unwrap();

        assert!(selected.is_absolute());
        assert!(selected.as_os_str().as_encoded_bytes().len() <= 100);
    }
}

#[cfg(test)]
mod update_preview_tests {
    use super::*;

    fn snapshot(
        version_id: &str,
        dependencies: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> PackManifestSnapshot {
        PackManifestSnapshot {
            name: "Test Pack".into(),
            version_id: version_id.into(),
            dependencies: dependencies.iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            files: files.iter()
                .map(|(path, hash)| ((*path).to_owned(), (*hash).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn update_diff_reports_added_removed_changed_and_loader_changes() {
        let current = snapshot(
            "v1",
            &[("minecraft", "1.20.1"), ("fabric-loader", "0.15.0")],
            &[
                ("mods/keep.jar", "same"),
                ("mods/replace.jar", "old"),
                ("mods/remove.jar", "gone"),
                ("config/example.json", "sha256:old"),
            ],
        );
        let target = snapshot(
            "v2",
            &[("minecraft", "1.20.1"), ("fabric-loader", "0.16.0")],
            &[
                ("mods/keep.jar", "same"),
                ("mods/replace.jar", "new"),
                ("mods/add.jar", "new-file"),
                ("config/example.json", "sha256:new"),
            ],
        );

        let diff = compare_pack_manifests(&current, &target);
        assert_eq!(diff["files"]["added_count"], 1);
        assert_eq!(diff["files"]["removed_count"], 1);
        assert_eq!(diff["files"]["changed_count"], 2);
        assert_eq!(diff["dependencies"]["fabric-loader"]["current"], "0.15.0");
        assert_eq!(diff["dependencies"]["fabric-loader"]["target"], "0.16.0");
        assert_eq!(diff["current_pack"]["version_id"], "v1");
        assert_eq!(diff["target_pack"]["version_id"], "v2");
    }

    #[test]
    fn update_approval_rejects_expired_or_changed_versions_and_diffs() {
        let approved = PendingPackUpdatePreview {
            expires_at: 100,
            current_version_id: "v1".into(),
            target_version_id: "v2".into(),
            diff: json!({"files": {"added_count": 1}}),
        };
        assert!(pack_update_approval_matches(
            &approved, "v1", "v2", &json!({"files": {"added_count": 1}}), 99
        ));
        assert!(!pack_update_approval_matches(
            &approved, "v1", "v2", &json!({"files": {"added_count": 1}}), 100
        ));
        assert!(!pack_update_approval_matches(
            &approved, "changed", "v2", &json!({"files": {"added_count": 1}}), 99
        ));
        assert!(!pack_update_approval_matches(
            &approved, "v1", "v2", &json!({"files": {"added_count": 2}}), 99
        ));
    }

    #[test]
    fn identical_pack_manifests_produce_empty_diff() {
        let current = snapshot(
            "v1",
            &[("minecraft", "1.20.1")],
            &[("mods/one.jar", "hash")],
        );
        let target = snapshot(
            "v2",
            &[("minecraft", "1.20.1")],
            &[("mods/one.jar", "hash")],
        );
        let diff = compare_pack_manifests(&current, &target);
        assert_eq!(diff["files"]["added_count"], 0);
        assert_eq!(diff["files"]["removed_count"], 0);
        assert_eq!(diff["files"]["changed_count"], 0);
        assert!(diff["dependencies"].as_object().unwrap().is_empty());
    }
}


#[cfg(test)]
mod instance_list_shape_tests {
    use super::*;

    #[test]
    fn normalizes_array_wrapped_array_and_keyed_metadata_map() {
        let metadata = json!({"instance":{"id":"instance-1"},"link":{}});
        assert_eq!(normalize_instance_collection(json!([metadata.clone()])).unwrap(), json!([metadata.clone()]));
        assert_eq!(normalize_instance_collection(json!({"instances":[metadata.clone()]})).unwrap(), json!([metadata.clone()]));
        assert_eq!(normalize_instance_collection(json!({"instance-1":metadata.clone()})).unwrap(), json!([metadata]));
    }

    #[test]
    fn rejects_unrecognized_instance_list_values() {
        assert!(normalize_instance_collection(json!({"unexpected":true})).is_err());
        assert!(normalize_instance_collection(Value::Null).is_err());
    }
}

