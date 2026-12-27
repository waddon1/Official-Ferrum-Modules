//! Provider-neutral FME resolution types and the first provider adapter.
//!
//! Resolution is deliberately separate from manifest parsing and installation.
//! Provider metadata is treated as untrusted input; only HTTPS artifact URLs and
//! safe filenames are returned. Artifact SHA-256 is computed after download,
//! because Modrinth currently publishes SHA-1/SHA-512 rather than SHA-256.

use crate::fme::{Loader, Manifest, Provider};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MODRINTH_API: &str = "https://api.modrinth.com/v2";
const MAX_VERSION_RESPONSE: usize = 2 * 1024 * 1024;
const CURSEFORGE_API: &str = "https://api.curseforge.com/v1";

#[derive(Deserialize)]
struct CurseForgeEnvelope<T> { data: T }

#[derive(Clone, Deserialize)]
struct CurseForgeFile {
    id: u64,
    #[serde(rename = "modId")]
    mod_id: u64,
    #[serde(rename = "fileName")]
    file_name: String,
    #[serde(default, rename = "downloadUrl")]
    download_url: Option<String>,
    #[serde(default, rename = "fileLength")]
    file_length: u64,
    #[serde(default, rename = "gameVersions")]
    game_versions: Vec<String>,
    #[serde(default, rename = "modLoaderType")]
    mod_loader_type: Option<u32>,
    #[serde(default)]
    hashes: Vec<CurseForgeHash>,
    #[serde(default)]
    dependencies: Vec<CurseForgeDependency>,
    #[serde(default, rename = "releaseType")]
    release_type: u32,
}
#[derive(Clone, Deserialize)]
struct CurseForgeDependency {
    #[serde(rename = "modId")]
    mod_id: u64,
    #[serde(rename = "relationType")]
    relation_type: u32,
}
#[derive(Clone, Deserialize)]
struct CurseForgeHash { value: String, algo: u32 }

fn curseforge_loader_type(loader: &Loader) -> Option<u32> {
    match loader {
        Loader::Forge => Some(1),
        Loader::Fabric => Some(4),
        Loader::Quilt => Some(5),
        Loader::NeoForge => Some(6),
        Loader::Vanilla => None,
    }
}

/// Resolve the developer-provided CurseForge credential. The environment override
/// takes precedence; release builds may provide FERRUM_CURSEFORGE_API_KEY at
/// compile time. This is convenience configuration, not secure secret storage:
/// credentials embedded in distributed binaries can be extracted.
pub fn curseforge_api_key() -> Result<String, ResolveError> {
    let configured = std::env::var("CURSEFORGE_API_KEY").ok()
        .or_else(|| option_env!("FERRUM_CURSEFORGE_API_KEY").map(str::to_owned))
        .ok_or_else(|| ResolveError("CurseForge authentication is not configured in this FME build".into()))?;
    let key = configured.trim().to_string();
    if key.is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
        return Err(ResolveError("CurseForge credential is invalid".into()));
    }
    Ok(key)
}

async fn resolve_curseforge_file(
    client: &Client,
    api_key: &str,
    manifest: &Manifest,
    project_id: &str,
    version_id: &str,
    destination: &str,
) -> Result<(ResolvedArtifact, Vec<CurseForgeDependency>), ResolveError> {
    let project: u64 = project_id.parse().map_err(|_| ResolveError(format!("invalid CurseForge project ID: {project_id}")))?;
    let file: u64 = version_id.parse().map_err(|_| ResolveError(format!("invalid CurseForge file ID: {version_id}")))?;
    if project == 0 || file == 0 { return Err(ResolveError("CurseForge project and file IDs must be positive".into())); }
    let endpoint = format!("{CURSEFORGE_API}/mods/{project}/files/{file}");
    let response = client.get(&endpoint).header("x-api-key", api_key).send().await
        .map_err(|error| ResolveError(format!("CurseForge file lookup failed for {project}/{file}: {error}")))?
        .error_for_status()
        .map_err(|error| ResolveError(format!("CurseForge file lookup failed for {project}/{file}: {error}")))?;
    let envelope: CurseForgeEnvelope<CurseForgeFile> = response.json().await
        .map_err(|error| ResolveError(format!("invalid CurseForge file response: {error}")))?;
    let item = envelope.data;
    if item.id != file || item.mod_id != project {
        return Err(ResolveError("CurseForge returned a file belonging to a different project or file ID".into()));
    }
    if !item.game_versions.iter().any(|value| value == &manifest.minecraft.version) {
        return Err(ResolveError(format!("CurseForge file {file} does not support Minecraft {}", manifest.minecraft.version)));
    }
    let expected_loader = curseforge_loader_type(&manifest.minecraft.loader);
    if let Some(loader) = expected_loader {
        if item.mod_loader_type.is_some_and(|actual| actual != loader) {
            return Err(ResolveError(format!("CurseForge file {file} does not match the selected loader")));
        }
    }
    let url = match item.download_url {
        Some(url) => url,
        None => {
            let endpoint = format!("{CURSEFORGE_API}/mods/{project}/files/{file}/download-url");
            let response = client.get(&endpoint).header("x-api-key", api_key).send().await
                .map_err(|error| ResolveError(format!("CurseForge download URL lookup failed: {error}")))?
                .error_for_status()
                .map_err(|error| ResolveError(format!("CurseForge download URL lookup failed: {error}")))?;
            let result: CurseForgeEnvelope<String> = response.json().await
                .map_err(|error| ResolveError(format!("invalid CurseForge download URL response: {error}")))?;
            result.data
        }
    };
    validate_artifact_url(&url)?;
    validate_filename(&item.file_name)?;
    if item.file_length == 0 || item.file_length > 2 * 1024 * 1024 * 1024 {
        return Err(ResolveError(format!("CurseForge file {} has an unsupported size", item.file_name)));
    }
    let mut hashes = BTreeMap::new();
    for hash in item.hashes {
        match hash.algo {
            1 if hash.value.len() == 40 => { hashes.insert("sha1".into(), hash.value); }
            2 if hash.value.len() == 32 => { hashes.insert("md5".into(), hash.value); }
            _ => {}
        }
    }
    if !hashes.contains_key("sha1") && !hashes.contains_key("md5") {
        return Err(ResolveError(format!("CurseForge file {} has no supported integrity hash", item.file_name)));
    }
    let dependencies = item.dependencies;
    let artifact = ResolvedArtifact {
        provider: Provider::CurseForge,
        project_id: project_id.to_string(),
        version_id: version_id.to_string(),
        filename: item.file_name,
        url,
        destination: destination.to_string(),
        size: item.file_length,
        hashes,
        sha256: None,
        primary: true,
    };
    Ok((artifact, dependencies))
}


#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedArtifact {
    pub provider: Provider,
    pub project_id: String,
    pub version_id: String,
    pub filename: String,
    pub url: String,
    pub destination: String,
    pub size: u64,
    pub hashes: BTreeMap<String, String>,
    /// Populated by the verified download stage, not by Modrinth metadata.
    pub sha256: Option<String>,
    pub primary: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DependencyNotice {
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Resolution {
    pub minecraft_version: String,
    pub loader: String,
    pub artifacts: Vec<ResolvedArtifact>,
    pub notices: Vec<DependencyNotice>,
}

#[derive(Debug)]
pub struct ResolveError(pub String);

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ResolveError {}

#[derive(Deserialize)]
struct ModrinthVersion {
    id: String,
    project_id: String,
    game_versions: Vec<String>,
    loaders: Vec<String>,
    files: Vec<ModrinthFile>,
    #[serde(default)]
    dependencies: Vec<ModrinthDependency>,
    #[serde(default)]
    version_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version_number: String,
    #[serde(default)]
    date_published: String,
}

#[derive(Deserialize)]
struct ModrinthFile {
    hashes: BTreeMap<String, String>,
    url: String,
    filename: String,
    size: u64,
    #[serde(default)]
    primary: bool,
}

#[derive(Deserialize)]
struct ModrinthDependency {
    project_id: Option<String>,
    version_id: Option<String>,
    dependency_type: String,
}

fn loader_id(loader: &Loader) -> &'static str {
    match loader {
        Loader::Vanilla => "vanilla",
        Loader::NeoForge => "neoforge",
        Loader::Fabric => "fabric",
        Loader::Quilt => "quilt",
        Loader::Forge => "forge",
    }
}

fn validate_artifact_url(value: &str) -> Result<(), ResolveError> {
    let url = Url::parse(value).map_err(|_| ResolveError("provider returned an invalid artifact URL".into()))?;
    if url.scheme() != "https" || url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(ResolveError("artifact URL must be HTTPS and contain no credentials".into()));
    }
    Ok(())
}

fn validate_filename(value: &str) -> Result<(), ResolveError> {
    if value.is_empty() || value.len() > 255 || value == "." || value == ".."
        || value.contains('/') || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return Err(ResolveError("provider returned an unsafe artifact filename".into()));
    }
    Ok(())
}

/// Find the newest compatible CurseForge file for a required project dependency.
async fn latest_curseforge_dependency_file(
    client: &Client,
    api_key: &str,
    manifest: &Manifest,
    project_id: u64,
) -> Result<CurseForgeFile, ResolveError> {
    if project_id == 0 {
        return Err(ResolveError("CurseForge dependency returned an invalid project ID".into()));
    }
    let mut request = client.get(format!("{CURSEFORGE_API}/mods/{project_id}/files"))
        .header("x-api-key", api_key)
        .query(&[("gameVersion", manifest.minecraft.version.as_str()),
            ("pageSize", "50"), ("sortField", "2"), ("sortOrder", "desc")]);
    if let Some(loader) = curseforge_loader_type(&manifest.minecraft.loader) {
        request = request.query(&[("modLoaderType", loader.to_string())]);
    }
    let response = request.send().await
        .map_err(|error| ResolveError(format!("CurseForge dependency lookup failed for project {project_id}: {error}")))?
        .error_for_status()
        .map_err(|error| ResolveError(format!("CurseForge dependency lookup failed for project {project_id}: {error}")))?;
    let envelope: CurseForgeEnvelope<Vec<CurseForgeFile>> = response.json().await
        .map_err(|error| ResolveError(format!("invalid CurseForge dependency file list: {error}")))?;
    let compatible = envelope.data.into_iter().filter(|file| {
        file.mod_id == project_id
            && file.game_versions.iter().any(|version| version == &manifest.minecraft.version)
            && curseforge_loader_type(&manifest.minecraft.loader)
                .map_or(true, |loader| file.mod_loader_type == Some(loader))
            && file.file_length > 0
    }).collect::<Vec<_>>();
    if let Some(release) = compatible.iter().find(|file| file.release_type == 1) {
        return Ok(release.clone());
    }
    compatible.into_iter().next().ok_or_else(|| ResolveError(format!(
        "CurseForge required dependency {project_id} has no compatible file for Minecraft {} and the selected loader",
        manifest.minecraft.version
    )))
}

fn preferred_modrinth_version_index(
    versions: &[ModrinthVersion],
    manifest: &Manifest,
    project_id: Option<&str>,
    allow_archived: bool,
) -> Option<usize> {
    let eligible = |version: &ModrinthVersion| {
        project_id.map_or(true, |id| version.project_id == id)
            && version.game_versions.iter().any(|item| item == &manifest.minecraft.version)
            && version.loaders.iter().any(|item| item.eq_ignore_ascii_case(loader_id(&manifest.minecraft.loader)))
            && (allow_archived || version.version_type != "archived")
    };
    if allow_archived {
        // An exact pinned version lookup must preserve the requested version,
        // including archived versions, rather than silently substituting another.
        return versions.iter().position(eligible);
    }
    versions.iter().position(|item| eligible(item) && item.version_type == "release")
        .or_else(|| versions.iter().position(|item| eligible(item) && item.version_type == "beta"))
        .or_else(|| versions.iter().position(|item| eligible(item) && item.version_type == "alpha"))
        .or_else(|| versions.iter().position(eligible))
}

/// Fetch a compatible Modrinth version. An explicit version ID is always honoured;
/// project-only dependencies select the newest compatible release, then beta/alpha.
async fn modrinth_dependency_version(
    client: &Client,
    manifest: &Manifest,
    project_id: Option<&str>,
    version_id: Option<&str>,
) -> Result<ModrinthVersion, ResolveError> {
    let mut versions = if let Some(version_id) = version_id {
        let response = client.get(format!("{MODRINTH_API}/version/{version_id}")).send().await
            .map_err(|error| ResolveError(format!("Modrinth dependency version lookup failed: {error}")))?
            .error_for_status()
            .map_err(|error| ResolveError(format!("Modrinth dependency version {version_id} is unavailable: {error}")))?;
        let bytes = response.bytes().await
            .map_err(|error| ResolveError(format!("could not read Modrinth dependency metadata: {error}")))?;
        if bytes.len() > MAX_VERSION_RESPONSE {
            return Err(ResolveError("Modrinth dependency metadata response is too large".into()));
        }
        vec![serde_json::from_slice::<ModrinthVersion>(&bytes)
            .map_err(|error| ResolveError(format!("invalid Modrinth dependency metadata: {error}")))?]
    } else {
        let project_id = project_id.ok_or_else(|| ResolveError(
            "Modrinth required dependency has neither a project ID nor a version ID".into()
        ))?;
        // Ask Modrinth to filter before applying its default page limit. Fetching
        // the unfiltered first page can omit older releases for the target game
        // and loader, causing false "no compatible version" failures.
        let game_versions = serde_json::json!([manifest.minecraft.version]).to_string();
        let loaders = serde_json::json!([loader_id(&manifest.minecraft.loader)]).to_string();
        let response = client.get(format!("{MODRINTH_API}/project/{project_id}/version"))
            .query(&[
                ("game_versions", game_versions.as_str()),
                ("loaders", loaders.as_str()),
                ("limit", "100"),
            ])
            .send().await
            .map_err(|error| ResolveError(format!("Modrinth dependency project lookup failed for {project_id}: {error}")))?
            .error_for_status()
            .map_err(|error| ResolveError(format!("Modrinth dependency project {project_id} is unavailable: {error}")))?;
        let bytes = response.bytes().await
            .map_err(|error| ResolveError(format!("could not read Modrinth dependency versions: {error}")))?;
        if bytes.len() > MAX_VERSION_RESPONSE {
            return Err(ResolveError("Modrinth dependency versions response is too large".into()));
        }
        serde_json::from_slice::<Vec<ModrinthVersion>>(&bytes)
            .map_err(|error| ResolveError(format!("invalid Modrinth dependency versions: {error}")))?
    };
    if let Some(index) = preferred_modrinth_version_index(&versions, manifest, project_id, version_id.is_some()) {
        return Ok(versions.remove(index));
    }
    Err(ResolveError(format!(
        "Modrinth required dependency {} has no compatible version for Minecraft {} and {}",
        project_id.unwrap_or(version_id.unwrap_or("unknown")),
        manifest.minecraft.version, loader_id(&manifest.minecraft.loader)
    )))
}

fn curseforge_key(configured_api_key: Option<&str>) -> Result<String, ResolveError> {
    if let Some(key) = configured_api_key.map(str::trim).filter(|key| !key.is_empty()) {
        if key.len() > 512 || key.chars().any(char::is_control) {
            return Err(ResolveError("CurseForge credential is invalid".into()));
        }
        return Ok(key.to_owned());
    }
    curseforge_api_key()
}

/// Expand required dependencies from both providers into exact reproducible pins.
/// Optional, embedded and incompatible relations remain informational notices.
pub async fn resolve_manifest_with_dependencies(
    manifest: &Manifest,
) -> Result<(Manifest, Resolution), ResolveError> {
    resolve_manifest_with_dependencies_and_key(manifest, None).await
}

pub async fn resolve_manifest_with_dependencies_and_key(
    manifest: &Manifest,
    configured_api_key: Option<&str>,
) -> Result<(Manifest, Resolution), ResolveError> {
    let client = Client::builder().user_agent("Ferrum-Launcher/FME")
        .https_only(true).build()
        .map_err(|error| ResolveError(format!("could not create provider client: {error}")))?;
    let mut expanded = manifest.clone();

    if expanded.mods.iter().any(|item| item.enabled && item.provider == Provider::CurseForge) {
        let key = curseforge_key(configured_api_key)?;
        let mut queue = expanded.mods.iter()
            .filter(|item| item.enabled && item.provider == Provider::CurseForge)
            .map(|item| (item.project_id.clone(), item.version_id.clone()))
            .collect::<Vec<_>>();
        let mut visited = BTreeSet::new();
        while let Some((project_id, version_id)) = queue.pop() {
            if !visited.insert(project_id.clone()) { continue; }
            if visited.len() > 256 {
                return Err(ResolveError("CurseForge dependency graph exceeds the 256-project safety limit".into()));
            }
            let destination = expanded.mods.iter()
                .find(|item| item.enabled && item.provider == Provider::CurseForge && item.project_id == project_id)
                .map(|item| item.path.clone())
                .ok_or_else(|| ResolveError("internal CurseForge dependency graph inconsistency".into()))?;
            let (_, dependencies) = resolve_curseforge_file(
                &client, &key, &expanded, &project_id, &version_id, &destination
            ).await?;
            for dependency in dependencies.into_iter().filter(|item| item.relation_type == 3) {
                let id = dependency.mod_id.to_string();
                if expanded.mods.iter().any(|item| item.enabled && item.provider == Provider::CurseForge && item.project_id == id) {
                    continue;
                }
                let file = latest_curseforge_dependency_file(&client, &key, &expanded, dependency.mod_id).await?;
                validate_filename(&file.file_name)?;
                let path = format!("mods/{}", file.file_name);
                if expanded.mods.iter().any(|item| item.path.eq_ignore_ascii_case(&path)) {
                    return Err(ResolveError(format!("required CurseForge dependency {id} would collide with destination {path}")));
                }
                expanded.mods.push(crate::fme::ModDependency {
                    enabled: true, provider: Provider::CurseForge, project_id: id.clone(),
                    version_id: file.id.to_string(), path, direct_url: None, expected_size: None, expected_hashes: Default::default(),
                    side: crate::fme::ModSide::Both, required: true, pinned: false,
                });
                queue.push((id, file.id.to_string()));
            }
        }
    }

    let mut queue = expanded.mods.iter()
        .filter(|item| item.enabled && item.provider == Provider::Modrinth)
        .map(|item| (item.project_id.clone(), item.version_id.clone()))
        .collect::<Vec<_>>();
    let mut visited = BTreeSet::new();
    while let Some((project_id, version_id)) = queue.pop() {
        if !visited.insert(project_id.clone()) { continue; }
        if visited.len() > 256 {
            return Err(ResolveError("Modrinth dependency graph exceeds the 256-project safety limit".into()));
        }
        let version = modrinth_dependency_version(
            &client, &expanded, Some(&project_id), Some(&version_id)
        ).await?;
        if version.id != version_id || version.project_id != project_id {
            return Err(ResolveError(format!("Modrinth returned an unexpected version for project {project_id}")));
        }
        for dependency in version.dependencies.into_iter().filter(|item| item.dependency_type == "required") {
            if let Some(requested_project) = dependency.project_id.as_deref() {
                if let Some(existing_index) = expanded.mods.iter().position(|item| {
                    item.provider == Provider::Modrinth && item.project_id == requested_project
                }) {
                    let existing = &expanded.mods[existing_index];
                    if let Some(required_version) = dependency.version_id.as_deref()
                        .filter(|required| *required != existing.version_id)
                    {
                        if existing.pinned {
                            return Err(ResolveError(format!(
                                "pinned Modrinth dependency conflict for project {requested_project}: manifest pins {}, required dependency needs {}. Unpin or update this mod in the project before installing.",
                                existing.version_id, required_version
                            )));
                        }
                        let selected = modrinth_dependency_version(
                            &client, &expanded, Some(requested_project), Some(required_version)
                        ).await?;
                        let file = selected.files.iter().find(|item| item.primary)
                            .or_else(|| selected.files.first())
                            .ok_or_else(|| ResolveError(format!("Modrinth dependency {requested_project} has no downloadable file")))?;
                        validate_filename(&file.filename)?;
                        validate_artifact_url(&file.url)?;
                        if file.size == 0 || (!file.hashes.contains_key("sha1") && !file.hashes.contains_key("sha512")) {
                            return Err(ResolveError(format!("Modrinth dependency {requested_project} has invalid size or missing integrity hashes")));
                        }
                        let path = format!("mods/{}", file.filename);
                        if expanded.mods.iter().enumerate().any(|(index, item)| index != existing_index && item.path.eq_ignore_ascii_case(&path)) {
                            return Err(ResolveError(format!("required Modrinth dependency {requested_project} would collide with destination {path}")));
                        }
                        let existing = &mut expanded.mods[existing_index];
                        existing.version_id = selected.id.clone();
                        existing.path = path;
                        existing.direct_url = None;
                        existing.expected_size = None;
                        existing.expected_hashes.clear();
                        queue.push((requested_project.to_owned(), selected.id));
                    }
                    continue;
                }
            }
            let selected = modrinth_dependency_version(
                &client, &expanded, dependency.project_id.as_deref(), dependency.version_id.as_deref()
            ).await?;
            let id = selected.project_id.clone();
            if let Some(existing_index) = expanded.mods.iter().position(|item| item.provider == Provider::Modrinth && item.project_id == id) {
                if expanded.mods[existing_index].version_id != selected.id {
                    if expanded.mods[existing_index].pinned {
                        return Err(ResolveError(format!(
                            "pinned Modrinth dependency conflict for project {id}: manifest pins {}, required dependency needs {}. Unpin or update this mod in the project before installing.",
                            expanded.mods[existing_index].version_id, selected.id
                        )));
                    }
                    let file = selected.files.iter().find(|item| item.primary)
                        .or_else(|| selected.files.first())
                        .ok_or_else(|| ResolveError(format!("Modrinth dependency {id} has no downloadable file")))?;
                    validate_filename(&file.filename)?;
                    validate_artifact_url(&file.url)?;
                    if file.size == 0 || (!file.hashes.contains_key("sha1") && !file.hashes.contains_key("sha512")) {
                        return Err(ResolveError(format!("Modrinth dependency {id} has invalid size or missing integrity hashes")));
                    }
                    let path = format!("mods/{}", file.filename);
                    if expanded.mods.iter().enumerate().any(|(index, item)| index != existing_index && item.path.eq_ignore_ascii_case(&path)) {
                        return Err(ResolveError(format!("required Modrinth dependency {id} would collide with destination {path}")));
                    }
                    let existing = &mut expanded.mods[existing_index];
                    existing.version_id = selected.id.clone();
                    existing.path = path;
                    existing.direct_url = None;
                    existing.expected_size = None;
                    existing.expected_hashes.clear();
                    queue.push((id, selected.id));
                }
                continue;
            }
            let file = selected.files.iter().find(|item| item.primary)
                .or_else(|| selected.files.first())
                .ok_or_else(|| ResolveError(format!("Modrinth dependency {id} has no downloadable file")))?;
            validate_filename(&file.filename)?;
            validate_artifact_url(&file.url)?;
            if file.size == 0 || (!file.hashes.contains_key("sha1") && !file.hashes.contains_key("sha512")) {
                return Err(ResolveError(format!("Modrinth dependency {id} has invalid size or missing integrity hashes")));
            }
            let path = format!("mods/{}", file.filename);
            if expanded.mods.iter().any(|item| item.path.eq_ignore_ascii_case(&path)) {
                return Err(ResolveError(format!("required Modrinth dependency {id} would collide with destination {path}")));
            }
            expanded.mods.push(crate::fme::ModDependency {
                enabled: true, provider: Provider::Modrinth, project_id: id.clone(),
                version_id: selected.id.clone(), path, direct_url: None, expected_size: None, expected_hashes: Default::default(),
                side: crate::fme::ModSide::Both, required: true, pinned: false,
            });
            queue.push((id, selected.id));
        }
    }

    let issues = expanded.validate();
    if !issues.is_empty() {
        return Err(ResolveError(issues.into_iter()
            .map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; ")));
    }
    let resolution = resolve_manifest_with_key(&expanded, configured_api_key).await?;
    Ok((expanded, resolution))
}

/// Resolve every dependency explicitly represented in the supplied manifest.
/// Use resolve_manifest_with_dependencies when automatic required-dependency
/// expansion is desired before producing a reproducible lockfile.
pub async fn resolve_manifest(manifest: &Manifest) -> Result<Resolution, ResolveError> {
    resolve_manifest_with_key(manifest, None).await
}

pub async fn resolve_manifest_with_key(
    manifest: &Manifest,
    configured_api_key: Option<&str>,
) -> Result<Resolution, ResolveError> {
    let client = Client::builder()
        .user_agent("Ferrum-Launcher/FME")
        .https_only(true)
        .build()
        .map_err(|error| ResolveError(format!("could not create Modrinth client: {error}")))?;

    let loader = loader_id(&manifest.minecraft.loader);
    let mut artifacts = Vec::new();
    let mut notices = Vec::new();
    let mut seen = BTreeSet::new();

    for dependency in manifest.mods.iter().filter(|dependency| dependency.enabled) {
        if dependency.provider == Provider::CurseForge {
            let key = curseforge_key(configured_api_key)?;
            let (artifact, dependencies) = resolve_curseforge_file(
                &client, &key, manifest, &dependency.project_id,
                &dependency.version_id, &dependency.path,
            ).await?;
            artifacts.push(artifact);
            for item in dependencies {
                if item.relation_type == 3 {
                    let already_pinned = manifest.mods.iter().any(|candidate| {
                        candidate.provider == Provider::CurseForge
                            && candidate.project_id == item.mod_id.to_string()
                    });
                    if !already_pinned {
                        notices.push(DependencyNotice {
                            project_id: Some(item.mod_id.to_string()),
                            version_id: None,
                            kind: "required_not_pinned".into(),
                        });
                    }
                } else {
                    notices.push(DependencyNotice {
                        project_id: Some(item.mod_id.to_string()),
                        version_id: None,
                        kind: format!("curseforge_relation_{}", item.relation_type),
                    });
                }
            }
            continue;
        }
        if dependency.provider == Provider::Direct {
            let url = dependency.direct_url.as_deref()
                .ok_or_else(|| ResolveError(format!("direct dependency {} is missing its download URL", dependency.path)))?;
            validate_artifact_url(url)?;
            let size = dependency.expected_size.filter(|size| *size > 0 && *size <= 2 * 1024 * 1024 * 1024)
                .ok_or_else(|| ResolveError(format!("direct dependency {} has an invalid file size", dependency.path)))?;
            let hashes = dependency.expected_hashes.clone();
            let valid_hash = hashes.iter().any(|(algorithm, value)| match algorithm.as_str() {
                "sha1" => value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()),
                "sha512" => value.len() == 128 && value.bytes().all(|b| b.is_ascii_hexdigit()),
                _ => false,
            });
            if !valid_hash {
                return Err(ResolveError(format!("direct dependency {} has no valid SHA-1 or SHA-512 integrity hash", dependency.path)));
            }
            let filename = dependency.path.rsplit('/').next().unwrap_or_default();
            validate_filename(filename)?;
            artifacts.push(ResolvedArtifact {
                provider: Provider::Direct,
                project_id: dependency.project_id.clone(),
                version_id: dependency.version_id.clone(),
                filename: filename.to_owned(),
                url: url.to_owned(),
                destination: dependency.path.clone(),
                size,
                hashes,
                sha256: None,
                primary: true,
            });
            continue;
        }
        if !seen.insert((dependency.project_id.clone(), dependency.version_id.clone())) {
            return Err(ResolveError("manifest contains a duplicate Modrinth dependency".into()));
        }

        let endpoint = format!("{MODRINTH_API}/version/{}", dependency.version_id);
        let response = client.get(&endpoint).send().await
            .map_err(|error| ResolveError(format!("could not fetch Modrinth version {}: {error}", dependency.version_id)))?
            .error_for_status()
            .map_err(|error| ResolveError(format!("Modrinth version {} was not found or is unavailable: {error}", dependency.version_id)))?;

        if response.content_length().is_some_and(|length| length > MAX_VERSION_RESPONSE as u64) {
            return Err(ResolveError("Modrinth version metadata response is unexpectedly large".into()));
        }
        let bytes = response.bytes().await
            .map_err(|error| ResolveError(format!("could not read Modrinth version metadata: {error}")))?;
        if bytes.len() > MAX_VERSION_RESPONSE {
            return Err(ResolveError("Modrinth version metadata response is unexpectedly large".into()));
        }
        let version: ModrinthVersion = serde_json::from_slice(&bytes)
            .map_err(|error| ResolveError(format!("Modrinth returned invalid version metadata: {error}")))?;

        if version.id != dependency.version_id || version.project_id != dependency.project_id {
            return Err(ResolveError(format!(
                "Modrinth version {} does not belong to project {}",
                dependency.version_id, dependency.project_id
            )));
        }
        if !version.game_versions.iter().any(|item| item == &manifest.minecraft.version) {
            return Err(ResolveError(format!(
                "Modrinth version {} does not support Minecraft {}",
                version.id, manifest.minecraft.version
            )));
        }
        if !version.loaders.iter().any(|item| item.eq_ignore_ascii_case(loader)) {
            return Err(ResolveError(format!(
                "Modrinth version {} does not support the {} loader",
                version.id, loader
            )));
        }

        // Prefer the exact filename recorded by an imported MRPack. A Modrinth
        // version can contain several files, and blindly selecting its primary
        // file would silently change the imported pack's artifact.
        let requested_filename = dependency.path.rsplit('/').next();
        let file = if !dependency.expected_hashes.is_empty() {
            version.files.iter().find(|file| dependency.expected_hashes.iter().any(|(algorithm, expected)|
                file.hashes.get(algorithm).is_some_and(|actual| actual.eq_ignore_ascii_case(expected))))
                .ok_or_else(|| ResolveError(format!("Modrinth version {} no longer contains the exact artifact imported from the modpack", version.id)))?
        } else {
            version.files.iter()
                .find(|file| requested_filename == Some(file.filename.as_str()))
                .or_else(|| version.files.iter().find(|file| file.primary))
                .or_else(|| version.files.first())
                .ok_or_else(|| ResolveError(format!("Modrinth version {} contains no downloadable files", version.id)))?
        };
        if dependency.expected_size.is_some_and(|expected| expected != file.size) {
            return Err(ResolveError(format!("Modrinth artifact size changed for {}", dependency.path)));
        }
        validate_filename(&file.filename)?;
        validate_artifact_url(&file.url)?;
        if file.size == 0 {
            return Err(ResolveError(format!("Modrinth artifact {} has an invalid zero-byte size", file.filename)));
        }
        if !file.hashes.contains_key("sha1") && !file.hashes.contains_key("sha512") {
            return Err(ResolveError(format!("Modrinth artifact {} has no supported integrity hash", file.filename)));
        }

        artifacts.push(ResolvedArtifact {
            provider: Provider::Modrinth,
            project_id: version.project_id,
            version_id: version.id,
            filename: file.filename.clone(),
            url: file.url.clone(),
            destination: dependency.path.clone(),
            size: file.size,
            hashes: file.hashes.clone(),
            sha256: file.hashes.get("sha256").cloned(),
            primary: file.primary,
        });

        for item in version.dependencies {
            if item.dependency_type != "required" {
                notices.push(DependencyNotice {
                    project_id: item.project_id,
                    version_id: item.version_id,
                    kind: item.dependency_type,
                });
            } else {
                let already_pinned = manifest.mods.iter().any(|candidate| {
                    candidate.provider == Provider::Modrinth
                        && item.project_id.as_deref() == Some(candidate.project_id.as_str())
                        && item.version_id.as_deref() == Some(candidate.version_id.as_str())
                });
                if !already_pinned {
                    notices.push(DependencyNotice {
                        project_id: item.project_id,
                        version_id: item.version_id,
                        kind: "required_not_pinned".into(),
                    });
                }
            }
        }
    }

    Ok(Resolution {
        minecraft_version: manifest.minecraft.version.clone(),
        loader: loader.into(),
        artifacts,
        notices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modrinth_dependency_selection_filters_exact_neoforge_target() {
        let manifest = crate::fme::Manifest {
            schema: crate::fme::MANIFEST_SCHEMA,
            pack: crate::fme::PackMetadata { id: "test".into(), name: "Test".into(), version: "1".into(), summary: None, authors: vec![] },
            minecraft: crate::fme::MinecraftTarget { version: "26.1.2".into(), loader: Loader::NeoForge, loader_version: None },
            mods: vec![],
        };
        let make = |id: &str, game: &str, loader: &str| ModrinthVersion {
            id: id.into(), project_id: "NaIL8bPN".into(),
            game_versions: vec![game.into()], loaders: vec![loader.into()],
            files: vec![], dependencies: vec![], version_type: "release".into(),
            name: String::new(), version_number: id.into(), date_published: String::new(),
        };
        let versions = vec![
            make("wrong-game", "26.1.1", "neoforge"),
            make("wrong-loader", "26.1.2", "fabric"),
            make("compatible", "26.1.2", "neoforge"),
        ];
        assert_eq!(preferred_modrinth_version_index(&versions, &manifest, Some("NaIL8bPN"), false), Some(2));
    }

    #[test]
    fn modrinth_dependency_selection_prefers_compatible_release() {
        let manifest = crate::fme::Manifest {
            schema: crate::fme::MANIFEST_SCHEMA,
            pack: crate::fme::PackMetadata { id: "test".into(), name: "Test".into(), version: "1".into(), summary: None, authors: vec![] },
            minecraft: crate::fme::MinecraftTarget { version: "1.21.1".into(), loader: Loader::Fabric, loader_version: None },
            mods: vec![],
        };
        let make = |id: &str, kind: &str| ModrinthVersion {
            id: id.into(), project_id: "dependency".into(),
            game_versions: vec!["1.21.1".into()], loaders: vec!["fabric".into()],
            files: vec![], dependencies: vec![], version_type: kind.into(),
            name: String::new(), version_number: id.into(), date_published: String::new(),
        };
        let versions = vec![make("alpha", "alpha"), make("beta", "beta"), make("release", "release")];
        assert_eq!(preferred_modrinth_version_index(&versions, &manifest, Some("dependency"), false), Some(2));
    }

    #[test]
    fn modrinth_dependency_selection_falls_back_to_beta_then_alpha() {
        let manifest = crate::fme::Manifest {
            schema: crate::fme::MANIFEST_SCHEMA,
            pack: crate::fme::PackMetadata { id: "test".into(), name: "Test".into(), version: "1".into(), summary: None, authors: vec![] },
            minecraft: crate::fme::MinecraftTarget { version: "1.21.1".into(), loader: Loader::Fabric, loader_version: None },
            mods: vec![],
        };
        let make = |id: &str, kind: &str, game: &str| ModrinthVersion {
            id: id.into(), project_id: "dependency".into(),
            game_versions: vec![game.into()], loaders: vec!["fabric".into()],
            files: vec![], dependencies: vec![], version_type: kind.into(),
            name: String::new(), version_number: id.into(), date_published: String::new(),
        };
        let versions = vec![make("wrong-game", "release", "1.20.1"), make("alpha", "alpha", "1.21.1"), make("beta", "beta", "1.21.1")];
        assert_eq!(preferred_modrinth_version_index(&versions, &manifest, Some("dependency"), false), Some(2));
    }

    #[test]
    fn modrinth_dependency_selection_uses_alpha_only_as_last_resort() {
        let manifest = crate::fme::Manifest {
            schema: crate::fme::MANIFEST_SCHEMA,
            pack: crate::fme::PackMetadata { id: "test".into(), name: "Test".into(), version: "1".into(), summary: None, authors: vec![] },
            minecraft: crate::fme::MinecraftTarget { version: "1.21.1".into(), loader: Loader::Fabric, loader_version: None },
            mods: vec![],
        };
        let make = |id: &str, kind: &str| ModrinthVersion {
            id: id.into(), project_id: "dependency".into(),
            game_versions: vec!["1.21.1".into()], loaders: vec!["fabric".into()],
            files: vec![], dependencies: vec![], version_type: kind.into(),
            name: String::new(), version_number: id.into(), date_published: String::new(),
        };
        let versions = vec![make("archived", "archived"), make("alpha", "alpha")];
        assert_eq!(preferred_modrinth_version_index(&versions, &manifest, Some("dependency"), false), Some(1));
        assert_eq!(preferred_modrinth_version_index(&versions, &manifest, Some("dependency"), true), Some(0));
    }

    #[test]
    fn maps_loader_ids_for_modrinth() {
        assert_eq!(loader_id(&Loader::NeoForge), "neoforge");
        assert_eq!(loader_id(&Loader::Fabric), "fabric");
        assert_eq!(loader_id(&Loader::Vanilla), "vanilla");
    }

    #[test]
    fn rejects_non_https_artifact_urls() {
        assert!(validate_artifact_url("http://cdn.example.org/mod.jar").is_err());
        assert!(validate_artifact_url("https://cdn.example.org/mod.jar").is_ok());
        assert!(validate_artifact_url("https://user:pass@cdn.example.org/mod.jar").is_err());
    }

    #[test]
    fn reuses_cached_artifacts_only_after_hash_verification() {
        use sha2::{Digest, Sha256};
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-fme-cache-test-{}-{nonce}", std::process::id()));
        let cached = root.join("mods/test.jar");
        let staged = root.join("stage/test.artifact");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        let bytes = b"cached verified mod artifact";
        std::fs::write(&cached, bytes).unwrap();
        let digest = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let artifact = ResolvedArtifact {
            provider: Provider::Modrinth,
            project_id: "project123".into(),
            version_id: "version123".into(),
            filename: "test.jar".into(),
            url: "https://cdn.example.org/test.jar".into(),
            destination: "mods/test.jar".into(),
            size: bytes.len() as u64,
            hashes: BTreeMap::from([("sha256".into(), digest.clone())]),
            sha256: Some(digest.clone()),
            primary: true,
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let reused = runtime.block_on(stage_verified_cached_artifact(&cached, &staged, &artifact)).unwrap();
        assert_eq!(reused.as_deref(), Some(digest.as_str()));
        assert_eq!(std::fs::read(&staged).unwrap(), bytes);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ignores_tampered_cached_artifacts() {
        use sha2::{Digest, Sha256};
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-fme-cache-bad-{}-{nonce}", std::process::id()));
        let cached = root.join("mods/test.jar");
        let staged = root.join("stage/test.artifact");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"tampered").unwrap();
        let expected = Sha256::digest(b"correct file").iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let artifact = ResolvedArtifact {
            provider: Provider::Modrinth,
            project_id: "project123".into(),
            version_id: "version123".into(),
            filename: "test.jar".into(),
            url: "https://cdn.example.org/test.jar".into(),
            destination: "mods/test.jar".into(),
            size: b"correct file".len() as u64,
            hashes: BTreeMap::from([("sha256".into(), expected.clone())]),
            sha256: Some(expected),
            primary: true,
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let reused = runtime.block_on(stage_verified_cached_artifact(&cached, &staged, &artifact)).unwrap();
        assert!(reused.is_none());
        assert!(!staged.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_path_like_filenames() {
        assert!(validate_filename("../mod.jar").is_err());
        assert!(validate_filename("folder/mod.jar").is_err());
        assert!(validate_filename("mod.jar").is_ok());
    }
}


/// Download resolved artifacts into an instance directory, verify their provider
/// hashes and calculated SHA-256, then publish the files and native lockfile.
/// Downloads are bounded to four concurrent transfers and are staged before any
/// destination is modified.
async fn stage_verified_cached_artifact(
    cached_path: &std::path::Path,
    stage_path: &std::path::Path,
    artifact: &ResolvedArtifact,
) -> Result<Option<String>, ResolveError> {
    use sha1::Sha1;
    use sha2::{Digest, Sha256, Sha512};
    use md5::Md5;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let metadata = match tokio::fs::symlink_metadata(cached_path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ResolveError(format!("could not inspect reusable artifact: {error}"))),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() != artifact.size {
        return Ok(None);
    }
    let mut input = tokio::fs::File::open(cached_path).await
        .map_err(|error| ResolveError(format!("could not open reusable artifact: {error}")))?;
    let mut output = tokio::fs::OpenOptions::new().write(true).create_new(true).open(stage_path).await
        .map_err(|error| ResolveError(format!("could not create cached artifact staging file: {error}")))?;
    let mut sha256 = Sha256::new();
    let mut sha1 = Sha1::new();
    let mut sha512 = Sha512::new();
    let mut md5 = Md5::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer).await
            .map_err(|error| ResolveError(format!("could not read reusable artifact: {error}")))?;
        if count == 0 { break; }
        total = total.checked_add(count as u64)
            .ok_or_else(|| ResolveError("reusable artifact size overflow".into()))?;
        if total > artifact.size {
            let _ = tokio::fs::remove_file(stage_path).await;
            return Ok(None);
        }
        let chunk = &buffer[..count];
        sha256.update(chunk);
        sha1.update(chunk);
        sha512.update(chunk);
        md5.update(chunk);
        output.write_all(chunk).await
            .map_err(|error| ResolveError(format!("could not stage reusable artifact: {error}")))?;
    }
    output.flush().await.map_err(|error| ResolveError(format!("could not flush reusable artifact: {error}")))?;
    output.sync_all().await.map_err(|error| ResolveError(format!("could not sync reusable artifact: {error}")))?;
    drop(output);
    if total != artifact.size {
        let _ = tokio::fs::remove_file(stage_path).await;
        return Ok(None);
    }
    let digest256 = sha256.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let digest1 = sha1.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let digest512 = sha512.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let digest_md5 = md5.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    for (algorithm, actual) in [("sha1", digest1.as_str()), ("sha512", digest512.as_str()), ("sha256", digest256.as_str()), ("md5", digest_md5.as_str())] {
        if let Some(expected) = artifact.hashes.get(algorithm) {
            if !actual.eq_ignore_ascii_case(expected) {
                let _ = tokio::fs::remove_file(stage_path).await;
                return Ok(None);
            }
        }
    }
    if artifact.sha256.as_deref().is_some_and(|expected| !digest256.eq_ignore_ascii_case(expected)) {
        let _ = tokio::fs::remove_file(stage_path).await;
        return Ok(None);
    }
    Ok(Some(digest256))
}

pub async fn download_and_lock(
    manifest: &Manifest,
    manifest_bytes: &[u8],
    resolution: &Resolution,
    instance_root: &std::path::Path,
) -> Result<crate::fme::Lockfile, ResolveError> {
    download_and_lock_internal(manifest, manifest_bytes, resolution, instance_root, None).await
}

/// As above, but reuse already-installed artifacts beneath `reuse_root` when
/// their size and all published provider hashes still match the selected version.
pub async fn download_and_lock_reusing(
    manifest: &Manifest,
    manifest_bytes: &[u8],
    resolution: &Resolution,
    instance_root: &std::path::Path,
    reuse_root: &std::path::Path,
) -> Result<crate::fme::Lockfile, ResolveError> {
    download_and_lock_internal(manifest, manifest_bytes, resolution, instance_root, Some(reuse_root)).await
}

async fn download_and_lock_internal(
    manifest: &Manifest,
    manifest_bytes: &[u8],
    resolution: &Resolution,
    instance_root: &std::path::Path,
    reuse_root: Option<&std::path::Path>,
) -> Result<crate::fme::Lockfile, ResolveError> {
    use futures_util::{stream, StreamExt};
    use sha1::Sha1;
    use sha2::{Digest, Sha256, Sha512};
    use md5::Md5;
    use std::{fs, io, path::{Component, PathBuf}, time::{SystemTime, UNIX_EPOCH}};
    use tokio::io::AsyncWriteExt;

    if resolution.minecraft_version != manifest.minecraft.version
        || resolution.loader != loader_id(&manifest.minecraft.loader)
    {
        return Err(ResolveError("resolution target does not match the supplied manifest".into()));
    }
    let root_meta = fs::symlink_metadata(instance_root)
        .map_err(|error| ResolveError(format!("could not inspect instance directory: {error}")))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(ResolveError("instance directory must be a real directory, not a symbolic link".into()));
    }
    if resolution.artifacts.len() != manifest.mods.len() {
        return Err(ResolveError("resolved artifact count does not match manifest dependencies".into()));
    }
    for artifact in &resolution.artifacts {
        let path = PathBuf::from(&artifact.destination);
        if artifact.destination.is_empty() || path.is_absolute()
            || path.components().any(|part| !matches!(part, Component::Normal(_)))
            || artifact.destination.contains('\\') || artifact.destination.contains(':')
        {
            return Err(ResolveError(format!("unsafe artifact destination: {}", artifact.destination)));
        }
    }

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|error| ResolveError(error.to_string()))?.as_nanos();
    let staging = instance_root.join(format!(".fme-staging-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging)
        .map_err(|error| ResolveError(format!("could not create FME staging directory: {error}")))?;

    let reuse_root = reuse_root.map(std::path::Path::to_path_buf);
    let client = Client::builder().user_agent("Ferrum-Launcher/FME")
        .https_only(true).build()
        .map_err(|error| ResolveError(format!("could not create download client: {error}")))?;

    let curseforge_key = if resolution.artifacts.iter().any(|item| item.provider == Provider::CurseForge) {
        Some(curseforge_api_key()?)
    } else {
        None
    };
    let downloads = stream::iter(resolution.artifacts.iter().cloned().enumerate().map(|(index, artifact)| {
        let client = client.clone();
        let curseforge_key = curseforge_key.clone();
        let reuse_root = reuse_root.clone();
        let stage_path = staging.join(format!("{index}.artifact"));
        async move {
            let result = async {
                if let Some(reuse_root) = reuse_root.as_ref() {
                    let reusable_path = reuse_root.join(&artifact.destination);
                    if let Some(digest) = stage_verified_cached_artifact(&reusable_path, &stage_path, &artifact).await? {
                        return Ok::<_, ResolveError>((index, artifact, digest));
                    }
                }
                validate_artifact_url(&artifact.url)?;
                validate_filename(&artifact.filename)?;
                if artifact.size == 0 || artifact.size > 2 * 1024 * 1024 * 1024 {
                    return Err(ResolveError(format!("artifact {} has an unsupported size", artifact.filename)));
                }
                let mut request = client.get(&artifact.url);
                if artifact.provider == Provider::CurseForge {
                    let host = Url::parse(&artifact.url).ok().and_then(|url| url.host_str().map(str::to_ascii_lowercase))
                        .ok_or_else(|| ResolveError("CurseForge returned an invalid download host".into()))?;
                    if !(host == "forgecdn.net" || host.ends_with(".forgecdn.net")
                        || host == "curseforge.com" || host.ends_with(".curseforge.com")) {
                        return Err(ResolveError(format!("refusing to send the CurseForge credential to untrusted download host {host}")));
                    }
                    let key = curseforge_key.as_deref()
                        .ok_or_else(|| ResolveError("CurseForge credential is unavailable".into()))?;
                    request = request.header("x-api-key", key);
                }
                let response = request.send().await
                    .map_err(|error| ResolveError(format!("download failed for {}: {error}", artifact.filename)))?
                    .error_for_status()
                    .map_err(|error| ResolveError(format!("download failed for {}: {error}", artifact.filename)))?;
                if response.content_length().is_some_and(|length| length != artifact.size) {
                    return Err(ResolveError(format!("server-reported size mismatch for {}", artifact.filename)));
                }
                let mut output = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&stage_path).await
                    .map_err(|error| ResolveError(format!("could not create staged artifact: {error}")))?;
                let mut sha256 = Sha256::new();
                let mut sha1 = Sha1::new();
                let mut sha512 = Sha512::new();
                let mut md5 = Md5::new();
                let mut total = 0u64;
                let mut body = response.bytes_stream();
                while let Some(chunk) = body.next().await {
                    let chunk = chunk.map_err(|error| ResolveError(format!("download stream failed for {}: {error}", artifact.filename)))?;
                    total = total.checked_add(chunk.len() as u64)
                        .ok_or_else(|| ResolveError("download size overflow".into()))?;
                    if total > artifact.size {
                        return Err(ResolveError(format!("download exceeded expected size for {}", artifact.filename)));
                    }
                    sha256.update(&chunk);
                    sha1.update(&chunk);
                    sha512.update(&chunk);
                    md5.update(&chunk);
                    output.write_all(&chunk).await
                        .map_err(|error| ResolveError(format!("could not write staged artifact: {error}")))?;
                }
                output.flush().await.map_err(|error| ResolveError(format!("could not flush staged artifact: {error}")))?;
                output.sync_all().await.map_err(|error| ResolveError(format!("could not sync staged artifact: {error}")))?;
                drop(output);
                if total != artifact.size {
                    return Err(ResolveError(format!("download size mismatch for {}: expected {}, received {}", artifact.filename, artifact.size, total)));
                }
                let digest256 = sha256.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
                let digest1 = sha1.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
                let digest512 = sha512.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
                let digest_md5 = md5.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
                for (algorithm, actual) in [("sha1", digest1.as_str()), ("sha512", digest512.as_str()), ("sha256", digest256.as_str()), ("md5", digest_md5.as_str())] {
                    if let Some(expected) = artifact.hashes.get(algorithm) {
                        if !actual.eq_ignore_ascii_case(expected) {
                            return Err(ResolveError(format!("{algorithm} verification failed for {}", artifact.filename)));
                        }
                    }
                }
                Ok::<_, ResolveError>((index, artifact, digest256))
            }.await;
            (stage_path, result)
        }
    })).buffer_unordered(4).collect::<Vec<_>>().await;

    let mut verified = Vec::with_capacity(downloads.len());
    let mut first_error = None;
    for (stage_path, result) in downloads {
        match result {
            Ok(item) => verified.push(item),
            Err(error) => {
                first_error.get_or_insert(error);
                let _ = fs::remove_file(stage_path);
            }
        }
    }
    if let Some(error) = first_error {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    verified.sort_by_key(|item| item.0);

    let mut lock_entries = Vec::with_capacity(verified.len());
    let mut published = Vec::<PathBuf>::new();
    let publish_result = (|| -> Result<(), ResolveError> {
        for (index, artifact, digest256) in &verified {
            let relative = PathBuf::from(&artifact.destination);
            let mut parent = instance_root.to_path_buf();
            let components = relative.components().collect::<Vec<_>>();
            for component in &components[..components.len().saturating_sub(1)] {
                parent.push(component.as_os_str());
                match fs::symlink_metadata(&parent) {
                    Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
                        return Err(ResolveError(format!("unsafe destination parent: {}", parent.display()))),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound =>
                        fs::create_dir(&parent).map_err(|e| ResolveError(format!("could not create destination directory: {e}")))?,
                    Err(error) => return Err(ResolveError(format!("could not inspect destination directory: {error}"))),
                }
            }
            let destination = instance_root.join(&relative);
            if fs::symlink_metadata(&destination).is_ok() {
                return Err(ResolveError(format!("refusing to overwrite existing managed file: {}", artifact.destination)));
            }
            let staged = staging.join(format!("{index}.artifact"));
            fs::rename(&staged, &destination)
                .map_err(|error| ResolveError(format!("could not publish {}: {error}", artifact.destination)))?;
            published.push(destination);
            lock_entries.push(crate::fme::LockEntry {
                provider: artifact.provider.clone(),
                project_id: artifact.project_id.clone(),
                version_id: artifact.version_id.clone(),
                path: artifact.destination.clone(),
                url: artifact.url.clone(),
                sha256: digest256.clone(),
                size: artifact.size,
                filename: artifact.filename.clone(),
            });
        }
        let lock = crate::fme::Lockfile::from_resolved(manifest, manifest_bytes, lock_entries.clone())
            .map_err(|issues| ResolveError(issues.into_iter().map(|item| format!("{}: {}", item.field, item.message)).collect::<Vec<_>>().join("; ")))?;
        let lock_path = instance_root.join(crate::fme::LOCK_FILE);
        if fs::symlink_metadata(&lock_path).is_ok() {
            return Err(ResolveError("refusing to overwrite an existing FME lockfile; remove it or use an update operation".into()));
        }
        let lock_temp = staging.join(crate::fme::LOCK_FILE);
        fs::write(&lock_temp, lock.to_toml().map_err(|issues| ResolveError(issues.into_iter().map(|item| item.message).collect::<Vec<_>>().join("; ")))?)
            .map_err(|error| ResolveError(format!("could not write staged lockfile: {error}")))?;
        fs::rename(&lock_temp, &lock_path)
            .map_err(|error| ResolveError(format!("could not publish FME lockfile: {error}")))?;
        Ok(())
    })();

    if let Err(error) = publish_result {
        for path in published.iter().rev() { let _ = fs::remove_file(path); }
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let lock = crate::fme::Lockfile::from_resolved(manifest, manifest_bytes, verified.into_iter().map(|(_, artifact, digest256)| {
        crate::fme::LockEntry {
            provider: artifact.provider,
            project_id: artifact.project_id,
            version_id: artifact.version_id,
            path: artifact.destination,
            url: artifact.url,
            sha256: digest256,
            size: artifact.size,
            filename: artifact.filename,
        }
    }).collect()).map_err(|issues| ResolveError(issues.into_iter().map(|item| item.message).collect::<Vec<_>>().join("; ")))?;
    let _ = fs::remove_dir_all(&staging);
    Ok(lock)
}


/// Search Modrinth mod projects for a native FME project target.
pub async fn search_modrinth_projects(
    query: &str, manifest: &Manifest, limit: u32,
) -> Result<Vec<serde_json::Value>, ResolveError> {
    let query = query.trim();
    if query.is_empty() || query.len() > 200 || query.chars().any(char::is_control) {
        return Err(ResolveError("search query must contain 1–200 printable characters".into()));
    }
    let client = Client::builder().user_agent("Ferrum-Launcher/FME").https_only(true).build()
        .map_err(|error| ResolveError(format!("could not create provider client: {error}")))?;
    let mut facets = vec![
        vec!["project_type:mod".to_owned()],
        vec![format!("versions:{}", manifest.minecraft.version)],
    ];
    if manifest.minecraft.loader != Loader::Vanilla {
        facets.push(vec![format!("categories:{}", loader_id(&manifest.minecraft.loader))]);
    }
    let facets_json = serde_json::to_string(&facets)
        .map_err(|error| ResolveError(format!("could not encode Modrinth search filters: {error}")))?;
    let limit_text = limit.clamp(1, 50).to_string();
    let response = client.get(format!("{MODRINTH_API}/search"))
        .query(&[("query", query), ("limit", limit_text.as_str())])
        .query(&[("facets", facets_json.as_str())])
        .send().await.map_err(|error| ResolveError(format!("Modrinth search failed: {error}")))?
        .error_for_status().map_err(|error| ResolveError(format!("Modrinth search failed: {error}")))?;
    let bytes = response.bytes().await.map_err(|error| ResolveError(format!("could not read Modrinth search: {error}")))?;
    if bytes.len() > MAX_VERSION_RESPONSE { return Err(ResolveError("Modrinth search response is too large".into())); }
    let payload: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| ResolveError(format!("invalid Modrinth search response: {error}")))?;
    Ok(payload.get("hits").and_then(serde_json::Value::as_array).into_iter().flatten()
        .filter_map(|hit| {
            let id = hit.get("project_id")?.as_str()?;
            Some(serde_json::json!({
                "provider":"modrinth", "project_id":id,
                "slug":hit.get("slug").and_then(|v|v.as_str()).unwrap_or(""),
                "name":hit.get("title").and_then(|v|v.as_str()).unwrap_or(""),
                "summary":hit.get("description").and_then(|v|v.as_str()).unwrap_or(""),
                "downloads":hit.get("downloads").and_then(|v|v.as_u64()).unwrap_or(0),
                "icon_url":hit.get("icon_url").and_then(|v|v.as_str())
            }))
        }).collect())
}

/// List exact Modrinth versions compatible with an FME project's game and loader.
pub async fn list_modrinth_project_versions(
    project_id: &str, manifest: &Manifest, limit: u32,
) -> Result<Vec<serde_json::Value>, ResolveError> {
    if project_id.trim().is_empty() || project_id.len() > 128 || project_id.chars().any(char::is_control) {
        return Err(ResolveError("invalid Modrinth project ID".into()));
    }
    let client = Client::builder().user_agent("Ferrum-Launcher/FME").https_only(true).build()
        .map_err(|error| ResolveError(format!("could not create provider client: {error}")))?;
    let endpoint = format!("{MODRINTH_API}/project/{}/version", project_id.trim());
    let response = client.get(endpoint)
        .query(&[("game_versions", serde_json::json!([manifest.minecraft.version]).to_string()),
                 ("loaders", serde_json::json!([loader_id(&manifest.minecraft.loader)]).to_string())])
        .send().await.map_err(|error| ResolveError(format!("Modrinth version lookup failed: {error}")))?
        .error_for_status().map_err(|error| ResolveError(format!("Modrinth version lookup failed: {error}")))?;
    let bytes = response.bytes().await.map_err(|error| ResolveError(format!("could not read Modrinth versions: {error}")))?;
    if bytes.len() > MAX_VERSION_RESPONSE { return Err(ResolveError("Modrinth versions response is too large".into())); }
    let versions: Vec<ModrinthVersion> = serde_json::from_slice(&bytes)
        .map_err(|error| ResolveError(format!("invalid Modrinth versions response: {error}")))?;
    Ok(versions.into_iter().take(limit.clamp(1, 100) as usize).map(|version| serde_json::json!({
        "provider":"modrinth", "project_id":version.project_id, "version_id":version.id,
        "name":version.name, "version_number":version.version_number,
        "version_type":version.version_type, "date_published":version.date_published,
        "game_versions":version.game_versions, "loaders":version.loaders,
        "files":version.files.iter().map(|file| serde_json::json!({"filename":file.filename,"primary":file.primary})).collect::<Vec<_>>(),
        "install_path":version.files.iter().find(|file|file.primary).or_else(||version.files.first())
            .map(|file|format!("mods/{}",file.filename)).unwrap_or_default()
    })).collect())
}

/// Search CurseForge mods using the API key configured in Minecraft settings.
pub async fn search_curseforge_projects(
    query: &str, manifest: &Manifest, api_key: &str, limit: u32,
) -> Result<Vec<serde_json::Value>, ResolveError> {
    let query = query.trim();
    if query.is_empty() || query.len() > 200 || query.chars().any(char::is_control) {
        return Err(ResolveError("search query must contain 1–200 printable characters".into()));
    }
    let client = Client::builder().user_agent("Ferrum-Launcher/FME").https_only(true).build()
        .map_err(|error| ResolveError(format!("could not create provider client: {error}")))?;
    let mut request = client.get(format!("{CURSEFORGE_API}/mods/search"))
        .header("x-api-key", api_key)
        .query(&[("gameId", "432"), ("classId", "6"), ("searchFilter", query),
                 ("gameVersion", manifest.minecraft.version.as_str()),
                 ("pageSize", &limit.clamp(1, 50).to_string())]);
    if let Some(loader) = curseforge_loader_type(&manifest.minecraft.loader) {
        request = request.query(&[("modLoaderType", loader.to_string())]);
    }
    let response = request.send().await.map_err(|error| ResolveError(format!("CurseForge search failed: {error}")))?
        .error_for_status().map_err(|error| ResolveError(format!("CurseForge search failed: {error}")))?;
    let bytes = response.bytes().await.map_err(|error| ResolveError(format!("could not read CurseForge search: {error}")))?;
    if bytes.len() > MAX_VERSION_RESPONSE { return Err(ResolveError("CurseForge search response is too large".into())); }
    let payload: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| ResolveError(format!("invalid CurseForge search response: {error}")))?;
    Ok(payload.get("data").and_then(serde_json::Value::as_array).into_iter().flatten()
        .filter_map(|item| {
            let id = item.get("id")?.as_u64()?;
            Some(serde_json::json!({
                "provider":"curseforge", "project_id":id.to_string(),
                "name":item.get("name").and_then(|v|v.as_str()).unwrap_or(""),
                "summary":item.get("summary").and_then(|v|v.as_str()).unwrap_or(""),
                "downloads":item.get("downloadCount").and_then(|v|v.as_u64()).unwrap_or(0),
                "icon_url":item.get("logo").and_then(|v|v.get("url")).and_then(|v|v.as_str())
            }))
        }).collect())
}

/// List CurseForge file IDs compatible with the target Minecraft version and loader.
pub async fn list_curseforge_project_versions(
    project_id: &str, manifest: &Manifest, api_key: &str, limit: u32,
) -> Result<Vec<serde_json::Value>, ResolveError> {
    let id: u64 = project_id.parse().map_err(|_| ResolveError("CurseForge project ID must be numeric".into()))?;
    if id == 0 { return Err(ResolveError("CurseForge project ID must be positive".into())); }
    let client = Client::builder().user_agent("Ferrum-Launcher/FME").https_only(true).build()
        .map_err(|error| ResolveError(format!("could not create provider client: {error}")))?;
    let mut request = client.get(format!("{CURSEFORGE_API}/mods/{id}/files"))
        .header("x-api-key", api_key)
        .query(&[("gameVersion", manifest.minecraft.version.as_str()),
                 ("pageSize", &limit.clamp(1, 100).to_string()),
                 ("sortField", "2"), ("sortOrder", "desc")]);
    if let Some(loader) = curseforge_loader_type(&manifest.minecraft.loader) {
        request = request.query(&[("modLoaderType", loader.to_string())]);
    }
    let response = request.send().await.map_err(|error| ResolveError(format!("CurseForge file lookup failed: {error}")))?
        .error_for_status().map_err(|error| ResolveError(format!("CurseForge file lookup failed: {error}")))?;
    let bytes = response.bytes().await.map_err(|error| ResolveError(format!("could not read CurseForge files: {error}")))?;
    if bytes.len() > MAX_VERSION_RESPONSE { return Err(ResolveError("CurseForge files response is too large".into())); }
    let payload: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| ResolveError(format!("invalid CurseForge files response: {error}")))?;
    Ok(payload.get("data").and_then(serde_json::Value::as_array).into_iter().flatten()
        .filter_map(|file| {
            let id = file.get("id")?.as_u64()?;
            Some(serde_json::json!({
                "provider":"curseforge", "project_id":project_id, "version_id":id.to_string(),
                "name":file.get("displayName").and_then(|v|v.as_str()).unwrap_or_else(||file.get("fileName").and_then(|v|v.as_str()).unwrap_or("")),
                "file_name":file.get("fileName").and_then(|v|v.as_str()).unwrap_or(""),
                "install_path":format!("mods/{}",file.get("fileName").and_then(|v|v.as_str()).unwrap_or("")),
                "release_type":file.get("releaseType").and_then(|v|v.as_u64()).unwrap_or(0),
                "date_published":file.get("fileDate").and_then(|v|v.as_str()).unwrap_or("")
            }))
        }).collect())
}
