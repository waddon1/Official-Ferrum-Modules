//! Optional ME3Tweaks Mod Manager fallback for Linux/Proton.
//! Ferrum's native LMP installer and official Delta updater remain the preferred path.

use reqwest::blocking::Client;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const RELEASES_API: &str = "https://api.github.com/repos/ME3Tweaks/ME3TweaksModManager/releases?per_page=50";
const MIN_VERSION: [u32; 3] = [10, 0, 2];
const MAX_API_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 160 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct ManagerLaunchResult {
    pub status: String,
    pub version: Option<String>,
    pub executable: String,
    pub process_id: u32,
    pub proton_tool: String,
    pub selection_source: String,
    pub explanation: String,
}

fn version_parts(tag: &str) -> Option<Vec<u32>> {
    tag.trim().trim_start_matches(['v', 'V']).split('.').map(|part| {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
        part.parse::<u32>().ok()
    }).collect()
}

fn compare_versions(left: &[u32], right: &[u32]) -> std::cmp::Ordering {
    for index in 0..left.len().max(right.len()) {
        let ordering = left.get(index).copied().unwrap_or(0)
            .cmp(&right.get(index).copied().unwrap_or(0));
        if ordering != std::cmp::Ordering::Equal { return ordering; }
    }
    std::cmp::Ordering::Equal
}

fn module_data_root() -> Result<PathBuf, String> {
    let base = if let Some(value) = env::var_os("XDG_DATA_HOME") {
        PathBuf::from(value)
    } else {
        env::var_os("HOME").map(PathBuf::from)
            .ok_or("HOME and XDG_DATA_HOME are both unavailable")?
            .join(".local/share")
    };
    if !base.is_absolute() { return Err("XDG data directory must be absolute".into()); }
    Ok(base.join("ferrum/mass-effect/me3tweaks-manager"))
}

fn cache_root() -> Result<PathBuf, String> {
    let root = module_data_root()?;
    fs::create_dir_all(&root).map_err(|e| format!("cannot create Manager cache: {e}"))?;
    let metadata = fs::symlink_metadata(&root).map_err(|e| format!("cannot inspect Manager cache: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Manager cache must be a real directory, not a symbolic link".into());
    }
    root.canonicalize().map_err(|e| format!("cannot resolve Manager cache: {e}"))
}

fn client() -> Result<Client, String> {
    Client::builder()
        .user_agent(concat!("Ferrum-Mass-Effect/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| format!("cannot configure Manager download client: {e}"))
}

fn latest_installer() -> Result<(String, String, u64, String), String> {
    let response = client()?.get(RELEASES_API).send()
        .map_err(|e| format!("cannot retrieve ME3Tweaks releases: {e}"))?
        .error_for_status().map_err(|e| format!("ME3Tweaks release API failed: {e}"))?;
    if response.content_length().is_some_and(|length| length > MAX_API_BYTES) {
        return Err("ME3Tweaks release metadata exceeds the size limit".into());
    }
    let mut response = response;
    let mut bytes = Vec::new();
    response.take(MAX_API_BYTES + 1).read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read ME3Tweaks release metadata: {e}"))?;
    if bytes.len() as u64 > MAX_API_BYTES { return Err("ME3Tweaks release metadata exceeds the size limit".into()); }
    let releases: Vec<Value> = serde_json::from_slice(&bytes)
        .map_err(|e| format!("ME3Tweaks release metadata is invalid: {e}"))?;

    let mut choices: Vec<(Vec<u32>, String, String, u64, String)> = Vec::new();
    for release in releases {
        if release.get("draft").and_then(Value::as_bool).unwrap_or(true) { continue; }
        let Some(tag) = release.get("tag_name").and_then(Value::as_str) else { continue; };
        let Some(version) = version_parts(tag) else { continue; };
        if compare_versions(&version, &MIN_VERSION) == std::cmp::Ordering::Less { continue; }
        let Some(assets) = release.get("assets").and_then(Value::as_array) else { continue; };
        for asset in assets {
            let Some(name) = asset.get("name").and_then(Value::as_str) else { continue; };
            if !name.starts_with("ME3TweaksModManagerExtractor_") || !name.to_ascii_lowercase().ends_with(".exe") { continue; }
            let Some(url) = asset.get("browser_download_url").and_then(Value::as_str) else { continue; };
            let Some(size) = asset.get("size").and_then(Value::as_u64) else { continue; };
            let Some(digest) = asset.get("digest").and_then(Value::as_str).and_then(|d| d.strip_prefix("sha256:")) else { continue; };
            let Ok(parsed) = reqwest::Url::parse(url) else { continue; };
            if parsed.scheme() != "https" || parsed.host_str() != Some("github.com")
                || size == 0 || size > MAX_INSTALLER_BYTES || digest.len() != 64
                || !digest.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
            choices.push((version.clone(), tag.to_owned(), url.to_owned(), size, digest.to_ascii_lowercase()));
        }
    }
    choices.sort_by(|a, b| compare_versions(&a.0, &b.0));
    choices.pop().map(|(_, tag, url, size, digest)| (tag, url, size, digest))
        .ok_or("No SHA-256-verifiable ME3Tweaks Manager 10.0.2-or-newer installer was found. Use the manual executable picker instead.".into())
}

fn file_sha256(path: &Path) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("cannot read cached Manager installer: {e}"))?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| format!("cannot hash Manager installer: {e}"))?;
        if count == 0 { break; }
        size = size.checked_add(count as u64).ok_or("Manager installer size overflow")?;
        if size > MAX_INSTALLER_BYTES { return Err("Manager installer exceeds the size limit".into()); }
        hasher.update(&buffer[..count]);
    }
    Ok((size, format!("{:x}", hasher.finalize())))
}

fn download_installer(tag: &str, url: &str, size: u64, digest: &str) -> Result<PathBuf, String> {
    let name = url.rsplit('/').next().filter(|s| !s.is_empty())
        .ok_or("ME3Tweaks release asset URL has no filename")?;
    let root = cache_root()?;
    let destination = root.join(name);
    if destination.exists() {
        if file_sha256(&destination).is_ok_and(|(actual_size, actual_hash)| {
            actual_size == size && actual_hash.eq_ignore_ascii_case(digest)
        }) { return Ok(destination); }
        fs::remove_file(&destination).map_err(|e| format!("cannot remove invalid Manager cache entry: {e}"))?;
    }

    let response = client()?.get(url).send()
        .map_err(|e| format!("cannot download ME3Tweaks Manager {tag}: {e}"))?
        .error_for_status().map_err(|e| format!("ME3Tweaks Manager download failed: {e}"))?;
    let final_url = response.url();
    let host = final_url.host_str().unwrap_or_default();
    if final_url.scheme() != "https" || (host != "github.com" && !host.ends_with(".githubusercontent.com")) {
        return Err("ME3Tweaks Manager download redirected outside GitHub's HTTPS release hosting".into());
    }
    if response.content_length().is_some_and(|length| length != size) {
        return Err("ME3Tweaks Manager download returned an unexpected content length".into());
    }

    let temporary = root.join(format!(".{name}.part"));
    let _ = fs::remove_file(&temporary);
    let mut output = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|e| format!("cannot create temporary Manager installer: {e}"))?;
    let mut response = response;
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut buffer = [0u8; 1024 * 1024];
    let result = (|| -> Result<(), String> {
        loop {
            let count = response.read(&mut buffer).map_err(|e| format!("Manager download interrupted: {e}"))?;
            if count == 0 { break; }
            received = received.checked_add(count as u64).ok_or("Manager download size overflow")?;
            if received > size || received > MAX_INSTALLER_BYTES { return Err("Manager download exceeded its declared size".into()); }
            output.write_all(&buffer[..count]).map_err(|e| format!("cannot write Manager installer: {e}"))?;
            hasher.update(&buffer[..count]);
        }
        if received != size { return Err(format!("Manager installer size mismatch: expected {size}, received {received}")); }
        if !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(digest) {
            return Err("ME3Tweaks Manager installer failed its GitHub-published SHA-256 check".into());
        }
        output.sync_all().map_err(|e| format!("cannot flush Manager installer: {e}"))?;
        Ok(())
    })();
    drop(output);
    if let Err(error) = result { let _ = fs::remove_file(&temporary); return Err(error); }
    fs::rename(&temporary, &destination).map_err(|e| format!("cannot publish verified Manager installer: {e}"))?;
    Ok(destination)
}

fn saved_manager_path() -> Result<PathBuf, String> {
    Ok(module_data_root()?.join("installed-manager.json"))
}

fn remember_manager(path: &Path) -> Result<(), String> {
    let root = cache_root()?;
    let destination = saved_manager_path()?;
    let temporary = root.join(".installed-manager.json.part");
    let value = serde_json::json!({ "executable": path.display().to_string() });
    fs::write(&temporary, serde_json::to_vec_pretty(&value).map_err(|e| format!("cannot encode Manager settings: {e}"))?)
        .map_err(|e| format!("cannot save installed Manager location: {e}"))?;
    fs::rename(&temporary, &destination).map_err(|e| format!("cannot publish installed Manager location: {e}"))
}

fn load_saved_manager() -> Result<PathBuf, String> {
    let path = saved_manager_path()?;
    let bytes = fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "No installed ME3Tweaks Manager is registered yet. Run the installer once, then select its installed ME3TweaksModManager.exe.".to_owned()
        } else { format!("cannot read saved ME3Tweaks Manager location: {e}") }
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| format!("saved ME3Tweaks Manager settings are invalid: {e}"))?;
    let executable = value.get("executable").and_then(Value::as_str)
        .ok_or("saved ME3Tweaks Manager location is missing")?;
    Ok(PathBuf::from(executable))
}

pub fn launch_executable(path: &Path) -> Result<ManagerLaunchResult, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("cannot inspect selected ME3Tweaks executable: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("select a regular ME3Tweaks .exe file, not a directory or symbolic link".into());
    }
    let filename = path.file_name().map(|name| name.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if filename != "me3tweaksmodmanager.exe" {
        return Err("select the installed ME3TweaksModManager.exe, not the installer/extractor".into());
    }
    let executable = path.canonicalize().map_err(|e| format!("cannot resolve selected executable: {e}"))?;
    let result = launch_with_proton(&executable, None)?;
    remember_manager(&executable)?;
    Ok(result)
}

fn find_manager_executable(root: &Path, depth: usize, matches: &mut Vec<PathBuf>) {
    if depth == 0 || matches.len() > 1 { return; }
    let Ok(entries) = fs::read_dir(root) else { return; };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else { continue; };
        if metadata.file_type().is_symlink() { continue; }
        if metadata.is_file()
            && path.file_name().is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("ME3TweaksModManager.exe")) {
            matches.push(path);
            if matches.len() > 1 { return; }
        } else if metadata.is_dir() {
            find_manager_executable(&path, depth - 1, matches);
            if matches.len() > 1 { return; }
        }
    }
}

fn discover_manager_in_proton_prefix() -> Result<PathBuf, String> {
    let selection = ferrum_mass_effect_module::proton::discover_steam_proton()?;
    let users = selection.compat_data_path.join("pfx/drive_c/users");
    let mut matches = Vec::new();
    if users.is_dir() {
        // ME3Tweaks' documented Linux/Proton default is Documents/ME3TweaksModManager.
        // Search only the Proton prefix's user profile tree, never the whole host.
        find_manager_executable(&users, 6, &mut matches);
    }
    match matches.as_slice() {
        [path] => path.canonicalize().map_err(|e| format!("cannot resolve discovered ME3Tweaks Manager: {e}")),
        [] => Err(format!(
            "ME3Tweaks Manager was not found in the Mass Effect Steam Proton prefix ({}). Run the extractor once; it normally creates Documents/ME3TweaksModManager/ME3TweaksModManager.exe.",
            users.display()
        )),
        _ => Err("Multiple ME3Tweaks Manager executables were found in the Proton prefix. Remove the obsolete copy so Ferrum can select the installed version unambiguously.".into()),
    }
}

pub fn launch_saved_manager() -> Result<ManagerLaunchResult, String> {
    let executable = match load_saved_manager() {
        Ok(path) if path.is_file() => path,
        _ => discover_manager_in_proton_prefix()?,
    };
    launch_executable(&executable)
}

fn launch_with_proton(path: &Path, version: Option<String>) -> Result<ManagerLaunchResult, String> {
    let selection = ferrum_mass_effect_module::proton::discover_steam_proton()?;
    let runner_metadata = fs::symlink_metadata(&selection.proton_executable)
        .map_err(|e| format!("Steam's selected Proton executable is unavailable: {e}"))?;
    if runner_metadata.file_type().is_symlink() || !runner_metadata.is_file() {
        return Err("Steam's selected Proton launcher is not a regular file".into());
    }
    let executable = path.canonicalize().map_err(|e| format!("cannot resolve Manager executable: {e}"))?;
    let parent = executable.parent().ok_or("Manager executable has no parent directory")?;
    let child = Command::new(&selection.proton_executable)
        .arg("run").arg(&executable).current_dir(parent)
        .env("STEAM_COMPAT_DATA_PATH", &selection.compat_data_path)
        .env("STEAM_COMPAT_APP_ID", ferrum_mass_effect_module::proton::LMP_GAME_APP_ID)
        .env("SteamAppId", ferrum_mass_effect_module::proton::LMP_GAME_APP_ID)
        .env("SteamGameId", ferrum_mass_effect_module::proton::LMP_GAME_APP_ID)
        .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", &selection.steam_root)
        .spawn()
        .map_err(|e| format!("could not launch ME3Tweaks through Steam's selected Proton '{}': {e}", selection.tool_name))?;

    Ok(ManagerLaunchResult {
        status: "launched".into(),
        version,
        executable: executable.display().to_string(),
        process_id: child.id(),
        proton_tool: selection.tool_name,
        selection_source: selection.selection_source,
        explanation: "ME3Tweaks was started through Steam's selected Proton tool. The upstream Manager is Windows-only and Linux operation is best-effort. Complete the extractor/install wizard if this is the installer; use the Manager's own updater after installation.".into(),
    })
}

pub fn download_and_launch_installer() -> Result<ManagerLaunchResult, String> {
    // Install ME3Tweaks using the community Linux bootstrap, limited to MELE.
    const BOOTSTRAP_URL: &str = "https://stumpy.dev/M3/bootstrap.sh";
    const MAX_BOOTSTRAP_BYTES: u64 = 2 * 1024 * 1024;

    let selection = ferrum_mass_effect_module::proton::discover_steam_proton()?;
    let response = client()?.get(BOOTSTRAP_URL).send()
        .map_err(|e| format!("cannot download ME3Tweaks Linux bootstrap: {e}"))?
        .error_for_status()
        .map_err(|e| format!("ME3Tweaks Linux bootstrap download failed: {e}"))?;
    if response.url().scheme() != "https" {
        return Err("ME3Tweaks bootstrap must be downloaded over HTTPS".into());
    }
    if response.content_length().is_some_and(|length| length > MAX_BOOTSTRAP_BYTES) {
        return Err("ME3Tweaks bootstrap exceeds the size limit".into());
    }
    let mut bytes = Vec::new();
    response.take(MAX_BOOTSTRAP_BYTES + 1).read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read ME3Tweaks bootstrap: {e}"))?;
    if bytes.len() as u64 > MAX_BOOTSTRAP_BYTES {
        return Err("ME3Tweaks bootstrap exceeds the size limit".into());
    }
    let script = std::str::from_utf8(&bytes)
        .map_err(|_| "ME3Tweaks bootstrap is not valid UTF-8")?;
    if !script.starts_with("#!/usr/bin/env bash") || !script.contains("M3_BOOTSTRAP_VERSION=") {
        return Err("Downloaded file does not look like the expected ME3Tweaks Linux bootstrap".into());
    }

    let root = cache_root()?;
    let script_path = root.join("M3Bootstrap.sh");
    let temporary = root.join(".M3Bootstrap.sh.part");
    fs::write(&temporary, bytes)
        .map_err(|e| format!("cannot save ME3Tweaks bootstrap: {e}"))?;
    fs::rename(&temporary, &script_path)
        .map_err(|e| format!("cannot publish ME3Tweaks bootstrap: {e}"))?;

    let child = Command::new("bash")
        .arg(&script_path)
        .arg("--app-ids").arg(ferrum_mass_effect_module::proton::LMP_GAME_APP_ID)
        .arg("--steam-path").arg(&selection.steam_root)
        .spawn()
        .map_err(|e| format!("could not start ME3Tweaks bootstrap: {e}"))?;

    Ok(ManagerLaunchResult {
        status: "bootstrap_started".into(),
        version: Some("2.0.0".into()),
        executable: script_path.display().to_string(),
        process_id: child.id(),
        proton_tool: selection.tool_name,
        selection_source: selection.selection_source,
        explanation: "ME3Tweaks Linux bootstrap started for Mass Effect Legendary Edition only. It may shut down and restart Steam, installs/configures ME3Tweaks in the existing Proton prefix, and sets Steam's MELE launch option and Proton compatibility mapping. Wait for the bootstrap to finish before launching the game.".into(),
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_manager_versions_without_lmp_delta_support() {
        assert!(compare_versions(&version_parts("10.0.5.144").unwrap(), &MIN_VERSION).is_ge());
        assert!(!compare_versions(&version_parts("9.2.2.138").unwrap(), &MIN_VERSION).is_ge());
        assert!(!compare_versions(&version_parts("10.0.1.140").unwrap(), &MIN_VERSION).is_ge());
        assert!(version_parts("10.0-beta").is_none());
    }
}
