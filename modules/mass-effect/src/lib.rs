//! Linux-first, read-only discovery and inspection for Mass Effect Legendary Edition.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

pub const STEAM_APP_ID: &str = "1328670";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileDigest {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct InstallInspection {
    pub status: String,
    pub root: String,
    pub executable: Option<String>,
    pub has_biogame: bool,
    pub has_cooked_content: bool,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SteamInstallCandidate {
    pub source: String,
    pub steam_library: String,
    pub game_root: String,
    pub app_manifest_found: bool,
    pub proton_prefix: Option<String>,
    pub prefix_found: bool,
    pub inspection: InstallInspection,
}

pub fn validate_relative_path(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() || value.contains('\\') || value.contains('\0') {
        return Err("path must be a non-empty relative path using forward slashes".into());
    }
    let path = Path::new(value);
    if path.is_absolute()
        || path.components().any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("path contains an absolute or non-normal component".into());
    }
    Ok(path.to_path_buf())
}

fn reject_symlink_components(path: &Path) -> Result<(), String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().map_err(|e| format!("cannot determine current directory: {e}"))?.join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component);
        let metadata = fs::symlink_metadata(&current)
            .map_err(|e| format!("cannot inspect {}: {e}", current.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("symbolic links are not accepted: {}", current.display()));
        }
    }
    Ok(())
}

pub fn inspect_existing_install(root: &Path) -> Result<InstallInspection, String> {
    let canonical = root.canonicalize().map_err(|e| format!("cannot resolve selected directory: {e}"))?;
    reject_symlink_components(&canonical)?;
    let metadata = fs::symlink_metadata(&canonical)
        .map_err(|e| format!("cannot inspect selected directory: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("selected installation must be a real directory".into());
    }

    let candidates = [
        ("Binaries/Win32/MassEffect3.exe", "BioGame/CookedPCConsole"),
        ("Game/ME3/Binaries/Win32/MassEffect3.exe", "Game/ME3/BioGame/CookedPCConsole"),
    ];
    for (exe_relative, cooked_relative) in candidates {
        let exe = canonical.join(exe_relative);
        let prefix = exe_relative.strip_suffix("Binaries/Win32/MassEffect3.exe").unwrap_or("");
        let bio = canonical.join(format!("{prefix}BioGame"));
        let cooked = canonical.join(cooked_relative);
        let exe_ok = regular_file(&exe);
        let bio_ok = real_directory(&bio);
        let cooked_ok = real_directory(&cooked);
        if exe_ok {
            let status = if bio_ok && cooked_ok { "recognized" } else { "needs_repair" };
            return Ok(InstallInspection {
                status: status.into(),
                root: canonical.display().to_string(),
                executable: Some(exe_relative.into()),
                has_biogame: bio_ok,
                has_cooked_content: cooked_ok,
                explanation: if status == "recognized" {
                    "Mass Effect 3 Legendary Edition structure detected. This is a structural check only; LMP compatibility and version checks are not yet implemented.".into()
                } else {
                    "Mass Effect 3 executable found, but expected BioGame content is incomplete. No files were changed.".into()
                },
            });
        }
    }

    Ok(InstallInspection {
        status: "unsupported".into(),
        root: canonical.display().to_string(),
        executable: None,
        has_biogame: false,
        has_cooked_content: false,
        explanation: "No supported Mass Effect 3 Legendary Edition directory layout was detected. No files were changed.".into(),
    })
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
}

fn real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn steam_root_candidates() -> Vec<PathBuf> {
    let Some(home) = home_dir() else { return Vec::new(); };
    let data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    vec![
        home.join(".steam/steam"),
        home.join(".steam/root"),
        home.join(".local/share/Steam"),
        data_home.join("Steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ]
}

fn parse_vdf_quoted_value(line: &str, key: &str) -> Option<String> {
    let trimmed = line.trim();
    let after_key = trimmed.strip_prefix('"')?;
    let (found_key, rest) = after_key.split_once('"')?;
    if found_key != key { return None; }
    let after_value_quote = rest.trim_start().strip_prefix('"')?;
    let (value, _) = after_value_quote.split_once('"')?;
    Some(value.replace("\\\\", "\\"))
}

fn steam_library_paths(steam_root: &Path) -> Vec<PathBuf> {
    let mut libraries = BTreeSet::new();
    libraries.insert(steam_root.to_path_buf());
    let manifest = steam_root.join("steamapps/libraryfolders.vdf");
    if let Ok(contents) = fs::read_to_string(manifest) {
        for line in contents.lines() {
            if let Some(path) = parse_vdf_quoted_value(line, "path") {
                libraries.insert(PathBuf::from(path));
            }
        }
    }
    libraries.into_iter().collect()
}

/// Finds Steam installations of Legendary Edition across native and Flatpak Steam libraries.
/// Discovery is read-only and never creates, moves, or modifies game or prefix files.
pub fn discover_steam_installs() -> Vec<SteamInstallCandidate> {
    let mut roots = BTreeSet::new();
    for root in steam_root_candidates() {
        if let Ok(canonical) = root.canonicalize() {
            if canonical.is_dir() { roots.insert(canonical); }
        }
    }

    let mut seen_games = BTreeSet::new();
    let mut results = Vec::new();
    for steam_root in roots {
        for library in steam_library_paths(&steam_root) {
            let library = match library.canonicalize() {
                Ok(path) if path.is_dir() => path,
                _ => continue,
            };
            let app_dir = library.join("steamapps");
            let manifest = app_dir.join(format!("appmanifest_{STEAM_APP_ID}.acf"));
            let common = app_dir.join("common");
            let game_root = common.join("Mass Effect Legendary Edition");
            let Ok(canonical_game) = game_root.canonicalize() else { continue; };
            if !canonical_game.is_dir() { continue; }
            if !seen_games.insert(canonical_game.clone()) { continue; }

            let prefix_path = app_dir.join("compatdata").join(STEAM_APP_ID).join("pfx");
            let canonical_prefix = prefix_path.canonicalize().ok().filter(|p| real_directory(p));
            let inspection = inspect_existing_install(&canonical_game).unwrap_or_else(|error| InstallInspection {
                status: "inspection_error".into(),
                root: canonical_game.display().to_string(),
                executable: None,
                has_biogame: false,
                has_cooked_content: false,
                explanation: error,
            });
            results.push(SteamInstallCandidate {
                source: if steam_root.to_string_lossy().contains("/.var/app/com.valvesoftware.Steam/") {
                    "flatpak_steam".into()
                } else {
                    "steam".into()
                },
                steam_library: library.display().to_string(),
                game_root: canonical_game.display().to_string(),
                app_manifest_found: regular_file(&manifest),
                proton_prefix: canonical_prefix.as_ref().map(|p| p.display().to_string()),
                prefix_found: canonical_prefix.is_some(),
                inspection,
            });
        }
    }
    results
}

pub fn sha256_file(path: &Path) -> Result<FileDigest, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("hash target must be a regular file, not a symbolic link".into());
    }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(FileDigest {
        path: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        size: metadata.len(),
        sha256: format!("{:x}", hasher.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for value in ["../outside", "/etc/passwd", "a/../b", "a\\b", ""] {
            assert!(validate_relative_path(value).is_err(), "accepted {value:?}");
        }
    }

    #[test]
    fn accepts_normal_relative_paths() {
        assert_eq!(validate_relative_path("BioGame/CookedPCConsole").unwrap(), PathBuf::from("BioGame/CookedPCConsole"));
    }

    #[test]
    fn parses_steam_library_paths() {
        assert_eq!(parse_vdf_quoted_value(r#"    "path" "/mnt/games/SteamLibrary""#, "path").as_deref(), Some("/mnt/games/SteamLibrary"));
        assert_eq!(parse_vdf_quoted_value(r#"    "apps" { "#, "path"), None);
    }

    #[test]
    fn sha256_uses_standard_digest() {
        let path = env::temp_dir().join(format!("ferrum-me-sha-{}", std::process::id()));
        fs::write(&path, b"abc").unwrap();
        let digest = sha256_file(&path).unwrap();
        assert_eq!(digest.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn inspection_does_not_create_or_modify_files() {
        let root = env::temp_dir().join(format!("ferrum-me-inspect-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let result = inspect_existing_install(&root).unwrap();
        assert_eq!(result.status, "unsupported");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(root).unwrap();
    }
}