use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

const GAME_DOMAIN: &str = "masseffectlegendaryedition";
#[derive(Debug, Deserialize)]
struct DownloadLinksResponse {
    data: DownloadLinks,
}

#[derive(Debug, Deserialize)]
struct DownloadLinks {
    links: Vec<DownloadLink>,
}

#[derive(Debug, Deserialize)]
struct DownloadLink {
    url: String,
}

fn data_root() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))
        .filter(|path| path.is_absolute())
        .ok_or("Ferrum could not resolve the user's data directory")?;
    Ok(base.join("ferrum/mass-effect/lmp-updates"))
}

fn safe_version(value: &str) -> String {
    let cleaned: String = value.chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_'))
        .take(48)
        .collect();
    if cleaned.is_empty() { "unknown".into() } else { cleaned }
}

fn staging_directory(root: &Path) -> Result<PathBuf, String> {
    let canonical = root.canonicalize()
        .map_err(|error| format!("cannot resolve the selected LMP installation: {error}"))?;
    if !canonical.is_dir() {
        return Err("the selected LMP installation is not a directory".into());
    }
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let key: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let directory = data_root()?.join(key);
    fs::create_dir_all(&directory)
        .map_err(|error| format!("cannot create the LMP update staging directory: {error}"))?;
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("cannot inspect the LMP update staging directory: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("the LMP update staging path is not a real directory".into());
    }
    #[cfg(unix)]
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot secure the LMP update staging directory: {error}"))?;
    Ok(directory)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|error| format!("cannot verify downloaded archive: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|error| format!("cannot hash downloaded archive: {error}"))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn download_links(client: &Client, api_key: &str, file_id: &str) -> Result<Vec<String>, String> {
    if file_id.is_empty() || !file_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("Nexus returned an invalid file ID: {file_id}"));
    }
    let url = format!(
        "https://api.nexusmods.com/v3/games/{GAME_DOMAIN}/mod-file-versions/{file_id}/download-link"
    );
    let response = client.get(url)
        .header("apikey", api_key)
        .header("Application-Name", "Ferrum")
        .header("Application-Version", env!("CARGO_PKG_VERSION"))
        .send()
        .map_err(|error| format!("could not request a Nexus download link for file {file_id}: {error}"))?;

    if response.status() == reqwest::StatusCode::FORBIDDEN {
        return Err(format!(
            "Nexus denied direct download access for file {file_id}. Direct API downloads require a Premium account or a file eligible for direct download. Free-account downloads need the short-lived key and expires values from that file's Nexus 'Download with Manager' link; that fallback is not yet connected."
        ));
    }
    if !response.status().is_success() {
        return Err(format!(
            "Nexus download-link request for file {file_id} returned HTTP {}.",
            response.status()
        ));
    }

    let payload: DownloadLinksResponse = response.json()
        .map_err(|error| format!("Nexus returned an invalid download-link response for file {file_id}: {error}"))?;
    let links: Vec<String> = payload.data.links.into_iter()
        .filter_map(|link| {
            let parsed = reqwest::Url::parse(&link.url).ok()?;
            (parsed.scheme() == "https" && parsed.host_str().is_some()).then_some(link.url)
        })
        .collect();
    if links.is_empty() {
        return Err(format!("Nexus returned no usable HTTPS download links for file {file_id}."));
    }
    Ok(links)
}

fn download_archive(
    client: &Client,
    links: &[String],
    destination: &Path,
    expected_size: Option<u64>,
    file_id: &str,
) -> Result<(u64, String), String> {
    let temporary = destination.with_extension("part");
    if let Ok(metadata) = fs::symlink_metadata(&temporary) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err("the temporary download path is not a regular file".into());
        }
        fs::remove_file(&temporary).map_err(|error| format!("cannot clear an incomplete download: {error}"))?;
    }

    let mut last_error = None;
    for link in links {
        let mut response = match client.get(link).send() {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                last_error = Some(format!("CDN returned HTTP {}", response.status()));
                continue;
            }
            Err(error) => {
                last_error = Some(format!("CDN request failed: {error}"));
                continue;
            }
        };
        if let (Some(expected), Some(actual)) = (expected_size, response.content_length()) {
            if expected != actual {
                last_error = Some(format!("Nexus catalogue expected {expected} bytes but CDN advertised {actual} bytes"));
                continue;
            }
        }

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut output = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) => return Err(format!("cannot create staged update archive: {error}")),
        };
        let copied = match io::copy(&mut response, &mut output) {
            Ok(bytes) => bytes,
            Err(error) => {
                drop(output);
                let _ = fs::remove_file(&temporary);
                last_error = Some(format!("download of Nexus file {file_id} failed: {error}"));
                continue;
            }
        };
        if let Some(expected) = expected_size {
            if copied != expected {
                drop(output);
                let _ = fs::remove_file(&temporary);
                last_error = Some(format!("download of file {file_id} was incomplete: expected {expected} bytes, received {copied}"));
                continue;
            }
        }
        output.sync_all().map_err(|error| format!("cannot flush staged update archive: {error}"))?;
        drop(output);
        fs::rename(&temporary, destination)
            .map_err(|error| format!("cannot finalise staged update archive: {error}"))?;
        let digest = sha256_file(destination)?;
        return Ok((copied, digest));
    }

    Err(last_error.unwrap_or_else(|| "all Nexus CDN locations failed".into()))
}

/// Download every planned incremental update to a private staging directory.
/// Archives are never extracted or applied by this operation.
pub fn download_updates(installed_version: &str, api_key: &str, root: &Path) -> Result<Value, String> {
    let plan = super::lmp_update_chain::check_updates(installed_version)?;
    let steps = plan.get("steps").and_then(Value::as_array)
        .ok_or("the Nexus update planner returned an invalid step list")?;
    if steps.is_empty() {
        return Ok(json!({
            "status": "up_to_date",
            "message": plan.get("message").and_then(Value::as_str).unwrap_or("LMP is already up to date."),
            "files": []
        }));
    }

    let api_key = api_key.trim();
    if api_key.is_empty() || api_key.len() > 512 || api_key.chars().any(char::is_control) {
        return Err("Enter a valid personal Nexus Mods API key. Ferrum does not store this key.".into());
    }

    let directory = staging_directory(root)?;
    let client = Client::builder()
        .timeout(Duration::from_secs(60 * 30))
        .connect_timeout(Duration::from_secs(20))
        .user_agent(concat!("Ferrum-Mass-Effect/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("could not initialise the Nexus downloader: {error}"))?;

    let mut downloaded = Vec::new();
    for step in steps {
        let file_id = step.get("file_id").and_then(Value::as_str)
            .ok_or("the Nexus update plan contains a file without an ID")?;
        let version = step.get("version").and_then(Value::as_str).unwrap_or("unknown");
        let expected_size = step.get("size_in_bytes").and_then(Value::as_u64);
        let destination = directory.join(format!("lmp-update-{file_id}-{}.archive", safe_version(version)));

        if let Ok(metadata) = fs::symlink_metadata(&destination) {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(format!("refusing to overwrite a non-regular staged path for Nexus file {file_id}"));
            }
            if expected_size.is_some_and(|size| size == metadata.len()) {
                downloaded.push(json!({
                    "file_id": file_id,
                    "version": version,
                    "path": destination,
                    "size_in_bytes": metadata.len(),
                    "sha256": sha256_file(&destination)?,
                    "already_staged": true
                }));
                continue;
            }
            fs::remove_file(&destination)
                .map_err(|error| format!("cannot replace the previous staged file {file_id}: {error}"))?;
        }

        let links = download_links(&client, api_key, file_id)?;
        let (size, sha256) = download_archive(&client, &links, &destination, expected_size, file_id)
            .map_err(|error| format!("{error} Previously completed downloads remain staged in {}.", directory.display()))?;
        downloaded.push(json!({
            "file_id": file_id,
            "version": version,
            "path": destination,
            "size_in_bytes": size,
            "sha256": sha256,
            "already_staged": false
        }));
    }

    let downloaded_count = downloaded.len();
    let directory_display = directory.display().to_string();
    let mut message = vec![
        format!("Downloaded {downloaded_count} incremental update archive(s) in Nexus chain order."),
        format!("Staging directory: {directory_display}"),
        "The archives have not been extracted or applied.".to_owned(),
    ];
    for file in &downloaded {
        let file_id = file.get("file_id").and_then(Value::as_str).unwrap_or("unknown");
        let version = file.get("version").and_then(Value::as_str).unwrap_or("unknown");
        let path = file.get("path").and_then(Value::as_str).unwrap_or("unknown path");
        let size = file.get("size_in_bytes").and_then(Value::as_u64).unwrap_or(0);
        message.push(format!("LMP {version} (Nexus file {file_id}): {path} ({size} bytes)"));
    }
    Ok(json!({
        "status": "downloaded",
        "installed_version": installed_version,
        "target_version": plan.get("target_version").and_then(Value::as_str).unwrap_or(installed_version),
        "staging_directory": directory_display,
        "files": downloaded,
        "message": message.join("\n")
    }))
}

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitises_versions_for_staged_filenames() {
        assert_eq!(safe_version("1.0.36-beta/../../tmp"), "1.0.36-beta....tmp");
        assert_eq!(safe_version(""), "unknown");
    }

    #[test]
    fn staging_path_is_scoped_to_installation_without_using_raw_path() {
        let root = std::env::temp_dir().join(format!("ferrum-nexus-stage-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let directory = staging_directory(&root).unwrap();
        assert!(directory.starts_with(data_root().unwrap()));
        assert!(!directory.to_string_lossy().contains(&root.to_string_lossy().to_string()));
        fs::remove_dir_all(root).unwrap();
        let _ = fs::remove_dir_all(directory);
    }
}
