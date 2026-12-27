use futures_util::stream::{self, StreamExt};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::path::{Component, Path, PathBuf};
use tokio::fs;

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

/// Check only the published modpack release represented by instance metadata.
/// This deliberately does not inspect or update individual mod dependencies.
pub async fn check_modpack_release(
    provider: &str,
    project_id: &str,
    installed_version_id: &str,
    minecraft_version: &str,
    loader: &str,
) -> Result<Value, String> {
    if project_id.is_empty() || project_id.len() > 128
        || installed_version_id.is_empty() || installed_version_id.len() > 128
        || minecraft_version.is_empty() || minecraft_version.len() > 32
    {
        return Err("modpack source metadata is incomplete or invalid".into());
    }
    let client = reqwest::Client::builder()
        .user_agent("Ferrum-Launcher/1.0")
        .https_only(true)
        .build()
        .map_err(|error| error.to_string())?;

    match provider {
        "modrinth" => {
            let url = format!("https://api.modrinth.com/v2/project/{project_id}/version");
            let loaders = if loader.eq_ignore_ascii_case("vanilla") { Vec::<String>::new() } else { vec![loader.to_ascii_lowercase()] };
            let mut request = client.get(url).query(&[("game_versions", format!("[\"{minecraft_version}\"]"))]);
            if !loaders.is_empty() {
                request = request.query(&[("loaders", serde_json::to_string(&loaders).map_err(|error| error.to_string())?)]);
            }
            let response = request.send().await
                .map_err(|error| format!("Modrinth modpack update check failed: {error}"))?
                .error_for_status()
                .map_err(|error| format!("Modrinth modpack update check returned an error: {error}"))?;
            let versions: Vec<Value> = response.json().await
                .map_err(|error| format!("Modrinth returned invalid modpack versions: {error}"))?;
            let latest = versions.iter().find(|version| {
                version.get("version_type").and_then(Value::as_str) == Some("release")
                    && version.get("game_versions").and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(minecraft_version)))
                    && (loaders.is_empty() || version.get("loaders").and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(|item| item.as_str().is_some_and(|value| value.eq_ignore_ascii_case(loader)))))
            });
            let Some(latest) = latest else {
                return Ok(serde_json::json!({"available":false,"status":"No compatible release found"}));
            };
            let version_id = latest.get("id").and_then(Value::as_str)
                .ok_or_else(|| "Modrinth release is missing its version ID".to_owned())?;
            let version_number = latest.get("version_number").and_then(Value::as_str).unwrap_or(version_id);
            Ok(serde_json::json!({
                "available": version_id != installed_version_id,
                "status": if version_id == installed_version_id { "Up to date" } else { "Update available" },
                "version_id": version_id,
                "version": version_number,
                "published_at": latest.get("date_published"),
                "changelog": latest.get("changelog")
            }))
        }
        "curseforge" => {
            if !project_id.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("CurseForge modpack project ID must be numeric".into());
            }
            let api_key = crate::auth::curseforge_api_key()?;
            let mut request = client.get(format!("https://api.curseforge.com/v1/mods/{project_id}/files"))
                .header("x-api-key", api_key)
                .query(&[("gameVersion", minecraft_version), ("pageSize", "50"), ("index", "0")]);
            let loader_type = match loader.to_ascii_lowercase().as_str() {
                "forge" => Some("1"),
                "fabric" => Some("4"),
                "quilt" => Some("5"),
                "neoforge" => Some("6"),
                _ => None,
            };
            if let Some(loader_type) = loader_type {
                request = request.query(&[("modLoaderType", loader_type)]);
            }
            let response = request.send().await
                .map_err(|error| format!("CurseForge modpack update check failed: {error}"))?
                .error_for_status()
                .map_err(|error| format!("CurseForge modpack update check returned an error: {error}"))?;
            let payload: Value = response.json().await
                .map_err(|error| format!("CurseForge returned invalid modpack files: {error}"))?;
            let files = payload.get("data").and_then(Value::as_array)
                .ok_or_else(|| "CurseForge response is missing its file list".to_owned())?;
            let latest = files.iter().find(|file| {
                file.get("releaseType").and_then(Value::as_u64) == Some(1)
                    && file.get("gameVersions").and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(minecraft_version)))
            });
            let Some(latest) = latest else {
                return Ok(serde_json::json!({"available":false,"status":"No compatible release found"}));
            };
            let version_id = latest.get("id").and_then(Value::as_u64)
                .map(|id| id.to_string())
                .ok_or_else(|| "CurseForge release is missing its file ID".to_owned())?;
            let version = latest.get("displayName").and_then(Value::as_str)
                .or_else(|| latest.get("fileName").and_then(Value::as_str)).unwrap_or(&version_id);
            Ok(serde_json::json!({
                "available": version_id != installed_version_id,
                "status": if version_id == installed_version_id { "Up to date" } else { "Update available" },
                "version_id": version_id,
                "version": version,
                "published_at": latest.get("fileDate"),
                "changelog": null
            }))
        }
        _ => Err(format!("unsupported modpack source provider: {provider}")),
    }
}

const MAX_DOWNLOAD: usize = 512 * 1024 * 1024;
static DOWNLOAD_TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);



pub async fn install_modrinth_project<F>(root: &Path, project_slug: &str, instance_name: &str, selected_version: Option<&str>, progress: &mut F) -> Result<Value, String>
where F: FnMut(Value) {

    if project_slug.is_empty() || project_slug.len() > 100 || !project_slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("invalid Modrinth project slug".into());
    }
    // Modrinth titles are display names, not safe instance directory names.
    let instance_name = normalize_modpack_instance_name(instance_name, project_slug)?;
    let client = reqwest::Client::builder().user_agent("Ferrum-Launcher/1.0").build().map_err(|e| e.to_string())?;
    let project: Value = client.get(format!("https://api.modrinth.com/v2/project/{project_slug}")).send().await
        .map_err(|e| format!("could not fetch Modrinth project: {e}"))?.error_for_status()
        .map_err(|e| format!("Modrinth project request failed: {e}"))?.json().await
        .map_err(|e| format!("invalid Modrinth project response: {e}"))?;
    let project_id = project.get("id").and_then(Value::as_str).ok_or_else(|| "Modrinth project ID is missing".to_owned())?;
    let versions: Value = client.get(format!("https://api.modrinth.com/v2/project/{project_id}/version")).send().await
        .map_err(|e| format!("could not fetch modpack versions: {e}"))?.error_for_status()
        .map_err(|e| format!("Modrinth versions request failed: {e}"))?.json().await
        .map_err(|e| format!("invalid Modrinth versions response: {e}"))?;
    let versions = versions.as_array().ok_or_else(|| "Modrinth returned no version list".to_owned())?;
    let version = if let Some(selected) = selected_version {
        if selected.is_empty() || selected.len() > 128 || selected.chars().any(char::is_control) {
            return Err("invalid selected Modrinth version".into());
        }
        versions.iter().find(|v| v.get("id").and_then(Value::as_str) == Some(selected) || v.get("version_number").and_then(Value::as_str) == Some(selected))
            .ok_or_else(|| format!("selected Modrinth version '{selected}' is no longer available"))?
    } else {
        versions.iter().find(|v| v.get("version_type").and_then(Value::as_str) == Some("release"))
            .or_else(|| versions.first()).ok_or_else(|| "this Modrinth modpack has no published versions".to_owned())?
    };
    let files = version.get("files").and_then(Value::as_array).ok_or_else(|| "Modrinth version has no files".to_owned())?;
    let file = files.iter().find(|f| f.get("primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| files.first()).ok_or_else(|| "Modrinth version has no downloadable files".to_owned())?;
    let url = file.get("url").and_then(Value::as_str).filter(|u| u.starts_with("https://")).ok_or_else(|| "Modrinth archive URL is missing or unsafe".to_owned())?;
    if !file.get("filename").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().ends_with(".mrpack") {
        return Err("the selected Modrinth file is not a .mrpack archive".into());
    }
    let size = file.get("size").and_then(Value::as_u64).ok_or_else(|| "Modrinth archive size is missing".to_owned())?;
    if size == 0 || size > MAX_DOWNLOAD as u64 { return Err("Modrinth archive exceeds the download size limit".into()); }
    let hashes = file.get("hashes");
    let sha1 = hashes.and_then(|h| h.get("sha1")).and_then(Value::as_str);
    let sha512 = hashes.and_then(|h| h.get("sha512")).and_then(Value::as_str);
    let version_number = version.get("version_number").and_then(Value::as_str).unwrap_or("latest")
        .chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.').take(64).collect::<String>();
    let source_version_id = version.get("id").and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "selected Modrinth version has no stable version ID".to_owned())?;
    let cache = root.join("cache").join("modpacks");
    fs::create_dir_all(&cache).await.map_err(|e| format!("could not create modpack cache: {e}"))?;
    let archive = cache.join(format!("{project_slug}-{version_number}.mrpack"));
    progress(serde_json::json!({"stage":"Downloading modpack archive","current_file":file.get("filename").and_then(Value::as_str).unwrap_or("modpack.mrpack"),"completed_files":0,"total_files":1,"bytes_received":0,"bytes_total":size}));
    download_mod_file(&client, url, &archive, sha1, sha512, size).await?;
    install_modrinth_pack(root, &archive, &instance_name, progress, Some((project_id, source_version_id))).await
}

pub async fn install_curseforge_project<F>(
    root: &Path, project_id: &str, file_id: &str, instance_name: &str, progress: &mut F,
) -> Result<Value, String>
where F: FnMut(Value) {
    if project_id.is_empty() || project_id.len() > 20 || !project_id.bytes().all(|b| b.is_ascii_digit())
        || file_id.is_empty() || file_id.len() > 20 || !file_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("CurseForge project and file IDs must be numeric".into());
    }
    let instance_name = normalize_modpack_instance_name(instance_name, project_id)?;
    let api_key = crate::auth::curseforge_api_key()?;
    let client = reqwest::Client::builder().user_agent("Ferrum-Launcher/1.0").https_only(true)
        .build().map_err(|error| error.to_string())?;
    let metadata_url = format!("https://api.curseforge.com/v1/mods/{project_id}/files/{file_id}");
    let response = client.get(&metadata_url).header("x-api-key", &api_key).send().await
        .map_err(|error| format!("could not fetch CurseForge modpack file: {error}"))?
        .error_for_status().map_err(|error| format!("CurseForge file lookup failed: {error}"))?;
    let metadata: Value = response.json().await.map_err(|error| format!("invalid CurseForge file response: {error}"))?;
    let data = metadata.get("data").ok_or("CurseForge file response is missing data")?;
    if data.get("id").and_then(Value::as_u64) != file_id.parse::<u64>().ok()
        || data.get("modId").and_then(Value::as_u64) != project_id.parse::<u64>().ok() {
        return Err("CurseForge returned a different project or file than requested".into());
    }
    let filename = data.get("fileName").and_then(Value::as_str).ok_or("CurseForge file name is missing")?;
    if !filename.to_ascii_lowercase().ends_with(".zip") {
        return Err("selected CurseForge file is not a modpack ZIP archive".into());
    }
    let size = data.get("fileLength").and_then(Value::as_u64).ok_or("CurseForge archive size is missing")?;
    if size == 0 || size > MAX_DOWNLOAD as u64 {
        return Err("CurseForge modpack archive exceeds the 512 MiB download limit".into());
    }
    let mut download_url = data.get("downloadUrl").and_then(Value::as_str).map(str::to_owned);
    if download_url.is_none() {
        let endpoint = format!("https://api.curseforge.com/v1/mods/{project_id}/files/{file_id}/download-url");
        let response = client.get(&endpoint).header("x-api-key", &api_key).send().await
            .map_err(|error| format!("could not request CurseForge download URL: {error}"))?
            .error_for_status().map_err(|error| format!("CurseForge download URL request failed: {error}"))?;
        let body: Value = response.json().await.map_err(|error| format!("invalid CurseForge download URL response: {error}"))?;
        download_url = body.get("data").and_then(Value::as_str).map(str::to_owned);
    }
    let download_url = download_url.ok_or("CurseForge did not provide a downloadable archive URL")?;
    let parsed = reqwest::Url::parse(&download_url).map_err(|_| "CurseForge returned an invalid archive URL")?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if parsed.scheme() != "https" || !(host == "forgecdn.net" || host.ends_with(".forgecdn.net")
        || host == "curseforge.com" || host.ends_with(".curseforge.com")) {
        return Err("CurseForge returned an untrusted archive download host".into());
    }
    let sha1 = data.get("hashes").and_then(Value::as_array).into_iter().flatten()
        .find(|hash| hash.get("algo").and_then(Value::as_u64) == Some(1))
        .and_then(|hash| hash.get("value")).and_then(Value::as_str);
    if sha1.is_none() {
        return Err("CurseForge archive metadata does not contain a SHA-1 checksum".into());
    }
    let cache = root.join("cache").join("modpacks");
    fs::create_dir_all(&cache).await.map_err(|error| error.to_string())?;
    let archive = cache.join(format!("curseforge-{project_id}-{file_id}.zip"));
    progress(serde_json::json!({"stage":"Downloading CurseForge modpack archive","current_file":filename,"completed_files":0,"total_files":1,"bytes_total":size}));
    download_mod_file(&client, &download_url, &archive, sha1, None, size).await?;
    progress(serde_json::json!({"stage":"Downloading CurseForge modpack archive","current_file":filename,"completed_files":1,"total_files":1}));
    
    let instances = crate::instances_directory(root)?;
    fs::create_dir_all(&instances).await.map_err(|error| format!("could not create instances directory: {error}"))?;
    let target = instances.join(&instance_name);
    match fs::symlink_metadata(&target).await {
        Ok(_) => return Err("an instance with that name already exists".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect instance destination: {error}")),
    }
    let staging = instances.join(format!(".install-{}-{}", std::process::id(), instance_name));
    match fs::symlink_metadata(&staging).await {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Err("unsafe existing modpack staging path".into()),
        Ok(_) => fs::remove_dir_all(&staging).await.map_err(|error| format!("could not clear old staging directory: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect staging directory: {error}")),
    }
    fs::create_dir(&staging).await.map_err(|error| format!("could not create staging directory: {error}"))?;
    let result = async {
        let imported_project = staging.canonicalize().map_err(|error| error.to_string())?.join(".fme-import");
        progress(serde_json::json!({"stage":"Importing CurseForge pack manifest","completed_files":0,"total_files":1}));
        crate::fme_archive::import_curseforge(&archive, &imported_project, Some(&api_key)).await?;
        let manifest_path = imported_project.join(crate::fme::MANIFEST_FILE);
        let manifest_bytes = fs::read(&manifest_path).await.map_err(|error| format!("could not read imported FME manifest: {error}"))?;
        let manifest_text = std::str::from_utf8(&manifest_bytes).map_err(|_| "imported FME manifest is not UTF-8".to_owned())?;
        let manifest = crate::fme::Manifest::parse(manifest_text).map_err(|issues|
            issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; ")
        )?;
        let loader = match &manifest.minecraft.loader {
            crate::fme::Loader::Vanilla => "vanilla",
            crate::fme::Loader::NeoForge => "neoforge",
            crate::fme::Loader::Fabric => "fabric",
            crate::fme::Loader::Quilt => "quilt",
            crate::fme::Loader::Forge => "forge",
        }.to_owned();
        let loader_version = manifest.minecraft.loader_version.clone();
        let game_dir = staging.join(".minecraft");
        progress(serde_json::json!({"stage":"Installing Minecraft runtime","completed_files":0,"total_files":1}));
        crate::installer::install_vanilla(&game_dir, &root.join("cache").join("minecraft-shared"), &manifest.minecraft.version, &manifest.minecraft.version, progress).await?;
        progress(serde_json::json!({"stage":"Installing Minecraft runtime","completed_files":1,"total_files":1}));
        progress(serde_json::json!({"stage":format!("Installing {loader} mod loader"),"completed_files":0,"total_files":1}));
        let version_id = crate::loaders::install_loader(&game_dir, &loader, loader_version.as_deref(), &manifest.minecraft.version).await?;
        progress(serde_json::json!({"stage":format!("Installing {loader} mod loader"),"completed_files":1,"total_files":1}));
        copy_fme_instance_overrides(&imported_project, &game_dir)?;
        fs::copy(&manifest_path, game_dir.join(crate::fme::MANIFEST_FILE)).await
            .map_err(|error| format!("could not publish instance FME manifest: {error}"))?;
        let manifest = crate::fme::Manifest::parse(std::str::from_utf8(&fs::read(game_dir.join(crate::fme::MANIFEST_FILE)).await.map_err(|e| e.to_string())?)
            .map_err(|_| "instance FME manifest is not UTF-8".to_owned())?).map_err(|issues|
                issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message)).collect::<Vec<_>>().join("; ")
            )?;
        progress(serde_json::json!({"stage":"Resolving FME dependencies","completed_files":0,"total_files":1}));
        let (expanded_manifest, resolution) = crate::fme_resolver::resolve_manifest_with_dependencies_and_key(&manifest, Some(&api_key)).await
            .map_err(|error| format!("FME dependency resolution failed: {error}"))?;
        let expanded_text = toml::to_string_pretty(&expanded_manifest).map_err(|error| error.to_string())?;
        let manifest_path = game_dir.join(crate::fme::MANIFEST_FILE);
        fs::write(&manifest_path, expanded_text.as_bytes()).await.map_err(|error| error.to_string())?;
        let manifest_bytes = fs::read(&manifest_path).await.map_err(|error| error.to_string())?;
        progress(serde_json::json!({"stage":"Downloading and verifying FME mods","completed_files":0,"total_files":expanded_manifest.mods.len()}));
        let lock = crate::fme_resolver::download_and_lock(&expanded_manifest, &manifest_bytes, &resolution, &game_dir).await
            .map_err(|error| format!("FME mod installation failed: {error}"))?;
        progress(serde_json::json!({"stage":"FME mod installation complete","completed_files":lock.entries.len(),"total_files":lock.entries.len()}));
        fs::remove_dir_all(&imported_project).await.map_err(|error| format!("could not clean temporary FME import project: {error}"))?;
        let metadata = serde_json::json!({
            "name":instance_name,"pack_name":manifest.pack.name,"pack_version":manifest.pack.version,
            "mc_version":manifest.minecraft.version,"loader":loader,"loader_version":loader_version,
            "version_id":version_id,"game_directory":".minecraft","project":project_id,
            "source_version":file_id,"source_provider":"curseforge","icon_url":null,"modpack_engine":"fme",
            "launch":{"java_path":"","memory_mb":null,"min_memory_mb":null,"jvm_args":"","game_args":""},
            "pack_files":[]
        });
        fs::write(staging.join("instance.json"), serde_json::to_vec_pretty(&metadata).map_err(|error| error.to_string())?)
            .await.map_err(|error| format!("could not write instance metadata: {error}"))?;
        fs::rename(&staging, &target).await.map_err(|error| format!("could not publish modpack instance: {error}"))?;
        Ok::<Value, String>(serde_json::json!({
            "instance":instance_name,"modpack":manifest.pack.name,"minecraft_version":manifest.minecraft.version,
            "loader":loader,"loader_version":loader_version,"version_id":version_id,"modpack_engine":"fme",
            "managed_mod_count":expanded_manifest.mods.len(),"verified_file_count":lock.entries.len(),"installed":true
        }))
    }.await;
    if result.is_err() { let _ = fs::remove_dir_all(&staging).await; }
    result
}

/// Install a local CurseForge manifest ZIP as a Ferrum-native Minecraft instance.
pub async fn install_curseforge_archive<F>(
    root: &Path,
    archive_path: &Path,
    instance_name: &str,
    progress: &mut F,
) -> Result<Value, String>
where
    F: FnMut(Value),
{
    if instance_name.trim().is_empty() || instance_name.len() > 100
        || instance_name != instance_name.trim()
        || instance_name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err("invalid instance name".into());
    }
    if archive_path.extension().and_then(|value| value.to_str())
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("zip")) {
        return Err("selected CurseForge archive must be a .zip file".into());
    }
    let api_key = crate::auth::curseforge_api_key()?;
    let instances = crate::instances_directory(root)?;
    fs::create_dir_all(&instances).await
        .map_err(|error| format!("could not create instances directory: {error}"))?;
    let target = instances.join(instance_name);
    match fs::symlink_metadata(&target).await {
        Ok(_) => return Err("an instance with that name already exists".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect instance destination: {error}")),
    }
    let staging = instances.join(format!(
        ".install-curseforge-local-{}-{}",
        std::process::id(),
        DOWNLOAD_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir(&staging).await
        .map_err(|error| format!("could not create CurseForge staging directory: {error}"))?;

    let result = async {
        let imported_project = staging.canonicalize().await
            .map_err(|error| format!("could not resolve staging directory: {error}"))?
            .join(".fme-import");
        progress(serde_json::json!({"stage":"Importing local CurseForge archive","completed_files":0,"total_files":1}));
        crate::fme_archive::import_curseforge(archive_path, &imported_project, Some(&api_key)).await?;
        let manifest_path = imported_project.join(crate::fme::MANIFEST_FILE);
        let manifest_bytes = fs::read(&manifest_path).await
            .map_err(|error| format!("could not read imported FME manifest: {error}"))?;
        let manifest_text = std::str::from_utf8(&manifest_bytes)
            .map_err(|_| "imported FME manifest is not UTF-8".to_owned())?;
        let mut manifest = crate::fme::Manifest::parse(manifest_text).map_err(|issues|
            issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
                .collect::<Vec<_>>().join("; ")
        )?;
        manifest.mods.retain(|dependency|
            !matches!(&dependency.side, crate::fme::ModSide::Server)
        );
        let loader = match &manifest.minecraft.loader {
            crate::fme::Loader::Vanilla => "vanilla",
            crate::fme::Loader::NeoForge => "neoforge",
            crate::fme::Loader::Fabric => "fabric",
            crate::fme::Loader::Quilt => "quilt",
            crate::fme::Loader::Forge => "forge",
        }.to_owned();
        let loader_version = manifest.minecraft.loader_version.clone();
        let game_dir = staging.join(".minecraft");
        progress(serde_json::json!({"stage":"Installing Minecraft runtime","completed_files":0,"total_files":1}));
        crate::installer::install_vanilla(
            &game_dir,
            &root.join("cache").join("minecraft-shared"),
            &manifest.minecraft.version,
            &manifest.minecraft.version,
            progress,
        ).await?;
        progress(serde_json::json!({"stage":"Installing Minecraft runtime","completed_files":1,"total_files":1}));
        progress(serde_json::json!({"stage":format!("Installing {loader} mod loader"),"completed_files":0,"total_files":1}));
        let version_id = crate::loaders::install_loader(
            &game_dir, &loader, loader_version.as_deref(), &manifest.minecraft.version
        ).await?;
        progress(serde_json::json!({"stage":format!("Installing {loader} mod loader"),"completed_files":1,"total_files":1}));
        copy_fme_instance_overrides(&imported_project, &game_dir)
            .map_err(|error| format!("could not apply CurseForge overrides: {error}"))?;
        let fme_manifest_path = game_dir.join(crate::fme::MANIFEST_FILE);
        let imported_text = toml::to_string_pretty(&manifest)
            .map_err(|error| format!("could not serialize imported FME manifest: {error}"))?;
        fs::write(&fme_manifest_path, imported_text.as_bytes()).await
            .map_err(|error| format!("could not publish instance FME manifest: {error}"))?;

        progress(serde_json::json!({"stage":"Resolving CurseForge dependencies","completed_files":0,"total_files":1}));
        let (expanded_manifest, resolution) =
            crate::fme_resolver::resolve_manifest_with_dependencies_and_key(&manifest, Some(&api_key)).await
                .map_err(|error| format!("FME dependency resolution failed: {error}"))?;
        let expanded_text = toml::to_string_pretty(&expanded_manifest)
            .map_err(|error| format!("could not serialize resolved FME manifest: {error}"))?;
        fs::write(&fme_manifest_path, expanded_text.as_bytes()).await
            .map_err(|error| format!("could not write resolved FME manifest: {error}"))?;
        let resolved_bytes = fs::read(&fme_manifest_path).await
            .map_err(|error| format!("could not read resolved FME manifest: {error}"))?;

        progress(serde_json::json!({"stage":"Downloading and verifying CurseForge mods","completed_files":0,"total_files":expanded_manifest.mods.len()}));
        let lock = crate::fme_resolver::download_and_lock(
            &expanded_manifest, &resolved_bytes, &resolution, &game_dir
        ).await.map_err(|error| format!("FME mod installation failed: {error}"))?;
        progress(serde_json::json!({"stage":"CurseForge mod installation complete","completed_files":lock.entries.len(),"total_files":lock.entries.len()}));
        fs::remove_dir_all(&imported_project).await
            .map_err(|error| format!("could not clean temporary import project: {error}"))?;

        let metadata = serde_json::json!({
            "name":instance_name,
            "pack_name":manifest.pack.name,
            "pack_version":manifest.pack.version,
            "mc_version":manifest.minecraft.version,
            "loader":loader,
            "loader_version":loader_version,
            "version_id":version_id,
            "game_directory":".minecraft",
            "project":null,
            "source_version":null,
            "source_provider":"curseforge-archive",
            "icon_url":null,
            "modpack_engine":"fme",
            "launch":{"java_path":"","memory_mb":null,"min_memory_mb":null,"jvm_args":"","game_args":""},
            "pack_files":[]
        });
        fs::write(staging.join("instance.json"), serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?)
            .await.map_err(|error| format!("could not write instance metadata: {error}"))?;
        fs::rename(&staging, &target).await
            .map_err(|error| format!("could not publish CurseForge instance: {error}"))?;
        Ok::<Value, String>(serde_json::json!({
            "instance":instance_name,
            "modpack":manifest.pack.name,
            "minecraft_version":manifest.minecraft.version,
            "loader":loader,
            "loader_version":loader_version,
            "version_id":version_id,
            "modpack_engine":"fme",
            "managed_mod_count":expanded_manifest.mods.len(),
            "verified_file_count":lock.entries.len(),
            "installed":true
        }))
    }.await;

    if result.is_err() {
        let _ = fs::remove_dir_all(&staging).await;
    }
    result
}

fn normalize_modpack_instance_name(title: &str, slug: &str) -> Result<String, String> {
    let mut normalized = String::with_capacity(title.len().min(100));
    let mut pending_separator = false;
    for character in title.trim().chars() {
        if character.is_control() || character.is_whitespace() || matches!(character, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
            pending_separator = true;
            continue;
        }
        if pending_separator && !normalized.is_empty() {
            normalized.push('-');
        }
        pending_separator = false;
        normalized.push(character);
        if normalized.len() >= 96 {
            break;
        }
    }
    let normalized = normalized.trim().trim_end_matches(['.', ' ']).to_owned();
    let mut normalized = if normalized.is_empty() { slug.to_owned() } else { normalized };
    let reserved = normalized.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(reserved.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9") {
        normalized.insert_str(0, "Modpack-");
    }
    if normalized.len() > 100 {
        normalized.truncate(100);
    }
    if normalized.is_empty() || normalized == "." || normalized == ".." {
        return Err("could not derive a safe instance name from the modpack title".into());
    }
    Ok(normalized)
}

pub async fn install_modrinth_pack<F>(root: &Path, archive_path: &Path, instance_name: &str, progress: &mut F, source: Option<(&str, &str)>) -> Result<Value, String>
where F: FnMut(Value) {
    if instance_name.trim().is_empty() || instance_name.len() > 100
        || instance_name != instance_name.trim()
        || instance_name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err("invalid instance name".into());
    }
    let manifest = crate::mrpack::load_manifest(archive_path)?;
    let (loader, loader_version) = crate::mrpack::loader_info(&manifest.dependencies)?;
    let instances = crate::instances_directory(root)?;
    fs::create_dir_all(&instances).await.map_err(|e| format!("could not create instances directory: {e}"))?;
    let target = instances.join(instance_name);
    if fs::symlink_metadata(&target).await.is_ok() {
        return Err("an instance with that name already exists".into());
    }
    let staging = instances.join(format!(".install-{}-{}", std::process::id(), instance_name));
    if fs::symlink_metadata(&staging).await.is_ok() { fs::remove_dir_all(&staging).await.map_err(|e| format!("could not clear old staging directory: {e}"))?; }
    fs::create_dir_all(&staging).await.map_err(|e| format!("could not create staging directory: {e}"))?;
    let result = async {
        let game_dir = staging.join(".minecraft");
        progress(serde_json::json!({"stage":"Installing Minecraft runtime","completed_files":0,"total_files":1}));
        crate::installer::install_vanilla(&game_dir, &root.join("cache").join("minecraft-shared"), &manifest.dependencies.minecraft, &manifest.dependencies.minecraft, progress).await?;
        progress(serde_json::json!({"stage":"Installing Minecraft runtime","completed_files":1,"total_files":1}));
        progress(serde_json::json!({"stage":format!("Installing {} mod loader", loader),"completed_files":0,"total_files":1}));
        let version_id = crate::loaders::install_loader(
            &game_dir,
            &loader,
            loader_version.as_deref(),
            &manifest.dependencies.minecraft,
        ).await?;
        progress(serde_json::json!({"stage":format!("Installing {} mod loader", loader),"completed_files":1,"total_files":1}));
        progress(serde_json::json!({"stage":"Importing native FME project","completed_files":0,"total_files":1}));
        let imported_project = staging.canonicalize()
            .map_err(|e| format!("could not resolve instance staging directory: {e}"))?
            .join(".fme-import");
        let _import_summary = crate::fme_archive::import_mrpack(archive_path, &imported_project).await?;
        let imported_manifest_path = imported_project.join(crate::fme::MANIFEST_FILE);
        let imported_manifest_bytes = std::fs::read(&imported_manifest_path)
            .map_err(|e| format!("could not read imported FME manifest: {e}"))?;
        let imported_manifest_text = std::str::from_utf8(&imported_manifest_bytes)
            .map_err(|_| "imported FME manifest is not UTF-8".to_owned())?;
        let mut imported_manifest = crate::fme::Manifest::parse(imported_manifest_text).map_err(|issues|
            issues.into_iter().map(|issue| format!("{}: {}", issue.field, issue.message))
                .collect::<Vec<_>>().join("; ")
        )?;
        // This is a client instance: server-only dependencies must not be installed here.
        imported_manifest.mods.retain(|dependency|
            !matches!(&dependency.side, crate::fme::ModSide::Server)
        );

        // Place shared and client overrides into the actual game directory. Server-only
        // overrides are retained by standalone FME projects but are not applied to clients.
        copy_fme_instance_overrides(&imported_project, &game_dir)
            .map_err(|e| format!("could not apply FME modpack overrides: {e}"))?;
        std::fs::copy(&imported_manifest_path, game_dir.join(crate::fme::MANIFEST_FILE))
            .map_err(|e| format!("could not publish instance FME manifest: {e}"))?;

        progress(serde_json::json!({"stage":"Resolving FME dependencies","completed_files":0,"total_files":1}));
        let (expanded_manifest, resolution) = crate::fme_resolver::resolve_manifest_with_dependencies_and_key(
            &imported_manifest, None
        ).await.map_err(|e| format!("FME dependency resolution failed: {e}"))?;
        let expanded_text = toml::to_string_pretty(&expanded_manifest)
            .map_err(|e| format!("could not serialise resolved FME manifest: {e}"))?;
        let manifest_path = game_dir.join(crate::fme::MANIFEST_FILE);
        std::fs::write(&manifest_path, expanded_text.as_bytes())
            .map_err(|e| format!("could not write resolved instance FME manifest: {e}"))?;
        let manifest_bytes = std::fs::read(&manifest_path).map_err(|e| e.to_string())?;

        progress(serde_json::json!({"stage":"Downloading and verifying FME mods","completed_files":0,"total_files":expanded_manifest.mods.len()}));
        let lock = crate::fme_resolver::download_and_lock(
            &expanded_manifest, &manifest_bytes, &resolution, &game_dir
        ).await.map_err(|e| format!("FME mod installation failed: {e}"))?;
        progress(serde_json::json!({"stage":"FME mod installation complete","completed_files":lock.entries.len(),"total_files":lock.entries.len()}));
        fs::remove_dir_all(&imported_project).await
            .map_err(|e| format!("could not clean temporary FME import project: {e}"))?;

        let metadata = serde_json::json!({
            "name": instance_name, "pack_name": manifest.name, "pack_version": manifest.version_id,
            "mc_version": manifest.dependencies.minecraft, "loader": loader, "loader_version": loader_version,
            "version_id": version_id, "game_directory": ".minecraft",
            "project": source.map(|(project_id, _)| project_id),
            "source_version": source.map(|(_, version_id)| version_id),
            "source_provider": source.map(|_| "modrinth"),
            "icon_url": null, "modpack_engine": "fme",
            "launch": { "java_path": "", "memory_mb": null, "min_memory_mb": null, "jvm_args": "", "game_args": "" },
            "pack_files": []
        });
        let metadata_path = staging.join("instance.json");
        fs::write(&metadata_path, serde_json::to_vec_pretty(&metadata).map_err(|e| e.to_string())?)
            .await.map_err(|e| format!("could not write instance metadata: {e}"))?;
        fs::rename(&staging, &target).await.map_err(|e| format!("could not publish modpack instance: {e}"))?;
        Ok::<(String, usize, usize), String>((version_id, expanded_manifest.mods.len(), lock.entries.len()))
    }.await;
    if result.is_err() { let _ = fs::remove_dir_all(&staging).await; }
    let (version_id, managed_mod_count, verified_file_count) = result?;
    Ok(serde_json::json!({
        "instance":instance_name,
        "modpack":manifest.name,
        "minecraft_version":manifest.dependencies.minecraft,
        "loader":loader,
        "loader_version":loader_version,
        "version_id":version_id,
        "modpack_engine":"fme",
        "managed_mod_count":managed_mod_count,
        "verified_file_count":verified_file_count,
        "installed":true
    }))
}

/// Install a clean vanilla instance using the same verified Mojang downloader and shared cache as modpacks.
pub async fn install_vanilla_instance<F>(
    root: &Path,
    instance_name: &str,
    minecraft_version: &str,
    progress: &mut F,
) -> Result<Value, String>
where
    F: FnMut(Value),
{
    if minecraft_version.is_empty()
        || minecraft_version.len() > 32
        || !minecraft_version.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
    {
        return Err("invalid Minecraft release version".into());
    }
    let instance_name = normalize_modpack_instance_name(instance_name, minecraft_version)?;
    let instances = crate::instances_directory(root)?;
    let target = instances.join(&instance_name);
    match fs::symlink_metadata(&target).await {
        Ok(_) => return Err(format!("An instance named '{instance_name}' already exists")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect vanilla instance destination: {error}")),
    }
    let staging = instances.join(format!(".staging-vanilla-{}-{}", std::process::id(), DOWNLOAD_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    fs::create_dir(&staging).await.map_err(|error| format!("could not create vanilla instance staging directory: {error}"))?;
    let game_dir = staging.join(".minecraft");
    // All instance types share one verified library and asset cache.
    let cache = root.join("cache").join("minecraft-shared");
    let result = async {
        install_vanilla(&game_dir, &cache, minecraft_version, minecraft_version, progress).await?;
        let metadata = serde_json::json!({
            "name": instance_name,
            "pack_name": format!("Minecraft {minecraft_version}"),
            "pack_version": minecraft_version,
            "mc_version": minecraft_version,
            "loader": "vanilla",
            "loader_version": "",
            "version_id": minecraft_version,
            "game_directory": ".minecraft",
            "source_provider": "vanilla",
            "modpack_engine": "ferrum-native",
            "launch": {
                "java_path": "",
                "memory_mb": null,
                "min_memory_mb": null,
                "jvm_args": "",
                "game_args": ""
            }
        });
        fs::write(staging.join("instance.json"), serde_json::to_vec_pretty(&metadata).map_err(|error| error.to_string())?)
            .await.map_err(|error| format!("could not write vanilla instance metadata: {error}"))?;
        fs::rename(&staging, &target).await.map_err(|error| format!("could not publish vanilla instance: {error}"))?;
        Ok::<(), String>(())
    }.await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging).await;
    }
    result?;
    Ok(serde_json::json!({
        "installed": true,
        "instance": instance_name,
        "minecraft_version": minecraft_version,
        "loader": "vanilla",
        "instance_path": target
    }))
}

fn copy_fme_instance_overrides(source: &Path, game_dir: &Path) -> Result<(), String> {
    use std::fs;
    let source_meta = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if source_meta.file_type().is_symlink() || !source_meta.is_dir() {
        return Err("FME import directory must be a real directory".into());
    }
    for entry in fs::read_dir(source).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text == crate::fme::MANIFEST_FILE || name_text == "server-overrides" {
            continue;
        }
        let metadata = entry.file_type().map_err(|e| e.to_string())?;
        if metadata.is_symlink() {
            return Err("FME override tree contains a symbolic link".into());
        }
        if name_text == "client-overrides" {
            if !metadata.is_dir() { return Err("client-overrides must be a directory".into()); }
            for client_entry in fs::read_dir(entry.path()).map_err(|e| e.to_string())? {
                let client_entry = client_entry.map_err(|e| e.to_string())?;
                let client_type = client_entry.file_type().map_err(|e| e.to_string())?;
                if client_type.is_symlink() { return Err("client override contains a symbolic link".into()); }
                let target = game_dir.join(client_entry.file_name());
                if client_type.is_dir() {
                    copy_directory_tree(&client_entry.path(), &target)?;
                } else if client_type.is_file() {
                    if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                    fs::copy(client_entry.path(), target).map_err(|e| e.to_string())?;
                } else {
                    return Err("client override contains an unsupported filesystem entry".into());
                }
            }
            continue;
        }
        let target = game_dir.join(&name);
        if metadata.is_dir() {
            copy_directory_tree(&entry.path(), &target)?;
        } else if metadata.is_file() {
            if let Some(parent) = target.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            fs::copy(entry.path(), target).map_err(|e| e.to_string())?;
        } else {
            return Err("FME override tree contains an unsupported filesystem entry".into());
        }
    }
    Ok(())
}

fn copy_directory_tree(source: &Path, destination: &Path) -> Result<(), String> {
    use std::fs;
    let metadata = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("mod directory must be a real directory".into());
    }
    fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(source).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let target = destination.join(entry.file_name());
        if kind.is_symlink() {
            return Err("mod directory contains a symbolic link".into());
        } else if kind.is_dir() {
            copy_directory_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

async fn cached_file_matches(
    path: &Path, expected_size: u64, expected_sha1: Option<&str>, expected_sha512: Option<&str>,
) -> bool {
    use tokio::io::AsyncReadExt;
    let Ok(metadata) = fs::metadata(path).await else { return false; };
    if metadata.len() != expected_size { return false; }
    let Ok(mut file) = fs::File::open(path).await else { return false; };
    let mut sha1_hasher = Sha1::new();
    let mut sha512_hasher = sha2::Sha512::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = match file.read(&mut buffer).await { Ok(0) => break, Ok(n) => n, Err(_) => return false };
        sha1_hasher.update(&buffer[..read]);
        sha512_hasher.update(&buffer[..read]);
    }
    let sha1_ok = expected_sha1.map(|expected| {
        sha1_hasher.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>().eq_ignore_ascii_case(expected)
    }).unwrap_or(true);
    let sha512_ok = expected_sha512.map(|expected| {
        sha512_hasher.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>().eq_ignore_ascii_case(expected)
    }).unwrap_or(true);
    sha1_ok && sha512_ok
}


async fn download_mod_file(
    client: &reqwest::Client, url: &str, path: &Path,
    expected_sha1: Option<&str>, expected_sha512: Option<&str>, expected_size: u64,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    if !url.starts_with("https://") { return Err("Modrinth file URLs must use HTTPS".into()); }
    if expected_size == 0 || expected_size > MAX_DOWNLOAD as u64 {
        return Err(format!("modpack file exceeds download size limit: {}", path.display()));
    }
    if cached_file_matches(path, expected_size, expected_sha1, expected_sha512).await { return Ok(()); }
    if fs::try_exists(path).await.unwrap_or(false) { let _ = fs::remove_file(path).await; }
    if let Some(parent) = path.parent() { fs::create_dir_all(parent).await.map_err(|e| e.to_string())?; }
    let response = client.get(url).send().await.map_err(|e| format!("modpack download failed: {e}"))?
        .error_for_status().map_err(|e| format!("modpack download request failed: {e}"))?;
    if response.content_length().is_some_and(|n| n != expected_size) {
        return Err(format!("file size mismatch for {}", path.display()));
    }
    let temporary = path.with_extension(format!("download-{}-{}", std::process::id(), DOWNLOAD_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let mut output = fs::File::create(&temporary).await.map_err(|e| e.to_string())?;
    let mut sha1_hasher = Sha1::new();
    let mut sha512_hasher = sha2::Sha512::new();
    let mut received = 0u64;
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(|e| format!("modpack download stream failed: {e}"))? {
        received = received.checked_add(chunk.len() as u64).ok_or("download byte count overflow")?;
        if received > expected_size || received > MAX_DOWNLOAD as u64 {
            let _ = fs::remove_file(&temporary).await;
            return Err(format!("download exceeded expected size for {}", path.display()));
        }
        sha1_hasher.update(&chunk);
        sha512_hasher.update(&chunk);
        output.write_all(&chunk).await.map_err(|e| format!("could not write download: {e}"))?;
    }
    output.flush().await.map_err(|e| e.to_string())?;
    drop(output);
    if received != expected_size {
        let _ = fs::remove_file(&temporary).await;
        return Err(format!("file size mismatch for {}", path.display()));
    }
    if let Some(expected) = expected_sha1 {
        let actual = sha1_hasher.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>();
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(&temporary).await;
            return Err(format!("SHA-1 verification failed for {} (expected {}, received {}, {} bytes)", path.display(), expected, actual, received));
        }
    }
    if let Some(expected) = expected_sha512 {
        let actual = sha512_hasher.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>();
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(&temporary).await;
            return Err(format!("SHA-512 verification failed for {} (expected {}, received {}, {} bytes)", path.display(), expected, actual, received));
        }
    }
    fs::rename(&temporary, path).await.map_err(|e| format!("could not publish mod file: {e}"))?;
    Ok(())
}



fn link_shared_directory(source: &Path, destination: &Path) -> Result<(), String> {
    if !source.is_absolute() || !destination.is_absolute() {
        return Err("shared Minecraft cache paths must be absolute".into());
    }
    match std::fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = std::fs::read_link(destination).map_err(|error| error.to_string())?;
            if target != source {
                return Err(format!("instance cache link points to an unexpected location: {}", destination.display()));
            }
            Ok(())
        }
        Ok(_) => Err(format!("refusing to replace an existing instance directory with a shared cache link: {}", destination.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            std::os::unix::fs::symlink(source, destination)
                .map_err(|error| format!("could not link shared Minecraft cache: {error}"))?;
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(source, destination)
                .map_err(|error| format!("could not link shared Minecraft cache: {error}"))?;
            Ok(())
        }
        Err(error) => Err(format!("could not inspect instance cache path: {error}")),
    }
}

pub async fn install_vanilla<F>(game_dir: &Path, shared_cache_root: &Path, version: &str, version_id: &str, progress: &mut F) -> Result<(), String>
where F: FnMut(Value) {
    let client = reqwest::Client::builder()
        .user_agent("Ferrum-Launcher/0.1.0")
        .build().map_err(|e| format!("could not create download client: {e}"))?;
    let manifest: Value = client.get(MANIFEST_URL).send().await
        .map_err(|e| format!("could not fetch Minecraft version manifest: {e}"))?
        .error_for_status().map_err(|e| format!("Minecraft version manifest request failed: {e}"))?
        .json().await.map_err(|e| format!("invalid Minecraft version manifest: {e}"))?;
    let version_entry = manifest.get("versions").and_then(Value::as_array)
        .and_then(|items| items.iter().find(|item| item.get("id").and_then(Value::as_str) == Some(version)))
        .ok_or_else(|| format!("Minecraft version {version} was not found in Mojang's version manifest"))?;
    let metadata_url = version_entry.get("url").and_then(Value::as_str)
        .ok_or_else(|| "version manifest entry has no metadata URL".to_owned())?;
    let version_json: Value = client.get(metadata_url).send().await
        .map_err(|e| format!("could not fetch Minecraft version metadata: {e}"))?
        .error_for_status().map_err(|e| format!("Minecraft version metadata request failed: {e}"))?
        .json().await.map_err(|e| format!("invalid Minecraft version metadata: {e}"))?;

    fs::create_dir_all(game_dir).await.map_err(|e| format!("could not create game directory: {e}"))?;
    fs::create_dir_all(shared_cache_root).await.map_err(|e| format!("could not create shared Minecraft cache: {e}"))?;
    let shared_libraries = shared_cache_root.join("libraries");
    let shared_assets = shared_cache_root.join("assets");
    fs::create_dir_all(&shared_libraries).await.map_err(|e| format!("could not create shared libraries cache: {e}"))?;
    fs::create_dir_all(&shared_assets).await.map_err(|e| format!("could not create shared assets cache: {e}"))?;
    link_shared_directory(&shared_libraries, &game_dir.join("libraries"))?;
    link_shared_directory(&shared_assets, &game_dir.join("assets"))?;
    let versions_dir = game_dir.join("versions").join(version_id);
    fs::create_dir_all(&versions_dir).await.map_err(|e| format!("could not create version directory: {e}"))?;
    let metadata_path = versions_dir.join(format!("{version_id}.json"));
    fs::write(&metadata_path, serde_json::to_vec_pretty(&version_json).map_err(|e| e.to_string())?)
        .await.map_err(|e| format!("could not save version metadata: {e}"))?;

    let client_download = version_json.get("downloads").and_then(|v| v.get("client"))
        .ok_or_else(|| "this Minecraft version does not provide a client download".to_owned())?;
    let client_url = client_download.get("url").and_then(Value::as_str)
        .ok_or_else(|| "Minecraft client download URL is missing".to_owned())?;
    let client_sha1 = client_download.get("sha1").and_then(Value::as_str);
    let client_path = versions_dir.join(format!("{version_id}.jar"));
    progress(serde_json::json!({"stage":"Downloading Minecraft client","completed_files":0,"total_files":1,"current_file":format!("{version_id}.jar")}));
    download_verified(&client, client_url, &client_path, client_sha1).await?;
    progress(serde_json::json!({"stage":"Downloading Minecraft client","completed_files":1,"total_files":1,"current_file":format!("{version_id}.jar")}));

    let libraries_dir = shared_libraries;
    let mut library_jobs = Vec::new();
    if let Some(libraries) = version_json.get("libraries").and_then(Value::as_array) {
        for library in libraries {
            if !library_allowed(library) { continue; }
            if let Some(artifact) = library.get("downloads").and_then(|v| v.get("artifact")) {
                if let (Some(relative), Some(url)) = (
                    artifact.get("path").and_then(Value::as_str),
                    artifact.get("url").and_then(Value::as_str),
                ) {
                    let relative_path = safe_relative(relative)?;
                    let sha = artifact.get("sha1").and_then(Value::as_str).map(str::to_owned);
                    library_jobs.push((url.to_owned(), libraries_dir.join(relative_path), sha));
                }
            }
            let os_name = if cfg!(target_os = "windows") { "windows" } else if cfg!(target_os = "macos") { "osx" } else { "linux" };
            let arch_bits = if cfg!(target_pointer_width = "64") { "64" } else { "32" };
            if let Some(native_key) = library.get("natives").and_then(|v| v.get(os_name)).and_then(Value::as_str) {
                let classifier_key = native_key.replace("${arch}", arch_bits);
                if let Some(classifier) = library.get("downloads").and_then(|v| v.get("classifiers")).and_then(|v| v.get(&classifier_key)) {
                    let Some(relative) = classifier.get("path").and_then(Value::as_str) else { continue; };
                    let relative_path = safe_relative(relative)?;
                    let Some(url) = classifier.get("url").and_then(Value::as_str) else { continue; };
                    let sha = classifier.get("sha1").and_then(Value::as_str).map(str::to_owned);
                    library_jobs.push((url.to_owned(), libraries_dir.join(relative_path), sha));
                }
            }
        }
    }
    download_many(client.clone(), library_jobs, "Downloading Minecraft libraries", progress).await?;

    if let Some(asset_index) = version_json.get("assetIndex") {
        let index_id = asset_index.get("id").and_then(Value::as_str)
            .ok_or_else(|| "asset index ID is missing".to_owned())?;
        let index_url = asset_index.get("url").and_then(Value::as_str)
            .ok_or_else(|| "asset index URL is missing".to_owned())?;
        let index_sha = asset_index.get("sha1").and_then(Value::as_str);
        let assets_dir = shared_assets;
        let indexes_dir = assets_dir.join("indexes");
        fs::create_dir_all(&indexes_dir).await.map_err(|e| format!("could not create asset index directory: {e}"))?;
        let index_path = indexes_dir.join(format!("{index_id}.json"));
        progress(serde_json::json!({"stage":"Fetching Minecraft asset index","completed_files":0,"total_files":1,"current_file":format!("{index_id}.json")}));
        download_verified(&client, index_url, &index_path, index_sha).await?;
        progress(serde_json::json!({"stage":"Fetching Minecraft asset index","completed_files":1,"total_files":1,"current_file":format!("{index_id}.json")}));
        let index_bytes = fs::read(&index_path).await.map_err(|e| format!("could not read downloaded asset index: {e}"))?;
        let index: Value = serde_json::from_slice(&index_bytes).map_err(|e| format!("invalid asset index: {e}"))?;
        let objects = index.get("objects").and_then(Value::as_object)
            .ok_or_else(|| "asset index contains no objects map".to_owned())?;
        let mut jobs = Vec::with_capacity(objects.len());
        for object in objects.values() {
            let hash = object.get("hash").and_then(Value::as_str)
                .ok_or_else(|| "asset entry is missing its hash".to_owned())?;
            if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("asset index contains an invalid SHA-1 hash".into());
            }
            let relative = format!("{}/{}", &hash[..2], hash);
            jobs.push((
                format!("https://resources.download.minecraft.net/{}/{}", &hash[..2], hash),
                assets_dir.join("objects").join(relative),
                Some(hash.to_owned()),
            ));
        }
        download_many(client.clone(), jobs, "Downloading Minecraft assets", progress).await?;
    }
    Ok(())
}

fn safe_relative(value: &str) -> Result<PathBuf, String> {
    let path = Path::new(value);
    if path.as_os_str().is_empty() || value.contains('\\') || value.contains(':') || path.components().any(|part| !matches!(part, Component::Normal(_))) {
        return Err("download metadata contains an unsafe relative path".into());
    }
    Ok(path.to_path_buf())
}

fn library_allowed(library: &Value) -> bool {
    let Some(rules) = library.get("rules").and_then(Value::as_array) else { return true; };
    let os = if cfg!(target_os = "windows") { "windows" } else if cfg!(target_os = "macos") { "osx" } else { "linux" };
    let arch = if cfg!(target_arch = "x86_64") { "x86_64" } else if cfg!(target_arch = "aarch64") { "aarch64" } else { std::env::consts::ARCH };
    let mut allowed = false;
    for rule in rules {
        let os_matches = rule.get("os").is_none_or(|value| {
            value.get("name").and_then(Value::as_str).is_none_or(|name| name == os)
                && value.get("arch").and_then(Value::as_str).is_none_or(|pattern| {
                    if pattern == "x86" { arch == "x86" } else { pattern == arch }
                })
        });
        if os_matches {
            allowed = rule.get("action").and_then(Value::as_str) == Some("allow");
        }
    }
    allowed
}

async fn download_many<F>(
    client: reqwest::Client,
    jobs: Vec<(String, PathBuf, Option<String>)>,
    stage: &str,
    progress: &mut F,
) -> Result<(), String>
where F: FnMut(Value) {
    let total = jobs.len() as u64;
    progress(serde_json::json!({"stage":stage,"completed_files":0,"total_files":total}));
    let mut downloads = stream::iter(jobs.into_iter().map(|(url, path, sha)| {
        let client = client.clone();
        async move {
            let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("file").to_owned();
            download_verified(&client, &url, &path, sha.as_deref()).await
                .map_err(|error| format!("{stage}: {error}"))?;
            Ok::<String, String>(file_name)
        }
    })).buffer_unordered(8);
    let mut completed = 0u64;
    while let Some(result) = downloads.next().await {
        let file_name = result?;
        completed += 1;
        progress(serde_json::json!({"stage":stage,"completed_files":completed,"total_files":total,"current_file":file_name}));
    }
    Ok(())
}

async fn download_verified(client: &reqwest::Client, url: &str, path: &Path, expected_sha1: Option<&str>) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Minecraft download metadata must use HTTPS URLs".into());
    }
    if let Some(expected) = expected_sha1 {
        if let Ok(bytes) = fs::read(path).await {
            let actual = Sha1::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
            if actual.eq_ignore_ascii_case(expected) { return Ok(()); }
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.map_err(|e| format!("could not create download directory: {e}"))?;
    }
    let response = client.get(url).send().await.map_err(|e| format!("download failed: {e}"))?
        .error_for_status().map_err(|e| format!("download request failed: {e}"))?;
    if response.content_length().is_some_and(|size| size > MAX_DOWNLOAD as u64) {
        return Err(format!("download exceeds the {MAX_DOWNLOAD} byte safety limit: {url}"));
    }
    let bytes = response.bytes().await.map_err(|e| format!("could not read download: {e}"))?;
    if bytes.len() > MAX_DOWNLOAD { return Err(format!("download exceeds the {MAX_DOWNLOAD} byte safety limit: {url}")); }
    if let Some(expected) = expected_sha1 {
        let actual = Sha1::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!("SHA-1 verification failed for {url}"));
        }
    }
    let temporary = path.with_extension(format!("download-{}", std::process::id()));
    fs::write(&temporary, &bytes).await.map_err(|e| format!("could not write downloaded file: {e}"))?;
    if let Err(error) = fs::rename(&temporary, path).await {
        let _ = fs::remove_file(&temporary).await;
        return Err(format!("could not publish downloaded file: {error}"));
    }
    Ok(())
}

#[cfg(test)]
mod instance_name_tests {
    use super::normalize_modpack_instance_name;

    #[test]
    fn modpack_titles_are_normalized_for_instance_directories() {
        assert_eq!(normalize_modpack_instance_name("Example: Pack / Reloaded", "example-pack").unwrap(), "Example-Pack-Reloaded");
        assert_eq!(normalize_modpack_instance_name("  ", "example-pack").unwrap(), "example-pack");
        assert_eq!(normalize_modpack_instance_name("CON", "example-pack").unwrap(), "Modpack-CON");
    }
}
